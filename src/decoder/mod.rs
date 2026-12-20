//! Zero-hold file reading and image decoding for JPEG, PNG, WebP, GIF and BMP.
//!
//! # Design
//!
//! * **Zero-hold I/O**: [`read_file_shared`] opens the source file with
//!   `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` on Windows, reads the
//!   whole file into a `Vec<u8>` and closes the handle before returning. Decoding
//!   then runs on `Cursor<Vec<u8>>`/`Cursor<&[u8]>` - the image crate never sees a
//!   file path, no `mmap` is used and no handle outlives the read, so the source
//!   file can be renamed, moved or deleted while the [`DecodedImage`] is alive.
//! * **Content sniffing**: the container format is guessed from magic bytes, never
//!   from the file extension. Only JPEG, PNG, WebP, GIF and BMP are accepted;
//!   other recognised formats (TIFF, ICO, PNM, ...) are rejected with
//!   [`DecodeError::UnsupportedFormat`].
//! * **Static first frame**: [`decode_bytes`] / [`decode_file`] always return the
//!   first frame of an animated GIF/WebP. [`decode_asset_bytes`] /
//!   [`decode_asset_file`] return every frame of an animated GIF/WebP (composited
//!   full-canvas RGBA8 frames with their delays and loop count), while still
//!   returning [`ImageAsset::Static`] for static images and for single-frame
//!   GIF/WebP files.
//! * **Loop counts**: [`LoopCount::Finite`] counts *extra* passes after the first
//!   one (the GIF `NETSCAPE` semantics), so `Finite(0)` plays exactly once. GIF
//!   values map through unchanged. WebP stores the total number of cycles, so its
//!   value `n` is mapped to `Finite(n - 1)` (and `0` to `Infinite`). A GIF without
//!   a `NETSCAPE2.0`/`ANIMEXTS1.0` application extension plays exactly once
//!   (`Finite(0)`), which is WinPic's own choice: the `image` crate would report
//!   such a file as infinite, so the loop count is parsed from the GIF blocks
//!   directly instead of using `AnimationDecoder::loop_count`.
//! * **Source file size limit**: [`read_file_shared`] refuses files larger than
//!   [`MAX_SOURCE_FILE_BYTES`]. The limit is checked both from file metadata
//!   before reading and again while reading (`Read::take(limit + 1)`), so a file
//!   that grows between the two checks cannot bypass it. The error is reported as
//!   an [`std::io::ErrorKind::FileTooLarge`] I/O error.
//! * **Animation limits**: the number of frames of an animation is capped at
//!   [`MAX_ANIMATION_FRAMES`] and the sum of all frame RGBA buffers at
//!   [`MAX_ANIMATION_TOTAL_BYTES`]. Both are enforced while collecting frames, so
//!   an oversized animation is rejected before all of its frames are held in
//!   memory.
//! * **EXIF orientation**: the orientation reported by the decoder is applied before
//!   the final RGBA8 conversion, so width/height already reflect the upright image.
//! * **Hard limits**: width/height above [`MAX_IMAGE_DIMENSION`] are rejected, and
//!   both the decoder output buffer and the final RGBA8 buffer must fit in the
//!   runtime decode memory budget (see [`crate::memory::decode_alloc_budget`]:
//!   512 MiB minimum, up to 2 GiB on machines with more free memory). Sizes are
//!   validated *before* the corresponding allocation happens, including for
//!   decoders that ignore `Limits::max_alloc` (BMP and WebP do).
//!
//! The output is always tightly packed, straight-alpha RGBA8 (sRGB-encoded, no
//! colour-management conversion is applied), ready for a `wgpu::TextureFormat::Rgba8Unorm`
//! upload (non-sRGB view format, so the GPU does not apply a second transfer function).

use std::fmt;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::error::LimitErrorKind;
use image::metadata::{LoopCount as ImageLoopCount, Orientation};
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, Limits,
};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Maximum accepted image width or height, in pixels.
///
/// Images with either dimension larger than this are rejected with
/// [`DecodeError::TooLarge`].
pub const MAX_IMAGE_DIMENSION: u32 = 32_768;

/// Maximum accepted source file size, in bytes (512 MiB).
///
/// [`read_file_shared`] (and therefore [`decode_file`] / [`decode_asset_file`])
/// refuses files larger than this. The check is performed from file metadata
/// before reading and again from the number of bytes actually read, so a file
/// whose size changes between the two checks cannot exceed the limit.
pub const MAX_SOURCE_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum total size of all RGBA frame buffers of one animation, in bytes
/// (256 MiB).
///
/// Animations whose frames together need more than this are rejected with
/// [`DecodeError::AnimationTooLarge`].
pub const MAX_ANIMATION_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum number of frames accepted for one animation.
///
/// Animations with more frames are rejected with
/// [`DecodeError::AnimationTooLarge`].
pub const MAX_ANIMATION_FRAMES: usize = 600;

/// Delay used for animation frames that declare a zero delay.
///
/// A 0 ms delay means "as fast as possible" in the GIF/WebP formats; players
/// clamp it to a readable minimum. WinPic uses 100 ms.
const ZERO_DELAY_FALLBACK: Duration = Duration::from_millis(100);

/// `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`.
#[cfg(windows)]
const FILE_SHARE_READ_WRITE_DELETE: u32 = 0x7;

/// Tightly packed pixel storage of a [`DecodedImage`].
///
/// Opaque images (JPEG, opaque PNG/BMP, ...) are kept as RGB8 — 25% smaller
/// than RGBA8 in the CPU cache — and expanded to RGBA8 only per 2048-px GPU
/// tile at upload time (a ~16 MiB temporary). Images with any transparency
/// keep straight-alpha RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PixelStorage {
    /// Tightly packed RGB8 (`width * height * 3` bytes); implicitly opaque.
    Rgb(Vec<u8>),
    /// Tightly packed straight-alpha RGBA8 (`width * height * 4` bytes).
    Rgba(Vec<u8>),
}

impl PixelStorage {
    /// The stored bytes (RGB8 for [`PixelStorage::Rgb`], RGBA8 otherwise).
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Rgb(bytes) => bytes,
            Self::Rgba(bytes) => bytes,
        }
    }

    /// Bytes per pixel of the storage (3 or 4).
    pub fn channels(&self) -> usize {
        match self {
            Self::Rgb(_) => 3,
            Self::Rgba(_) => 4,
        }
    }

    /// Stored byte length.
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }
}

/// A decoded, upright image.
///
/// Pixels are row-major, top-left origin, straight (non-premultiplied) alpha
/// where present, with EXIF orientation already applied. Opaque images store
/// RGB8 (see [`PixelStorage`]); use [`DecodedImage::rgba_bytes`] when an
/// RGBA8 view is required. Samples are sRGB-encoded 8-bit values; no
/// ICC/colour-space conversion is performed here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Width in pixels after EXIF orientation has been applied.
    pub width: u32,
    /// Height in pixels after EXIF orientation has been applied.
    pub height: u32,
    /// Tightly packed samples: RGB8 when opaque, straight-alpha RGBA8 otherwise.
    pub storage: PixelStorage,
    /// True when every pixel has alpha 255 (always true for RGB8 storage).
    ///
    /// The render pipeline skips premultiplication for opaque images, so the
    /// flag must be accurate. Decoders that know the answer without looking
    /// (JPEG) set it directly; everything else derives it from the alpha
    /// bytes in [`DecodedImage::new`].
    pub opaque: bool,
    /// Raw ICC colour profile embedded in the source file, when present
    /// (M5b). `None` means the pixels are assumed to be sRGB. The decoder
    /// keeps the bytes as-is; conversion to sRGB happens in `src/color.rs`
    /// when the user enabled colour management.
    pub icc_profile: Option<Vec<u8>>,
}

impl DecodedImage {
    /// Builds an image from straight-alpha RGBA8 and derives
    /// [`DecodedImage::opaque`] from the alpha bytes. Fully opaque buffers
    /// are compacted in place to RGB8 storage (no extra full-size
    /// allocation), so the CPU cache retains 3 bytes per pixel for opaque
    /// images; results of at least 32 MiB are also shrunk to fit so the
    /// retained allocation matches the accounted length (smaller buffers
    /// may keep spare capacity for allocator reuse).
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        let mut rgba = rgba;
        let opaque = rgba_is_opaque(&rgba);
        let storage = if opaque {
            PixelStorage::Rgb(compact_rgba_to_rgb(&mut rgba))
        } else {
            PixelStorage::Rgba(rgba)
        };
        Self {
            width,
            height,
            storage,
            opaque,
            icc_profile: None,
        }
    }

    /// Builds an opaque image from tightly packed RGB8 (`width*height*3`).
    pub fn from_rgb(width: u32, height: u32, rgb: Vec<u8>) -> Self {
        Self {
            width,
            height,
            storage: PixelStorage::Rgb(rgb),
            opaque: true,
            icc_profile: None,
        }
    }

    /// Builds an image from straight-alpha RGBA8 with a known opacity flag
    /// (skips the alpha scan; the caller must be certain).
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>, opaque: bool) -> Self {
        let storage = if opaque {
            let mut rgba = rgba;
            PixelStorage::Rgb(compact_rgba_to_rgb(&mut rgba))
        } else {
            PixelStorage::Rgba(rgba)
        };
        Self {
            width,
            height,
            storage,
            opaque,
            icc_profile: None,
        }
    }

    /// The stored bytes (RGB8 for opaque images, RGBA8 otherwise).
    pub fn storage_bytes(&self) -> &[u8] {
        self.storage.as_slice()
    }

    /// Bytes per pixel of the storage (3 for opaque RGB8, 4 otherwise).
    pub fn channels(&self) -> usize {
        self.storage.channels()
    }

    /// Stored byte length (what the CPU cache actually retains).
    pub fn storage_len(&self) -> u64 {
        self.storage.len() as u64
    }

    /// RGBA8 byte length implied by the dimensions (`width*height*4`),
    /// regardless of storage. Used for size-tier decisions (prefetch window,
    /// in-flight estimate) that are defined in RGBA terms.
    pub fn rgba_len(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * 4
    }

    /// True when the storage is opaque RGB8.
    #[allow(dead_code)] // Tests and diagnostics.
    pub fn is_rgb(&self) -> bool {
        matches!(self.storage, PixelStorage::Rgb(_))
    }

    /// RGBA8 view of the pixels: borrowed for RGBA storage, expanded into a
    /// fresh buffer (alpha 255) for RGB storage. Callers on the GPU upload
    /// path expand per tile instead of materialising the whole image.
    pub fn rgba_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        match &self.storage {
            PixelStorage::Rgba(bytes) => std::borrow::Cow::Borrowed(bytes),
            PixelStorage::Rgb(rgb) => {
                let mut rgba = Vec::with_capacity(rgb.len() / 3 * 4);
                for pixel in rgb.as_chunks::<3>().0 {
                    rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                }
                std::borrow::Cow::Owned(rgba)
            }
        }
    }

    /// Attaches a raw ICC profile (builder style for tests and decoders).
    pub fn with_icc_profile(mut self, icc_profile: Option<Vec<u8>>) -> Self {
        self.icc_profile = icc_profile;
        self
    }
}

/// Compacts a fully opaque RGBA8 buffer to RGB8 **in place** (the write
/// index never overtakes the read index) and returns the truncated buffer.
/// Any trailing partial pixel (length not a multiple of 4, which decoders
/// never produce) is kept verbatim after the compacted pixels.
///
/// `truncate` does not release the spare quarter of the allocation, so for
/// large results (>= 32 MiB) the buffer is shrunk to fit: without this the
/// retained heap would stay at 4 bytes/px while the cache accounts len()
/// (3 bytes/px). Small buffers keep their capacity — the absolute waste is
/// tiny and the allocator reuses it. (Converting via a fresh `into_rgb8()`
/// buffer instead would transiently hold both full buffers, which the
/// in-place compaction avoids; the shrink may still reallocate, but only
/// for the already-compacted result.)
fn compact_rgba_to_rgb(rgba: &mut Vec<u8>) -> Vec<u8> {
    let pixel_count = rgba.len() / 4;
    let tail_start = pixel_count * 4;
    let tail: Vec<u8> = rgba[tail_start..].to_vec();
    let mut write = 0usize;
    for read in 0..pixel_count {
        let src = read * 4;
        let (r, g, b) = (rgba[src], rgba[src + 1], rgba[src + 2]);
        rgba[write] = r;
        rgba[write + 1] = g;
        rgba[write + 2] = b;
        write += 3;
    }
    rgba.truncate(write);
    rgba.extend_from_slice(&tail);
    if rgba.len() >= 32 * 1024 * 1024 && rgba.capacity() > rgba.len() {
        rgba.shrink_to_fit();
    }
    std::mem::take(rgba)
}

/// Scans the alpha channel of a tightly packed RGBA8 buffer.
pub(crate) fn rgba_is_opaque(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255)
}

/// Number of extra passes an animation plays after its first pass.
///
/// `Finite(repeats)` means the first pass plus `repeats` more passes, so
/// `Finite(0)` plays exactly once. This matches the GIF `NETSCAPE` loop-count
/// convention; WebP's total-cycle value is converted to this convention when
/// decoding (see [`decode_asset_bytes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopCount {
    /// Loop forever.
    Infinite,
    /// Play the first pass plus this many extra passes.
    Finite(u32),
}

/// One fully composited animation frame and how long it stays on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationFrame {
    /// Full-canvas RGBA8 pixels, same dimensions for every frame of the asset.
    pub image: DecodedImage,
    /// How long this frame is shown before the next one. Zero-delay frames are
    /// normalised to 100 ms by the decoder.
    pub delay: Duration,
}

/// A decoded image file: either a single still image or an animation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageAsset {
    /// A still image (also used for single-frame GIF/WebP files).
    Static(DecodedImage),
    /// An animated GIF/WebP with at least two full-canvas frames.
    Animated {
        /// Frames in playback order; every frame has the same dimensions.
        frames: Vec<AnimationFrame>,
        /// How many passes to play.
        loop_count: LoopCount,
    },
}

impl ImageAsset {
    /// Dimensions shared by all frames (width, height).
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Static(image) => (image.width, image.height),
            Self::Animated { frames, .. } => frames
                .first()
                .map_or((0, 0), |frame| (frame.image.width, frame.image.height)),
        }
    }

    /// Number of frames (1 for a still image).
    pub fn frame_count(&self) -> usize {
        match self {
            Self::Static(_) => 1,
            Self::Animated { frames, .. } => frames.len(),
        }
    }

    /// Total stored bytes held by all frames (RGB8 for opaque frames);
    /// used to account for the CPU cache, which retains the storage form.
    pub fn byte_size(&self) -> u64 {
        match self {
            Self::Static(image) => image.storage_len(),
            Self::Animated { frames, .. } => {
                frames.iter().map(|frame| frame.image.storage_len()).sum()
            }
        }
    }

    /// Total RGBA8-equivalent bytes (`width*height*4` per frame), regardless
    /// of storage. Used for size-tier decisions defined in RGBA terms.
    pub fn rgba_bytes(&self) -> u64 {
        match self {
            Self::Static(image) => image.rgba_len(),
            Self::Animated { frames, .. } => {
                frames.iter().map(|frame| frame.image.rgba_len()).sum()
            }
        }
    }

    /// True when the asset has more than one frame.
    pub fn is_animated(&self) -> bool {
        matches!(self, Self::Animated { .. })
    }
}

// `pixel` and `expected_rgba_len` are convenience helpers used by the unit tests
// and available to callers of this crate-private module; they are not on the hot
// path of the application, so silence the dead-code lint for non-test builds.
#[allow(dead_code)]
impl DecodedImage {
    /// Returns the RGBA pixel at `(x, y)`, or `None` when out of bounds.
    ///
    /// Coordinates are zero-based with the origin at the top-left corner.
    #[inline]
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let channels = self.channels();
        let offset = (y as usize * self.width as usize + x as usize) * channels;
        let px = self.storage_bytes().get(offset..offset + channels)?;
        if channels == 3 {
            Some([px[0], px[1], px[2], 255])
        } else {
            Some([px[0], px[1], px[2], px[3]])
        }
    }

    /// Number of bytes in the RGBA buffer implied by `width` and `height`.
    #[inline]
    pub fn expected_rgba_len(width: u32, height: u32) -> Option<usize> {
        let bytes = u64::from(width)
            .checked_mul(u64::from(height))?
            .checked_mul(4)?;
        usize::try_from(bytes).ok()
    }
}

/// Everything that can go wrong while reading or decoding one image.
///
/// Cheap to clone, `Send + Sync`, and implements [`std::error::Error`] so it can
/// be boxed as `Box<dyn Error>` and shown directly in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The source file could not be opened or read.
    ///
    /// Only [`decode_file`] (via [`read_file_shared`]) produces this variant;
    /// decoding errors on bytes that are already in memory are reported as
    /// [`DecodeError::Image`] even when the underlying library error was an
    /// unexpected end of data.
    Io {
        /// Path that failed to open/read.
        path: PathBuf,
        /// The underlying [`std::io::ErrorKind`].
        kind: std::io::ErrorKind,
        /// Human-readable description of the operating-system error.
        message: String,
    },
    /// The data was recognised but could not be decoded (corrupt, truncated,
    /// unsupported variant such as an exotic colour type, or an internal
    /// consistency check failed).
    Image {
        /// Format that was being decoded, when known.
        format: Option<ImageFormat>,
        /// Human-readable description of the failure.
        message: String,
    },
    /// The image is wider or taller than [`MAX_IMAGE_DIMENSION`].
    TooLarge {
        /// Actual width, when it could be determined.
        width: Option<u32>,
        /// Actual height, when it could be determined.
        height: Option<u32>,
        /// The applicable limit ([`MAX_IMAGE_DIMENSION`]).
        max_dimension: u32,
    },
    /// Decoding the image would need more memory than the runtime decode
    /// budget (see [`crate::memory::decode_alloc_budget`]).
    Alloc {
        /// Width of the image, when known.
        width: Option<u32>,
        /// Height of the image, when known.
        height: Option<u32>,
        /// Bytes that would be needed, when known exactly.
        required_bytes: Option<u64>,
        /// The applicable limit: the runtime decode budget, in bytes.
        limit_bytes: u64,
    },
    /// The content does not start with the signature of any supported image
    /// format (empty files, text, random data, ...).
    UnknownFormat,
    /// The content is a known image format that this decoder does not handle.
    ///
    /// Currently only JPEG, PNG, WebP, GIF and BMP are supported; e.g. TIFF, ICO
    /// or PNM data ends up here.
    UnsupportedFormat(ImageFormat),
    /// An animation exceeds the frame-count or total-frame-memory budget.
    AnimationTooLarge {
        /// Number of frames observed when the limit was hit.
        frames: usize,
        /// Maximum accepted number of frames ([`MAX_ANIMATION_FRAMES`]).
        max_frames: usize,
        /// Total RGBA bytes observed when the limit was hit.
        bytes: u64,
        /// Maximum accepted total RGBA bytes ([`MAX_ANIMATION_TOTAL_BYTES`]).
        max_bytes: u64,
    },
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Io {
                path,
                kind,
                message,
            } => write!(
                f,
                "failed to read '{}': {} ({:?})",
                path.display(),
                message,
                kind
            ),
            DecodeError::Image { format, message } => match format {
                Some(format) => write!(
                    f,
                    "failed to decode {} image: {}",
                    format_label(*format),
                    message
                ),
                None => write!(f, "failed to decode image: {}", message),
            },
            DecodeError::TooLarge {
                width,
                height,
                max_dimension,
            } => match (width, height) {
                (Some(width), Some(height)) => write!(
                    f,
                    "image dimensions {width}x{height} exceed the maximum supported dimension of {max_dimension} px"
                ),
                _ => write!(
                    f,
                    "image dimensions exceed the maximum supported dimension of {max_dimension} px"
                ),
            },
            DecodeError::Alloc {
                width,
                height,
                required_bytes,
                limit_bytes,
            } => match (width, height, required_bytes) {
                (Some(width), Some(height), Some(required)) => write!(
                    f,
                    "image {width}x{height} needs {required} bytes ({:.1} MiB) of RGBA8 memory to decode; the compressed file can be much smaller. This exceeds the current decode memory budget of {limit_bytes} bytes ({:.1} MiB)",
                    mebibytes(*required),
                    mebibytes(*limit_bytes)
                ),
                (Some(width), Some(height), None) => write!(
                    f,
                    "decoding image {width}x{height} needs more RGBA8 memory than the current decode memory budget of {limit_bytes} bytes ({:.1} MiB)",
                    mebibytes(*limit_bytes)
                ),
                _ => write!(
                    f,
                    "decoding image needs more RGBA8 memory than the current decode memory budget of {limit_bytes} bytes ({:.1} MiB)",
                    mebibytes(*limit_bytes)
                ),
            },
            DecodeError::UnknownFormat => write!(
                f,
                "unrecognized image format: content is not a JPEG, PNG, WebP, GIF or BMP image"
            ),
            DecodeError::UnsupportedFormat(format) => write!(
                f,
                "unsupported image format '{}': only JPEG, PNG, WebP, GIF and BMP are supported",
                format_label(*format)
            ),
            DecodeError::AnimationTooLarge {
                frames,
                max_frames,
                bytes,
                max_bytes,
            } => write!(
                f,
                "animation is too large: {frames} frames / {bytes} bytes of RGBA frames exceed the limit of {max_frames} frames / {max_bytes} bytes"
            ),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Converts a byte count to MiB for human-readable error messages.
fn mebibytes(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Short, user-facing label for an [`ImageFormat`].
fn format_label(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Png => "PNG",
        ImageFormat::WebP => "WebP",
        ImageFormat::Gif => "GIF",
        ImageFormat::Bmp => "BMP",
        other => other.to_mime_type(),
    }
}

/// Reads the entire file at `path` into memory and closes the handle before
/// returning.
///
/// On Windows the file is opened with `FILE_SHARE_READ | FILE_SHARE_WRITE |
/// FILE_SHARE_DELETE` (`share_mode(0x7)`), so other processes may rename, move or
/// delete it even while this read is in progress; once the returned `Vec<u8>` is
/// produced the handle is already closed. No memory mapping is used.
///
/// Files larger than [`MAX_SOURCE_FILE_BYTES`] are rejected before any buffer is
/// allocated for them. The limit is checked from the file metadata first and
/// then again on the number of bytes actually read (`Read::take(limit + 1)`), so
/// a file that grows between the two checks cannot bypass it. The error kind is
/// [`std::io::ErrorKind::FileTooLarge`].
pub fn read_file_shared(path: &Path) -> std::io::Result<Vec<u8>> {
    read_file_limited(path, MAX_SOURCE_FILE_BYTES)
}

/// Opens `path` with the shared zero-hold flags and reads at most `len` bytes
/// from the start. Used to sniff the container before deciding whether the
/// whole file is worth reading (EXIF skips GIF/BMP).
pub fn read_file_head_shared(path: &Path, len: usize) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE_DELETE)
            .open(path)?
    };
    #[cfg(not(windows))]
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    let mut file = file;
    let read = std::io::Read::take(file.by_ref(), len as u64).read_to_end(&mut bytes)?;
    drop(file);
    bytes.truncate(read.min(len));
    Ok(bytes)
}

/// Shared implementation of [`read_file_shared`] with an explicit limit so the
/// limit can be tested without creating a 512 MiB file.
fn read_file_limited(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE_DELETE)
            .open(path)?
    };
    #[cfg(not(windows))]
    let mut file = std::fs::File::open(path)?;

    let metadata = file.metadata()?;
    let declared_len = metadata.len();
    if declared_len > limit {
        return Err(file_too_large(declared_len, limit));
    }

    let mut bytes = Vec::new();
    // `declared_len` is only a hint: a file can grow (or report a bogus size), so
    // the read below is capped independently and checked again afterwards.
    let hint = usize::try_from(declared_len).unwrap_or(usize::MAX);
    if hint > 0 && bytes.try_reserve_exact(hint).is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            format!("file is too large to read into memory ({hint} bytes)"),
        ));
    }
    let read = file
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    // Explicit: the handle is closed before the bytes are returned and before
    // any decoding starts.
    drop(file);
    if read as u64 > limit {
        return Err(file_too_large(read as u64, limit));
    }
    Ok(bytes)
}

/// Builds the error returned when a source file exceeds the read limit.
fn file_too_large(actual: u64, limit: u64) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::FileTooLarge,
        format!(
            "file is {actual} bytes, exceeding the maximum supported source size of {limit} bytes"
        ),
    )
}

/// Reads and decodes the image file at `path`.
///
/// The file is read into memory with [`read_file_shared`] and the handle is
/// closed before decoding starts; decoding itself only ever sees the in-memory
/// bytes. The format is sniffed from the content, not from the file extension.
///
/// # Errors
///
/// * [`DecodeError::Io`] if the file cannot be read;
/// * [`DecodeError::UnknownFormat`] / [`DecodeError::UnsupportedFormat`] if the
///   content is not one of JPEG, PNG, WebP, GIF, BMP;
/// * [`DecodeError::TooLarge`] / [`DecodeError::Alloc`] if the image exceeds the
///   size limits;
/// * [`DecodeError::Image`] if the data is corrupt or cannot be decoded.
#[allow(dead_code)] // kept as the single-frame API for tests and future callers
pub fn decode_file(path: &Path) -> Result<DecodedImage, DecodeError> {
    let bytes = read_file_shared(path).map_err(|err| DecodeError::Io {
        path: path.to_path_buf(),
        kind: err.kind(),
        message: err.to_string(),
    })?;
    if looks_like_svg(&bytes) {
        return vector::decode_svg_bytes(&bytes, path.parent());
    }
    decode_bytes(&bytes)
}

/// Decodes the image file at `path` for thumbnail generation.
///
/// This is [`decode_file`] with one optimisation: a JPEG is decoded with a
/// reduced IDCT ([`zune_jpeg`]) at the smallest scale whose longest side is
/// still at least `min_longest_side`, instead of materialising the full
/// RGBA8 frame. A 14256x9504 JPEG therefore costs about 6 MiB (1/8 scale,
/// RGB) instead of ~517 MiB for a 128 px filmstrip thumbnail. EXIF
/// orientation and the embedded ICC profile are applied exactly like in
/// [`decode_file`]. Everything else (SVG, PNG, WebP, GIF, BMP, lossless
/// JPEG and JPEGs whose reduced decode is not applicable) falls back to the
/// normal full decode. The result may be larger than `min_longest_side`
/// (callers normally resize it down with `thumbs::generate_thumbnail`); a
/// source image smaller than `min_longest_side` is returned at its own size.
pub fn decode_thumbnail_file(
    path: &Path,
    min_longest_side: u32,
) -> Result<DecodedImage, DecodeError> {
    let bytes = read_file_shared(path).map_err(|err| DecodeError::Io {
        path: path.to_path_buf(),
        kind: err.kind(),
        message: err.to_string(),
    })?;
    if looks_like_svg(&bytes) {
        return vector::decode_svg_bytes(&bytes, path.parent());
    }
    if image::guess_format(&bytes).ok() == Some(ImageFormat::Jpeg) {
        return decode_jpeg_thumbnail(&bytes, min_longest_side);
    }
    decode_bytes(&bytes)
}

/// Decodes a JPEG at a reduced IDCT scale for thumbnails.
///
/// Falls back to the full [`decode_bytes`] path when the reduced scale would
/// not be at least `min_longest_side` (the source is already small), or when
/// the JPEG cannot be reduced (lossless coding, unknown height, ...).
fn decode_jpeg_thumbnail(bytes: &[u8], min_longest_side: u32) -> Result<DecodedImage, DecodeError> {
    // zune's own size caps are left unlimited on purpose: the
    // `validate_dimensions` checks below reject oversized images with
    // WinPic's `MAX_IMAGE_DIMENSION` limit (and concrete dimensions)
    // instead of an opaque zune-side failure.
    let options = DecoderOptions::default()
        .set_strict_mode(false)
        .set_max_width(usize::MAX)
        .set_max_height(usize::MAX)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|err| map_zune_error(err, None, None))?;
    let Some((width, height)) = decoder.dimensions() else {
        return decode_bytes(bytes);
    };
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return decode_bytes(bytes);
    };
    validate_dimensions(width, height, Some(ImageFormat::Jpeg))?;
    let Some(scale) = jpeg_thumbnail_scale(width, height, min_longest_side) else {
        return decode_bytes(bytes);
    };
    // `scaled_dimensions` returns `None` for lossless JPEG or an unknown
    // height (DNL); both are handled by the regular full decode path.
    let Some((out_w, out_h)) = decoder.scaled_dimensions(scale) else {
        return decode_bytes(bytes);
    };
    let (Ok(out_w), Ok(out_h)) = (u32::try_from(out_w), u32::try_from(out_h)) else {
        return decode_bytes(bytes);
    };
    validate_dimensions(out_w, out_h, Some(ImageFormat::Jpeg))?;
    // The final RGBA8 buffer is bounded by the runtime decode budget.
    check_rgba_allocation(out_w, out_h)?;
    let Some(rgb_len) = decoder.scaled_output_buffer_size(scale) else {
        return decode_bytes(bytes);
    };
    // Guard against a future zune-jpeg changing what the scaled buffer
    // holds: it must be exactly out_w * out_h RGB8 pixels, otherwise fall
    // back to the full decode instead of silently truncating/misreading.
    let expected_rgb_len = (u64::from(out_w) * u64::from(out_h) * 3) as usize;
    if rgb_len != expected_rgb_len {
        crate::trace::log(format!(
            "thumbnail: zune scaled buffer is {rgb_len} bytes, expected {expected_rgb_len} for {out_w}x{out_h} RGB; falling back to full decode"
        ));
        return decode_bytes(bytes);
    }
    let decode_budget = crate::memory::decode_alloc_budget();
    if rgb_len as u64 > decode_budget {
        return Err(DecodeError::Alloc {
            width: Some(out_w),
            height: Some(out_h),
            required_bytes: Some(rgb_len as u64),
            limit_bytes: decode_budget,
        });
    }
    let orientation = decoder
        .exif()
        .and_then(|exif| Orientation::from_exif_chunk(exif))
        .unwrap_or(Orientation::NoTransforms);
    let icc_profile = decoder.icc_profile().filter(|profile| !profile.is_empty());
    let mut rgb = vec![0u8; rgb_len];
    if let Err(err) = decoder.decode_scaled_into(scale, &mut rgb) {
        // Oversized dimensions keep the precise error; every other failure
        // (e.g. a JPEG flavour reduced-IDCT cannot handle) falls back to
        // the full decode, which reports any real corruption itself. The
        // fallback is thumbnail-only, so its cost is acceptable.
        if matches!(err, zune_jpeg::errors::DecodeErrors::LargeDimensions(_)) {
            return Err(map_zune_error(err, Some(width), Some(height)));
        }
        crate::trace::log(format!(
            "thumbnail: reduced-IDCT decode failed ({err}); falling back to full decode"
        ));
        return decode_bytes(bytes);
    }
    debug_assert_eq!(rgb.len(), expected_rgb_len);
    if orientation != Orientation::NoTransforms {
        // Length was verified against out_w*out_h*3 above, so this cannot
        // fail; fall back instead of panicking if that ever changes.
        let Some(buffer) = image::ImageBuffer::from_raw(out_w, out_h, rgb) else {
            return decode_bytes(bytes);
        };
        let mut oriented = DynamicImage::ImageRgb8(buffer);
        oriented.apply_orientation(orientation);
        let buffer = oriented.into_rgb8();
        let (rot_w, rot_h) = (buffer.width(), buffer.height());
        rgb = buffer.into_raw();
        let mut decoded = DecodedImage::from_rgb(rot_w, rot_h, rgb).with_icc_profile(icc_profile);
        validate_dimensions(decoded.width, decoded.height, Some(ImageFormat::Jpeg))?;
        crate::color::manage_image(&mut decoded);
        return Ok(decoded);
    }
    let mut decoded = DecodedImage::from_rgb(out_w, out_h, rgb).with_icc_profile(icc_profile);
    validate_dimensions(decoded.width, decoded.height, Some(ImageFormat::Jpeg))?;
    crate::color::manage_image(&mut decoded);
    Ok(decoded)
}

/// Smallest reduced-IDCT scale whose longest side is at least `target`.
///
/// Returns `None` when even the full-size image is smaller than `target` (or
/// when `target` is 0); the caller then uses the normal full decode.
fn jpeg_thumbnail_scale(width: u32, height: u32, target: u32) -> Option<zune_jpeg::JpegScale> {
    use zune_jpeg::JpegScale;
    const SCALES: [JpegScale; 7] = [
        JpegScale::Eighth,
        JpegScale::Quarter,
        JpegScale::ThreeEighths,
        JpegScale::Half,
        JpegScale::FiveEighths,
        JpegScale::ThreeQuarters,
        JpegScale::SevenEighths,
    ];
    let target = u64::from(target);
    if target == 0 {
        return None;
    }
    for scale in SCALES {
        let numerator = scale.numerator() as u64;
        let denominator = scale.denominator() as u64;
        let scaled_w = (u64::from(width) * numerator).div_ceil(denominator);
        let scaled_h = (u64::from(height) * numerator).div_ceil(denominator);
        if scaled_w.max(scaled_h) >= target {
            return Some(scale);
        }
    }
    None
}

/// Translates a zune-jpeg error into a [`DecodeError`].
fn map_zune_error(
    err: zune_jpeg::errors::DecodeErrors,
    width: Option<u32>,
    height: Option<u32>,
) -> DecodeError {
    match err {
        zune_jpeg::errors::DecodeErrors::LargeDimensions(_) => DecodeError::TooLarge {
            width,
            height,
            max_dimension: MAX_IMAGE_DIMENSION,
        },
        other => DecodeError::Image {
            format: Some(ImageFormat::Jpeg),
            message: other.to_string(),
        },
    }
}

/// Reads and decodes the image file at `path` into a full [`ImageAsset`].
///
/// Animated GIF and WebP files yield all of their frames; every other file
/// yields [`ImageAsset::Static`]. The file is read with [`read_file_shared`], so
/// the source size limit and zero-hold I/O guarantees apply here as well.
pub fn decode_asset_file(path: &Path) -> Result<ImageAsset, DecodeError> {
    let bytes = read_file_shared(path).map_err(|err| DecodeError::Io {
        path: path.to_path_buf(),
        kind: err.kind(),
        message: err.to_string(),
    })?;
    if looks_like_svg(&bytes) {
        return vector::decode_svg_bytes(&bytes, path.parent()).map(ImageAsset::Static);
    }
    decode_asset_bytes(&bytes)
}

/// Decodes an image held in memory into a full [`ImageAsset`].
///
/// GIF and animated WebP files decode every frame (already composited to the
/// full canvas, RGBA8, with EXIF orientation applied for WebP); frames with a
/// zero delay are shown for 100 ms. Animations over [`MAX_ANIMATION_FRAMES`]
/// frames or [`MAX_ANIMATION_TOTAL_BYTES`] RGBA bytes are rejected with
/// [`DecodeError::AnimationTooLarge`] while collecting frames, so an oversized
/// animation is not fully materialised first. Files with a single frame are
/// returned as [`ImageAsset::Static`].
pub fn decode_asset_bytes(bytes: &[u8]) -> Result<ImageAsset, DecodeError> {
    if looks_like_svg(bytes) {
        return vector::decode_svg_bytes(bytes, None).map(ImageAsset::Static);
    }
    let format = sniff_format(bytes)?;
    match format {
        ImageFormat::Gif => decode_gif_asset(bytes),
        ImageFormat::WebP => decode_webp_asset(bytes),
        _ => decode_bytes(bytes).map(ImageAsset::Static),
    }
}

/// Decodes a GIF file into an asset, keeping every frame of an animation.
fn decode_gif_asset(bytes: &[u8]) -> Result<ImageAsset, DecodeError> {
    let probe = Probe {
        bytes,
        format: ImageFormat::Gif,
    };
    let mut decoder =
        GifDecoder::new(Cursor::new(bytes)).map_err(|err| map_image_error(err, probe, None))?;
    // `GifDecoder::new` starts with no limits; apply our dimension and memory
    // limits before any frame is read.
    decoder
        .set_limits(decode_limits())
        .map_err(|err| map_image_error(err, probe, None))?;
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height, Some(ImageFormat::Gif))?;
    check_rgba_allocation(width, height)?;

    // Parse the NETSCAPE/ANIMEXTS application extension ourselves so that a GIF
    // without one plays exactly once (the `image` crate reports that case as
    // infinite).
    let loop_count = gif_loop_count(bytes);
    let icc_profile = decoder.icc_profile().ok().flatten();

    let mut frames = collect_animation_frames(
        decoder.into_frames(),
        probe,
        Orientation::NoTransforms,
        AnimationBudget::default(),
    )?;
    if frames.is_empty() {
        return Err(DecodeError::Image {
            format: Some(ImageFormat::Gif),
            message: "GIF contains no frames".to_owned(),
        });
    }
    // M5b: apply the embedded ICC profile before the single-frame early return,
    // otherwise a one-frame GIF would skip the sRGB conversion.
    if let Some(profile) = icc_profile {
        crate::color::manage_frames(&mut frames, &profile);
    }
    if frames.len() == 1 {
        return Ok(ImageAsset::Static(frames.pop().expect("one frame").image));
    }
    Ok(ImageAsset::Animated { frames, loop_count })
}

/// Decodes a WebP file into an asset, keeping every frame when it is animated.
fn decode_webp_asset(bytes: &[u8]) -> Result<ImageAsset, DecodeError> {
    let probe = Probe {
        bytes,
        format: ImageFormat::WebP,
    };
    let mut decoder =
        WebPDecoder::new(Cursor::new(bytes)).map_err(|err| map_image_error(err, probe, None))?;
    if !decoder.has_animation() {
        return decode_bytes(bytes).map(ImageAsset::Static);
    }
    let (width, height) = decoder.dimensions();
    validate_dimensions(width, height, Some(ImageFormat::WebP))?;
    check_rgba_allocation(width, height)?;
    // Read the orientation before `into_frames` consumes the decoder; every
    // frame is transformed below.
    let orientation = webp_orientation(&mut decoder, probe, Some((width, height)))?;
    // WebP's loop count is the total number of cycles, while our `LoopCount`
    // counts extra passes after the first; convert (0 is infinite).
    let loop_count = match AnimationDecoder::loop_count(&decoder) {
        ImageLoopCount::Infinite => LoopCount::Infinite,
        ImageLoopCount::Finite(cycles) => LoopCount::Finite(cycles.get().saturating_sub(1)),
    };
    let icc_profile = decoder.icc_profile().ok().flatten();

    let mut frames = collect_animation_frames(
        decoder.into_frames(),
        probe,
        orientation,
        AnimationBudget::default(),
    )?;
    if frames.is_empty() {
        return Err(DecodeError::Image {
            format: Some(ImageFormat::WebP),
            message: "animated WebP contains no frames".to_owned(),
        });
    }
    // M5b: apply the embedded ICC profile before the single-frame early return.
    if let Some(profile) = icc_profile {
        crate::color::manage_frames(&mut frames, &profile);
    }
    if frames.len() == 1 {
        return Ok(ImageAsset::Static(frames.pop().expect("one frame").image));
    }
    Ok(ImageAsset::Animated { frames, loop_count })
}

/// Limits applied while collecting animation frames. Tests use small values so
/// the budget logic can be exercised without huge fixtures.
#[derive(Debug, Clone, Copy)]
struct AnimationBudget {
    max_frames: usize,
    max_bytes: u64,
}

impl Default for AnimationBudget {
    fn default() -> Self {
        Self {
            max_frames: MAX_ANIMATION_FRAMES,
            max_bytes: MAX_ANIMATION_TOTAL_BYTES,
        }
    }
}

/// Collects every frame of an animation while enforcing the frame-count and
/// total-memory budgets as frames arrive.
fn collect_animation_frames(
    frames: image::Frames<'_>,
    probe: Probe<'_>,
    orientation: Orientation,
    budget: AnimationBudget,
) -> Result<Vec<AnimationFrame>, DecodeError> {
    let mut collected: Vec<AnimationFrame> = Vec::new();
    let mut total_bytes: u64 = 0;
    for frame in frames {
        let frame = frame.map_err(|err| map_image_error(err, probe, None))?;
        let delay = Duration::from(frame.delay());
        let delay = if delay.is_zero() {
            ZERO_DELAY_FALLBACK
        } else {
            delay
        };
        let buffer = frame.into_buffer();
        let mut image = DecodedImage::new(buffer.width(), buffer.height(), buffer.into_raw());
        if orientation != Orientation::NoTransforms {
            let mut oriented = DynamicImage::ImageRgba8(image_to_rgba_buffer(image));
            oriented.apply_orientation(orientation);
            let rgba = oriented.into_rgba8();
            image = DecodedImage::new(rgba.width(), rgba.height(), rgba.into_raw());
        }
        validate_dimensions(image.width, image.height, Some(probe.format))?;
        let expected = check_rgba_allocation(image.width, image.height)?;
        if image.rgba_len() != expected {
            return Err(DecodeError::Image {
                format: Some(probe.format),
                message: format!(
                    "animation frame is {} RGBA bytes but a {}x{} image requires {expected} bytes",
                    image.rgba_len(),
                    image.width,
                    image.height
                ),
            });
        }

        let frame_bytes = expected;
        let next_total = total_bytes.saturating_add(frame_bytes);
        let next_count = collected.len() + 1;
        if next_count > budget.max_frames || next_total > budget.max_bytes {
            return Err(DecodeError::AnimationTooLarge {
                frames: next_count,
                max_frames: budget.max_frames,
                bytes: next_total,
                max_bytes: budget.max_bytes,
            });
        }
        total_bytes = next_total;
        collected.push(AnimationFrame { image, delay });
    }
    Ok(collected)
}

/// Reads the EXIF orientation of a WebP decoder.
///
/// WebP EXIF chunks commonly start with an `Exif\0\0` header, which the
/// `image` crate's `Orientation::from_exif_chunk` does not skip; strip it
/// before parsing the TIFF header.
fn webp_orientation<D: ImageDecoder + ?Sized>(
    decoder: &mut D,
    probe: Probe<'_>,
    dimensions: Option<(u32, u32)>,
) -> Result<Orientation, DecodeError> {
    let exif = decoder
        .exif_metadata()
        .map_err(|err| map_image_error(err, probe, dimensions))?;
    Ok(exif
        .as_deref()
        .and_then(|chunk| {
            Orientation::from_exif_chunk(chunk.strip_prefix(b"Exif\0\0").unwrap_or(chunk))
        })
        .unwrap_or(Orientation::NoTransforms))
}

/// Turns a decoded image into an owned RGBA buffer for orientation transforms.
fn image_to_rgba_buffer(image: DecodedImage) -> image::RgbaImage {
    let (width, height) = (image.width, image.height);
    image::RgbaImage::from_raw(width, height, image.rgba_bytes().into_owned())
        .expect("decoder always produces a tightly packed RGBA buffer")
}

/// Reads the GIF loop count by walking the GIF block structure.
///
/// Only a real Application Extension block (`0x21 0xFF 0x0B`) whose 11-byte
/// identifier is `NETSCAPE2.0` or `ANIMEXTS1.0` is considered; the payload is
/// then read as sub-blocks and the `0x03 0x01 <u16 LE>` loop sub-block is
/// parsed. Scanning raw bytes would risk matching the identifier inside
/// comment extensions or LZW data, so block framing is validated here.
///
/// Returns `Finite(0)` (play once) when no loop extension exists.
fn gif_loop_count(bytes: &[u8]) -> LoopCount {
    const IDENTIFIERS: [&[u8]; 2] = [b"NETSCAPE2.0", b"ANIMEXTS1.0"];
    let Some(mut cursor) = GifCursor::new(bytes) else {
        return LoopCount::Finite(0);
    };
    loop {
        match cursor.next_block() {
            Some(GifBlock::Application { identifier, data }) => {
                if IDENTIFIERS.contains(&identifier) && data.len() >= 3 && data[0] == 0x01 {
                    let count = u16::from_le_bytes([data[1], data[2]]);
                    return if count == 0 {
                        LoopCount::Infinite
                    } else {
                        LoopCount::Finite(u32::from(count))
                    };
                }
            }
            Some(GifBlock::Other) => {}
            None => return LoopCount::Finite(0),
        }
    }
}

/// A block found by [`GifCursor`] that the loop-count parser cares about.
enum GifBlock<'a> {
    /// An Application Extension with its 11-byte identifier and the first
    /// sub-block of data (subsequent sub-blocks are not needed for loop counts).
    Application {
        identifier: &'a [u8],
        data: &'a [u8],
    },
    /// Any other block (image, comment, plain-text extension, unknown).
    Other,
}

/// Minimal GIF block walker used to locate application extensions.
///
/// It validates the header, skips the logical screen descriptor and any
/// global/local colour tables, and walks image/extension blocks through their
/// sub-block chains. Malformed or truncated input simply ends the walk.
struct GifCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> GifCursor<'a> {
    fn new(bytes: &'a [u8]) -> Option<Self> {
        // Header (6) + logical screen descriptor (7).
        if bytes.len() < 13 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
            return None;
        }
        let packed = bytes[10];
        let mut pos: usize = 13;
        if packed & 0x80 != 0 {
            // Global colour table: 3 bytes per entry, 2^(N+1) entries.
            let entries = 1usize << (usize::from(packed & 0x07) + 1);
            pos = pos.checked_add(entries * 3)?;
        }
        if pos > bytes.len() {
            return None;
        }
        Some(Self { bytes, pos })
    }

    fn read_u8(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.pos)?;
        self.pos += 1;
        Some(byte)
    }

    fn read_slice(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    /// Skips a chain of data sub-blocks (each: size byte, then `size` bytes)
    /// and returns the first sub-block's data (without its size byte), if any.
    fn skip_sub_blocks(&mut self) -> Option<&'a [u8]> {
        let mut first: Option<&'a [u8]> = None;
        loop {
            let size = self.read_u8()? as usize;
            if size == 0 {
                return first;
            }
            let data = self.read_slice(size)?;
            if first.is_none() {
                first = Some(data);
            }
        }
    }

    /// Skips a colour table of `2^(packed & 7 + 1)` RGB entries.
    fn skip_color_table(&mut self, packed: u8) -> Option<()> {
        if packed & 0x80 != 0 {
            let entries = 1usize << (usize::from(packed & 0x07) + 1);
            self.read_slice(entries * 3)?;
        }
        Some(())
    }

    /// Advances to the next top-level block; `None` at the trailer, end of data
    /// or on malformed input.
    fn next_block(&mut self) -> Option<GifBlock<'a>> {
        match self.read_u8()? {
            0x3B => None, // trailer
            0x21 => {
                // Extension: label, then sub-blocks.
                let label = self.read_u8()?;
                if label == 0xFF {
                    // Application Extension: fixed block size 0x0B + identifier.
                    let size = self.read_u8()?;
                    if size != 0x0B {
                        return None;
                    }
                    let identifier = self.read_slice(11)?;
                    let data = self.skip_sub_blocks()?;
                    Some(GifBlock::Application { identifier, data })
                } else {
                    self.skip_sub_blocks()?;
                    Some(GifBlock::Other)
                }
            }
            0x2C => {
                // Image descriptor: 9 bytes, optional local colour table, LZW
                // minimum code size, then the image data sub-blocks.
                let descriptor = self.read_slice(9)?;
                self.skip_color_table(descriptor[8])?;
                self.read_u8()?; // LZW minimum code size
                self.skip_sub_blocks()?;
                Some(GifBlock::Other)
            }
            _ => None,
        }
    }
}

/// Decodes an image held entirely in memory.
///
/// The format is sniffed from the first bytes of `bytes` (JPEG, PNG, WebP, GIF
/// and BMP are supported). EXIF orientation is applied, animated GIF/WebP files
/// yield their first frame, and the result is tight straight-alpha RGBA8.
///
/// `bytes` is never written to disk and no external decoder or process is
/// involved.
pub fn decode_bytes(bytes: &[u8]) -> Result<DecodedImage, DecodeError> {
    if looks_like_svg(bytes) {
        return vector::decode_svg_bytes(bytes, None);
    }
    let reader = open_reader(bytes)?;
    let format = reader
        .format()
        .expect("open_reader only returns readers with a validated format");
    let probe = Probe { bytes, format };

    // Building the decoder parses the header and applies the strict dimension
    // limits. For formats whose decoder cannot honour the limits at construction
    // time (everything except PNG) `ImageReader::into_decoder` calls `set_limits`
    // right away, which performs the dimension check without touching pixel data.
    let mut decoder = reader
        .into_decoder()
        .map_err(|err| map_image_error(err, probe, None))?;

    let (width, height) = decoder.dimensions();

    // Defence in depth: never allocate for an image that exceeds the limits, even
    // if some future decoder ignored the `Limits` we handed to the reader.
    validate_dimensions(width, height, Some(format))?;

    // The final RGBA8 buffer must fit in the decode budget. Checked before the
    // decoder allocates anything (BMP/WebP ignore `Limits::max_alloc`).
    let decode_budget = crate::memory::decode_alloc_budget();
    check_rgba_allocation(width, height)?;

    // The decoder's native output buffer must fit as well. This matters for
    // 16-bit RGBA sources, whose native buffer is 8 bytes per pixel while the
    // final RGBA8 buffer is only 4; `decoder_to_vec` would otherwise allocate it
    // without consulting `max_alloc` for BMP/WebP.
    let decoded_bytes = decoder.total_bytes();
    if decoded_bytes > decode_budget {
        return Err(DecodeError::Alloc {
            width: Some(width),
            height: Some(height),
            required_bytes: Some(decoded_bytes),
            limit_bytes: decode_budget,
        });
    }

    // EXIF orientation and the ICC profile must be read from the decoder
    // before it is consumed by `DynamicImage::from_decoder`. WebP needs
    // special handling because its EXIF chunk commonly carries an
    // `Exif\0\0` header that `image`'s own orientation helper does not skip.
    // An unreadable ICC profile must never fail the decode: colour management
    // is an enhancement, the pixels are still shown.
    let orientation = if format == ImageFormat::WebP {
        webp_orientation(&mut decoder, probe, Some((width, height)))?
    } else {
        decoder
            .orientation()
            .map_err(|err| map_image_error(err, probe, Some((width, height))))?
    };
    let icc_profile = match decoder.icc_profile() {
        Ok(Some(profile)) if !profile.is_empty() => Some(profile),
        Ok(_) => None,
        Err(err) => {
            crate::trace::log(format!(
                "ICC profile unreadable for {format:?} ({}x{height}): {err}",
                width
            ));
            None
        }
    };

    let mut image = DynamicImage::from_decoder(decoder)
        .map_err(|err| map_image_error(err, probe, Some((width, height))))?;

    // Rotate/flip into the upright orientation. Transposing orientations swap
    // width and height, which is why the checks below run on the final size again.
    image.apply_orientation(orientation);

    let (out_width, out_height) = (image.width(), image.height());
    validate_dimensions(out_width, out_height, Some(format))?;
    // The RGBA-equivalent size must fit the decode budget (checked before
    // allocation above for the pre-orientation size; re-checked for the
    // upright size, which has the same pixel count).
    check_rgba_allocation(out_width, out_height)?;

    // Keep the decoder's native storage when it has no alpha: RGB8 sources
    // (JPEG, opaque PNG/BMP) stay RGB8 in the CPU cache and are expanded to
    // RGBA8 per GPU tile at upload time, which also removes the transient
    // "native RGB8 + full RGBA8" double buffer. Luma8 is expanded to RGB8.
    // Everything else goes through RGBA8; `DecodedImage::new` compacts fully
    // opaque results back to RGB8 in place.
    let mut decoded = match image {
        DynamicImage::ImageRgb8(buffer) => {
            DecodedImage::from_rgb(out_width, out_height, buffer.into_raw())
        }
        DynamicImage::ImageLuma8(buffer) => {
            let rgb = DynamicImage::ImageLuma8(buffer).into_rgb8();
            DecodedImage::from_rgb(out_width, out_height, rgb.into_raw())
        }
        image => {
            let rgba = image.into_rgba8();
            let raw = rgba.into_raw();
            let expected_len = (u64::from(out_width) * u64::from(out_height) * 4) as usize;
            if raw.len() != expected_len {
                return Err(DecodeError::Image {
                    format: Some(format),
                    message: format!(
                        "decoded RGBA buffer is {} bytes but a {out_width}x{out_height} image requires {expected_len} bytes",
                        raw.len()
                    ),
                });
            }
            if format == ImageFormat::Jpeg {
                // JPEG has no alpha channel: the flag is known without a scan.
                DecodedImage::from_rgba(out_width, out_height, raw, true)
            } else {
                DecodedImage::new(out_width, out_height, raw)
            }
        }
    }
    .with_icc_profile(icc_profile);
    // M5b: convert embedded non-sRGB ICC profiles to sRGB before the image is
    // cached. `opaque` is unaffected (only RGB values change).
    crate::color::manage_image(&mut decoded);
    Ok(decoded)
}

// --------------------------------------------------------------------------- //
// Internal helpers
// --------------------------------------------------------------------------- //

/// Everything needed to produce good errors for a given input without keeping a
/// decoder alive.
#[derive(Clone, Copy)]
struct Probe<'a> {
    bytes: &'a [u8],
    format: ImageFormat,
}

impl Probe<'_> {
    /// Re-parses the header without any limits to report the real dimensions of
    /// an image that the limited decode rejected as too large. Best effort.
    fn dimensions(self) -> (Option<u32>, Option<u32>) {
        let mut reader = ImageReader::with_format(Cursor::new(self.bytes), self.format);
        reader.no_limits();
        match reader.into_dimensions() {
            Ok((width, height)) => (Some(width), Some(height)),
            Err(_) => (None, None),
        }
    }
}

/// The five formats this decoder supports in M1.
#[inline]
fn is_supported_format(format: ImageFormat) -> bool {
    matches!(
        format,
        ImageFormat::Jpeg
            | ImageFormat::Png
            | ImageFormat::WebP
            | ImageFormat::Gif
            | ImageFormat::Bmp
    )
}

/// Decode limits handed to `ImageReader` (strict dimension caps + allocation
/// budget).
fn decode_limits() -> Limits {
    // `Limits` is `#[non_exhaustive]`, so it has to be configured field by field.
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(crate::memory::decode_alloc_budget());
    limits
}

/// Guesses the format from the content (never from a file name) and returns a
/// reader configured with the decode limits, or an error for unknown /
/// unsupported formats.
fn sniff_format(bytes: &[u8]) -> Result<ImageFormat, DecodeError> {
    let format = image::guess_format(bytes).map_err(|_| DecodeError::UnknownFormat)?;
    if is_supported_format(format) {
        Ok(format)
    } else {
        Err(DecodeError::UnsupportedFormat(format))
    }
}

/// Guesses the format from the content (never from a file name) and returns a
/// reader configured with the decode limits, or an error for unknown /
/// unsupported formats.
fn open_reader(bytes: &[u8]) -> Result<ImageReader<Cursor<&'_ [u8]>>, DecodeError> {
    // `with_guessed_format` only fails if the reader itself fails; a `Cursor`
    // over a slice cannot, but map the error anyway instead of unwrapping.
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| DecodeError::Image {
            format: None,
            message: format!("failed to inspect image header: {err}"),
        })?;
    match reader.format() {
        Some(format) if is_supported_format(format) => {
            reader.limits(decode_limits());
            Ok(reader)
        }
        Some(format) => Err(DecodeError::UnsupportedFormat(format)),
        None => Err(DecodeError::UnknownFormat),
    }
}

/// Rejects empty or oversized dimensions; `format` only enriches the message.
fn validate_dimensions(
    width: u32,
    height: u32,
    format: Option<ImageFormat>,
) -> Result<(), DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::Image {
            format,
            message: format!("decoded image has an empty dimension ({width}x{height})"),
        });
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(DecodeError::TooLarge {
            width: Some(width),
            height: Some(height),
            max_dimension: MAX_IMAGE_DIMENSION,
        });
    }
    Ok(())
}

/// Checks that the final RGBA8 buffer for `width` x `height` fits in the
/// runtime decode budget (see [`crate::memory::decode_alloc_budget`]) and
/// returns its exact byte length.
fn check_rgba_allocation(width: u32, height: u32) -> Result<u64, DecodeError> {
    let limit = crate::memory::decode_alloc_budget();
    let Some(bytes) = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return Err(DecodeError::Alloc {
            width: Some(width),
            height: Some(height),
            required_bytes: None,
            limit_bytes: limit,
        });
    };
    if bytes > limit {
        return Err(DecodeError::Alloc {
            width: Some(width),
            height: Some(height),
            required_bytes: Some(bytes),
            limit_bytes: limit,
        });
    }
    Ok(bytes)
}

/// Translates an [`ImageError`] into a [`DecodeError`], enriching limit errors
/// with the best dimension information available.
///
/// `dims` is `Some` once the decoder has been built and its dimensions are known;
/// `probe` re-reads the header when a limit error happens before that point.
fn map_image_error(err: ImageError, probe: Probe<'_>, dims: Option<(u32, u32)>) -> DecodeError {
    let message = err.to_string();
    match &err {
        ImageError::Limits(limit) => match limit.kind() {
            LimitErrorKind::DimensionError => {
                let (width, height) = match dims {
                    Some((width, height)) => (Some(width), Some(height)),
                    None => probe.dimensions(),
                };
                DecodeError::TooLarge {
                    width,
                    height,
                    max_dimension: MAX_IMAGE_DIMENSION,
                }
            }
            LimitErrorKind::InsufficientMemory => {
                let (width, height) = match dims {
                    Some((width, height)) => (Some(width), Some(height)),
                    None => (None, None),
                };
                DecodeError::Alloc {
                    width,
                    height,
                    required_bytes: None,
                    limit_bytes: crate::memory::decode_alloc_budget(),
                }
            }
            _ => DecodeError::Image {
                format: Some(probe.format),
                message,
            },
        },
        // The only reader used here is an in-memory `Cursor`, so an `IoError`
        // from the image crate means the data ended prematurely (or was invalid)
        // rather than a real file-system failure: report it as a corrupt image.
        // Decoding / Encoding / Parameter / Unsupported are also failures of this
        // particular image, not of the source I/O.
        _ => DecodeError::Image {
            format: Some(probe.format),
            message,
        },
    }
}

#[cfg(test)]
mod tests;
mod vector;

pub use vector::looks_like_svg;
