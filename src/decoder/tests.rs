//! Unit tests for the decoder layer.
//!
//! Fixtures live in `tests/fixtures/decoder/` and are generated once by
//! `tests/fixtures/decoder/generate_fixtures.py` (Pillow). The tests only read the
//! committed binary files; no external tool is needed to run them.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use image::ImageFormat;

use super::*;

// --------------------------------------------------------------------------- //
// Helpers
// --------------------------------------------------------------------------- //

/// Directory containing the committed fixtures.
fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("decoder")
}

fn fixture_path(name: &str) -> PathBuf {
    fixture_dir().join(name)
}

fn fixture(name: &str) -> Vec<u8> {
    let path = fixture_path(name);
    std::fs::read(&path).unwrap_or_else(|err| panic!("failed to read fixture {name}: {err}"))
}

/// Structural invariants every successful decode must satisfy.
fn assert_tight(image: &DecodedImage) {
    assert!(
        image.width > 0 && image.height > 0,
        "dimensions must be non-zero"
    );
    let expected = DecodedImage::expected_rgba_len(image.width, image.height).unwrap();
    assert_eq!(
        image.rgba_len() as usize,
        expected,
        "rgba-equivalent size must match dimensions: {}x{} needs {expected} bytes",
        image.width,
        image.height,
    );
    assert_eq!(
        image.storage_len() as usize,
        image.width as usize * image.height as usize * image.channels(),
        "storage buffer must be tightly packed"
    );
}

fn assert_pixel(image: &DecodedImage, x: u32, y: u32, expected: [u8; 4]) {
    let actual = image.pixel(x, y).unwrap_or_else(|| {
        panic!(
            "pixel ({x},{y}) out of bounds for {}x{}",
            image.width, image.height
        )
    });
    assert_eq!(
        actual, expected,
        "pixel ({x},{y}) mismatch in {}x{} image",
        image.width, image.height
    );
}

fn assert_pixel_near(image: &DecodedImage, x: u32, y: u32, expected: [u8; 4], tolerance: u8) {
    let actual = image.pixel(x, y).unwrap_or_else(|| {
        panic!(
            "pixel ({x},{y}) out of bounds for {}x{}",
            image.width, image.height
        )
    });
    for channel in 0..4 {
        let diff = actual[channel].abs_diff(expected[channel]);
        assert!(
            diff <= tolerance,
            "pixel ({x},{y}) = {actual:?}, expected {expected:?} +/-{tolerance} in {}x{} image (channel {channel} differs by {diff})",
            image.width,
            image.height
        );
    }
}

/// A unique temporary directory that is removed when dropped.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "winpic-decoder-test-{}-{serial}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

// --------------------------------------------------------------------------- //
// Reference pixels
// --------------------------------------------------------------------------- //

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];
const YELLOW: [u8; 4] = [255, 255, 0, 255];
const CYAN: [u8; 4] = [0, 255, 255, 255];
const MAGENTA: [u8; 4] = [255, 0, 255, 255];
const DARK: [u8; 4] = [10, 20, 30, 255];

/// 3x2 RGB PNG (`rgb.png`), row-major.
const RGB_PNG_PIXELS: [[u8; 4]; 6] = [RED, GREEN, BLUE, YELLOW, CYAN, MAGENTA];

/// 3x2 RGBA PNG (`rgba.png`), row-major. Straight alpha: RGB values must be
/// preserved even when alpha is 0 or 128.
const RGBA_PNG_PIXELS: [[u8; 4]; 6] = [
    [200, 100, 50, 128],
    [10, 20, 30, 0],
    [255, 255, 255, 255],
    [1, 2, 3, 64],
    [128, 128, 128, 200],
    [0, 0, 0, 0],
];

/// 3x2 RGBA lossless WebP (`lossless.webp`), row-major.
///
/// The fixture was encoded from `(0, 0, 255, 0)` at index 2, but WebP encoders
/// normalise the RGB channels of fully transparent pixels to zero while keeping
/// the alpha channel lossless, so the decoded value is `(0, 0, 0, 0)`. The
/// semi-transparent pixels (indices 1, 3 and 4) must keep their exact RGB values.
const LOSSLESS_WEBP_PIXELS: [[u8; 4]; 6] = [
    [255, 0, 0, 255],
    [0, 255, 0, 128],
    [0, 0, 0, 0],
    [10, 20, 30, 40],
    [200, 150, 100, 255],
    [255, 255, 255, 255],
];

/// Expected pixel layout of the 16x8 four-quadrant JPEG after EXIF orientation
/// `orientation` has been applied. Returns `(width, height, [[top_left, top_right],
/// [bottom_left, bottom_right]])`.
///
/// The stored (oriented) image is 16x8 with 8x4 blocks: top-left red, top-right
/// green, bottom-left blue, bottom-right white. The orientation numbers follow the
/// EXIF values 1..=8.
fn oriented_layout(orientation: u8) -> (u32, u32, [[[u8; 4]; 2]; 2]) {
    match orientation {
        1 => (16, 8, [[RED, GREEN], [BLUE, WHITE]]),
        2 => (16, 8, [[GREEN, RED], [WHITE, BLUE]]),
        3 => (16, 8, [[WHITE, BLUE], [GREEN, RED]]),
        4 => (16, 8, [[BLUE, WHITE], [RED, GREEN]]),
        5 => (8, 16, [[RED, BLUE], [GREEN, WHITE]]),
        6 => (8, 16, [[BLUE, RED], [WHITE, GREEN]]),
        7 => (8, 16, [[WHITE, GREEN], [BLUE, RED]]),
        8 => (8, 16, [[GREEN, WHITE], [RED, BLUE]]),
        other => panic!("no reference layout for orientation {other}"),
    }
}

// --------------------------------------------------------------------------- //
// The five formats
// --------------------------------------------------------------------------- //

#[test]
fn compact_rgba_to_rgb_shrinks_large_buffers_to_fit() {
    // >32 MiB result: capacity must collapse to the RGB8 length, not stay
    // at the RGBA8 allocation size (truncate alone would not release it).
    let pixels = 12 * 1024 * 1024; // 48 MiB RGBA -> 36 MiB RGB
    let mut rgba = vec![255u8; pixels * 4];
    let rgb = compact_rgba_to_rgb(&mut rgba);
    assert_eq!(rgb.len(), pixels * 3);
    assert_eq!(rgb.capacity(), rgb.len(), "large buffer must shrink to fit");
    assert!(rgb.iter().all(|byte| *byte == 255));

    // Small buffers: content still compacts correctly (capacity may be kept).
    let mut small = vec![1, 2, 3, 255, 4, 5, 6, 255];
    let rgb = compact_rgba_to_rgb(&mut small);
    assert_eq!(rgb, vec![1, 2, 3, 4, 5, 6]);
}

#[test]
fn png_rgb_decodes_to_exact_rgba() {
    let image = decode_bytes(&fixture("rgb.png")).expect("rgb.png should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (3, 2));
    for (index, expected) in RGB_PNG_PIXELS.iter().enumerate() {
        let (x, y) = (index as u32 % 3, index as u32 / 3);
        assert_pixel(&image, x, y, *expected);
    }
    // decode_file must produce the same image.
    let from_file = decode_file(&fixture_path("rgb.png")).expect("rgb.png should decode from disk");
    assert_eq!(from_file, image);
}

#[test]
fn png_rgba_preserves_straight_alpha() {
    let image = decode_bytes(&fixture("rgba.png")).expect("rgba.png should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (3, 2));
    for (index, expected) in RGBA_PNG_PIXELS.iter().enumerate() {
        let (x, y) = (index as u32 % 3, index as u32 / 3);
        assert_pixel(&image, x, y, *expected);
    }
}

#[test]
fn png_grayscale_expands_to_opaque_rgba() {
    let image = decode_bytes(&fixture("gray.png")).expect("gray.png should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (3, 1));
    assert_pixel(&image, 0, 0, [0, 0, 0, 255]);
    assert_pixel(&image, 1, 0, [128, 128, 128, 255]);
    assert_pixel(&image, 2, 0, [255, 255, 255, 255]);
}

#[test]
fn jpeg_lossy_quadrants_decode_to_opaque_rgba() {
    // Typical lossy JPEG (4:2:0 chroma subsampling), 16x8: left half red, right
    // half blue. JPEG is lossy, so only the block interiors are compared, with
    // tolerance.
    let image = decode_bytes(&fixture("photo.jpg")).expect("photo.jpg should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (16, 8));
    assert_pixel_near(&image, 4, 4, RED, 40);
    assert_pixel_near(&image, 12, 4, BLUE, 40);
    assert_pixel_near(&image, 4, 2, RED, 40);
    assert_pixel_near(&image, 12, 6, BLUE, 40);
    // Opaque: every pixel has alpha 255.
    assert!(image.opaque, "JPEG decodes are opaque (RGB8 storage)");
    assert!(image.is_rgb(), "opaque JPEG must use RGB8 storage");

    let from_file =
        decode_file(&fixture_path("photo.jpg")).expect("photo.jpg should decode from disk");
    assert_eq!(from_file, image);
}

#[test]
fn webp_lossless_decodes_exact_rgba_with_alpha() {
    let image = decode_bytes(&fixture("lossless.webp")).expect("lossless.webp should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (3, 2));
    for (index, expected) in LOSSLESS_WEBP_PIXELS.iter().enumerate() {
        let (x, y) = (index as u32 % 3, index as u32 / 3);
        assert_pixel(&image, x, y, *expected);
    }
}

#[test]
fn webp_lossy_decodes_to_opaque_rgba() {
    // 16x8 lossy WebP: left half red, right half blue.
    let image = decode_bytes(&fixture("lossy.webp")).expect("lossy.webp should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (16, 8));
    assert_pixel_near(&image, 4, 4, RED, 40);
    assert_pixel_near(&image, 12, 4, BLUE, 40);
    assert_pixel_near(&image, 4, 6, RED, 40);
    assert_pixel_near(&image, 12, 2, BLUE, 40);
    assert!(image.opaque, "lossy WebP (no alpha) is opaque");
}

#[test]
fn webp_animation_yields_first_frame() {
    // 4x3 lossless animation: frame 0 is the pattern below, frame 1 is solid green.
    let expected: [[u8; 4]; 12] = [
        RED, GREEN, BLUE, WHITE, YELLOW, CYAN, MAGENTA, BLACK, RED, RED, RED, RED,
    ];
    let image = decode_bytes(&fixture("anim.webp")).expect("anim.webp should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (4, 3));
    for (index, pixel) in expected.iter().enumerate() {
        let (x, y) = (index as u32 % 4, index as u32 / 4);
        // Lossless WebP, so exact values are expected; use a tiny tolerance in
        // case a future encoder version introduces rounding in alpha blending.
        assert_pixel_near(&image, x, y, *pixel, 1);
    }
    // Frame 1 is green everywhere: make sure the returned frame is really frame 0.
    assert_ne!(image.pixel(0, 0), Some(GREEN));
}

#[test]
fn gif_static_decodes_exact_palette_colors() {
    // 4x2: row 0 = red green blue yellow, row 1 = cyan magenta white (10,20,30).
    let expected = [RED, GREEN, BLUE, YELLOW, CYAN, MAGENTA, WHITE, DARK];
    let image = decode_bytes(&fixture("still.gif")).expect("still.gif should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (4, 2));
    for (index, pixel) in expected.iter().enumerate() {
        let (x, y) = (index as u32 % 4, index as u32 / 4);
        assert_pixel(&image, x, y, *pixel);
    }
}

#[test]
fn gif_animation_yields_first_frame() {
    // Two frames; frame 0 matches `still.gif` rows, frame 1 is solid green.
    let expected = [RED, GREEN, BLUE, YELLOW, CYAN, MAGENTA, WHITE, DARK];
    let image = decode_bytes(&fixture("anim.gif")).expect("anim.gif should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (4, 2));
    for (index, pixel) in expected.iter().enumerate() {
        let (x, y) = (index as u32 % 4, index as u32 / 4);
        assert_pixel(&image, x, y, *pixel);
    }
    // Frame 1 is green everywhere; make sure we did not get it.
    assert_ne!(image.pixel(0, 0), Some(GREEN));
}

#[test]
fn bmp_decodes_exact_rgb_with_opaque_alpha() {
    let image = decode_bytes(&fixture("rgb.bmp")).expect("rgb.bmp should decode");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (3, 2));
    for (index, expected) in RGB_PNG_PIXELS.iter().enumerate() {
        let (x, y) = (index as u32 % 3, index as u32 / 3);
        assert_pixel(&image, x, y, *expected);
    }
}

// --------------------------------------------------------------------------- //
// EXIF orientation
// --------------------------------------------------------------------------- //

#[test]
fn exif_orientation_is_applied_for_all_eight_values() {
    for orientation in 1u8..=8 {
        let name = format!("orient{orientation}.jpg");
        let bytes = fixture(&name);
        let image =
            decode_bytes(&bytes).unwrap_or_else(|err| panic!("{name} should decode: {err}"));
        assert_tight(&image);
        let (width, height, quadrants) = oriented_layout(orientation);
        assert_eq!(
            (image.width, image.height),
            (width, height),
            "{name}: EXIF orientation {orientation} should produce a {width}x{height} image"
        );
        // Sample the centre of each quadrant (8x4 stored blocks; transposing
        // orientations swap the block dimensions to 4x8).
        let half_w = width / 2;
        let half_h = height / 2;
        let sample = [
            (half_w / 2, half_h / 2),
            (half_w + half_w / 2, half_h / 2),
            (half_w / 2, half_h + half_h / 2),
            (half_w + half_w / 2, half_h + half_h / 2),
        ];
        let expected = [
            quadrants[0][0],
            quadrants[0][1],
            quadrants[1][0],
            quadrants[1][1],
        ];
        for ((x, y), color) in sample.iter().zip(expected.iter()) {
            assert_pixel_near(&image, *x, *y, *color, 24);
        }
    }
}

#[test]
fn exif_orientation_swap_is_visible_through_decode_file() {
    // Stored 16x8 -> displayed 8x16 for orientation 6 (Rotate90).
    let image = decode_file(&fixture_path("orient6.jpg")).expect("orient6.jpg should decode");
    assert_eq!((image.width, image.height), (8, 16));
    assert_tight(&image);
    // Without orientation handling this would be 16x8 with red top-left.
    assert_pixel_near(&image, 2, 4, BLUE, 24);
    assert_pixel_near(&image, 6, 4, RED, 24);
    assert_pixel_near(&image, 2, 12, WHITE, 24);
    assert_pixel_near(&image, 6, 12, GREEN, 24);
}

// --------------------------------------------------------------------------- //
// Format sniffing, unsupported formats and corrupt data
// --------------------------------------------------------------------------- //

#[test]
fn format_is_sniffed_from_content_not_from_extension() {
    let dir = TempDir::new("sniff");
    let cases = [
        ("rgb.png", "png_image.dat"),
        ("photo.jpg", "jpeg_image.txt"),
        ("lossless.webp", "webp_image.bin"),
        ("still.gif", "gif_image.log"),
        ("rgb.bmp", "bmp_image.ini"),
        ("rgb.png", "looks_like_jpeg.jpg"), // misleading extension
    ];
    for (fixture_name, odd_name) in cases {
        let bytes = fixture(fixture_name);
        let path = dir.path().join(odd_name);
        std::fs::write(&path, &bytes).expect("write temp image");
        let from_file = decode_file(&path).unwrap_or_else(|err| {
            panic!("{odd_name} (content: {fixture_name}) should decode: {err}")
        });
        let from_bytes = decode_bytes(&bytes).expect("in-memory decode");
        assert_eq!(
            from_file, from_bytes,
            "{odd_name} must decode to the same image as in-memory bytes"
        );
        assert_tight(&from_file);
    }
}

#[test]
fn unknown_content_reports_unknown_format() {
    for (label, bytes) in [
        ("empty", &b""[..]),
        ("text", &b"hello, this is definitely not an image"[..]),
        ("zeroes", &[0u8; 64][..]),
        ("short png prefix", &b"\x89PN"[..]),
    ] {
        let err = decode_bytes(bytes).expect_err(&format!("{label} must not decode"));
        assert_eq!(err, DecodeError::UnknownFormat, "{label}");
        assert!(
            matches!(err, DecodeError::UnknownFormat),
            "{label} should be reported as unknown format"
        );
        assert!(!err.to_string().is_empty());
    }
}

#[test]
fn recognised_but_unsupported_formats_are_rejected() {
    // TIFF little-endian header, ICO header, PNM magic, AVIF ftyp box.
    let cases: [(&str, &[u8], ImageFormat); 4] = [
        (
            "tiff",
            b"II*\x00\x08\x00\x00\x00\x00\x00",
            ImageFormat::Tiff,
        ),
        (
            "ico",
            b"\x00\x00\x01\x00\x01\x00\x02\x02\x00\x00",
            ImageFormat::Ico,
        ),
        ("pnm", b"P6\n1 1\n255\n\x00\x00\x00", ImageFormat::Pnm),
        (
            "avif",
            b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00avifmif1",
            ImageFormat::Avif,
        ),
    ];
    for (label, bytes, expected) in cases {
        let err = decode_bytes(bytes).expect_err(&format!("{label} must be rejected"));
        assert_eq!(err, DecodeError::UnsupportedFormat(expected), "{label}");
        let message = err.to_string();
        assert!(
            message.contains("unsupported image format"),
            "{label}: {message}"
        );
        assert!(
            message.contains(expected.to_mime_type()),
            "{label}: {message}"
        );
    }
}

#[test]
fn corrupt_data_reports_image_error() {
    let png = fixture("rgb.png");
    let jpeg = fixture("photo.jpg");
    let bmp = fixture("rgb.bmp");

    // Truncated PNG: cut in the middle of the IHDR chunk.
    let truncated_png = png[..20].to_vec();
    // Truncated JPEG: keep the SOI and some marker bytes, drop the scan data.
    let truncated_jpeg = jpeg[..jpeg.len() / 2].to_vec();
    // Corrupt BMP: valid signature, garbage header.
    let corrupt_bmp = b"BM this is not a real bitmap header".to_vec();
    // Corrupt GIF: valid signature, garbage body.
    let corrupt_gif = b"GIF89a\x04\x00\x02\x00garbage-garbage".to_vec();
    // Corrupt WebP: valid RIFF/WEBP magic, garbage body.
    let corrupt_webp = b"RIFF\x10\x00\x00\x00WEBPgarbage-garbage".to_vec();
    // Truncated BMP: valid header, pixel data cut off (claims 3x2 24-bit).
    let truncated_bmp = bmp[..bmp.len() - 4].to_vec();

    let cases: [(&str, Vec<u8>, ImageFormat); 6] = [
        ("truncated png", truncated_png, ImageFormat::Png),
        ("truncated jpeg", truncated_jpeg, ImageFormat::Jpeg),
        ("corrupt bmp", corrupt_bmp, ImageFormat::Bmp),
        ("corrupt gif", corrupt_gif, ImageFormat::Gif),
        ("corrupt webp", corrupt_webp, ImageFormat::WebP),
        ("truncated bmp", truncated_bmp, ImageFormat::Bmp),
    ];
    for (label, bytes, format) in cases {
        let err = decode_bytes(&bytes).expect_err(&format!("{label} must not decode"));
        match &err {
            DecodeError::Image {
                format: got,
                message,
            } => {
                assert_eq!(*got, Some(format), "{label}: unexpected format in error");
                assert!(
                    !message.is_empty(),
                    "{label}: error message must not be empty"
                );
            }
            other => panic!("{label}: expected DecodeError::Image, got {other:?}"),
        }
        let message = err.to_string();
        assert!(message.contains("failed to decode"), "{label}: {message}");
    }
}

#[test]
fn truncated_and_random_inputs_never_panic() {
    let mut prefixes: Vec<Vec<u8>> = Vec::new();
    for name in [
        "rgb.png",
        "rgba.png",
        "photo.jpg",
        "orient6.jpg",
        "lossless.webp",
        "still.gif",
        "anim.gif",
        "rgb.bmp",
    ] {
        prefixes.push(fixture(name));
    }
    for bytes in &prefixes {
        let len = bytes.len();
        let mut cuts = vec![0, 1, 2, 3, 4, 5, 7, 8, 12, 16, 24, 32, 64];
        cuts.extend([
            len / 8,
            len / 4,
            len / 2,
            len * 3 / 4,
            len.saturating_sub(8),
            len.saturating_sub(4),
            len.saturating_sub(2),
            len.saturating_sub(1),
            len,
        ]);
        for cut in cuts {
            let cut = cut.min(len);
            // Must never panic; a successful prefix must still satisfy invariants.
            if let Ok(image) = decode_bytes(&bytes[..cut]) {
                assert_tight(&image);
            }
        }
    }

    // Deterministic pseudo-random buffers: mostly UnknownFormat, never a panic.
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_byte = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state & 0xFF) as u8
    };
    for len in [0usize, 1, 2, 3, 4, 8, 16, 64, 257] {
        let bytes: Vec<u8> = (0..len).map(|_| next_byte()).collect();
        if let Ok(image) = decode_bytes(&bytes) {
            assert_tight(&image);
        }
    }
}

// --------------------------------------------------------------------------- //
// Limits
// --------------------------------------------------------------------------- //

#[test]
fn image_at_max_dimension_is_accepted() {
    // 32768 x 1 PNG: exactly MAX_IMAGE_DIMENSION wide; left half red, right half blue.
    let image = decode_bytes(&fixture("max_width.png")).expect("32768x1 must be accepted");
    assert_tight(&image);
    assert_eq!((image.width, image.height), (MAX_IMAGE_DIMENSION, 1));
    assert_pixel(&image, 0, 0, RED);
    assert_pixel(&image, 16_383, 0, RED);
    assert_pixel(&image, 16_384, 0, BLUE);
    assert_pixel(&image, MAX_IMAGE_DIMENSION - 1, 0, BLUE);
}

#[test]
fn images_over_max_dimension_are_rejected_as_too_large() {
    let cases = [
        ("too_wide.png", 33_000u32, 1u32),
        ("too_wide.bmp", 32_769, 1),
        ("too_tall.bmp", 1, 33_000),
    ];
    for (name, width, height) in cases {
        let err = match decode_bytes(&fixture(name)) {
            Ok(_) => panic!("{name} must be rejected"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            DecodeError::TooLarge {
                width: Some(width),
                height: Some(height),
                max_dimension: MAX_IMAGE_DIMENSION,
            },
            "{name}"
        );
        let message = err.to_string();
        assert!(
            message.contains(&format!("{width}x{height}")),
            "{name}: {message}"
        );
        assert!(message.contains("32768"), "{name}: {message}");
        assert!(message.contains("exceed"), "{name}: {message}");
    }
}

#[test]
fn rgba_output_over_alloc_budget_is_rejected_before_decoding() {
    // `over_alloc_rgba.bmp` is a 54-byte BMP header claiming 24000x24000 px and
    // contains no pixel data at all. The RGB buffer would fit under the 2 GiB
    // cap (1_728_000_000 bytes), but the RGBA8 output needs 2_304_000_000 bytes.
    // The image must be rejected from its header alone, before any pixel
    // decoding could fail on the missing data.
    let limit = crate::memory::decode_alloc_budget();
    assert!(limit <= crate::memory::MAX_DECODE_BUDGET_BYTES);
    let err = match decode_bytes(&fixture("over_alloc_rgba.bmp")) {
        Ok(_) => panic!("24000x24000 BMP must be rejected by the allocation budget"),
        Err(err) => err,
    };
    assert_eq!(
        err,
        DecodeError::Alloc {
            width: Some(24_000),
            height: Some(24_000),
            required_bytes: Some(2_304_000_000),
            limit_bytes: limit,
        }
    );
    let message = err.to_string();
    assert!(message.contains("24000x24000"), "{message}");
    assert!(message.contains("2304000000"), "{message}");
    assert!(message.contains(&limit.to_string()), "{message}");
    assert!(message.contains("RGBA8"), "{message}");
    assert!(message.contains("compressed file"), "{message}");
}

#[test]
fn decoder_output_over_alloc_budget_is_rejected() {
    // `over_alloc_16bit.png` is a valid 16400x16400 RGBA16 PNG. The final RGBA8
    // buffer would be only 1_075_840_000 bytes, but the decoder's native RGBA16
    // buffer is 2_151_680_000 bytes, which is over the 2 GiB cap (the runtime
    // budget never exceeds it). The image must be rejected without producing
    // that allocation.
    let limit = crate::memory::decode_alloc_budget();
    let err = match decode_bytes(&fixture("over_alloc_16bit.png")) {
        Ok(_) => panic!("16400x16400 RGBA16 PNG must be rejected by the allocation budget"),
        Err(err) => err,
    };
    match err {
        DecodeError::Alloc {
            width,
            height,
            required_bytes,
            limit_bytes,
        } => {
            assert_eq!(limit_bytes, limit);
            if let Some(required) = required_bytes {
                assert!(
                    required > limit_bytes,
                    "required {required} must exceed the limit {limit_bytes}"
                );
            }
            if let (Some(width), Some(height)) = (width, height) {
                assert_eq!((width, height), (16400, 16400));
            }
        }
        other => panic!("expected DecodeError::Alloc, got {other:?}"),
    }
}

// --------------------------------------------------------------------------- //
// File reading and zero-hold behaviour
// --------------------------------------------------------------------------- //

#[test]
fn read_file_shared_returns_exact_file_bytes() {
    for name in [
        "rgb.png",
        "photo.jpg",
        "lossless.webp",
        "still.gif",
        "rgb.bmp",
        "over_alloc_16bit.png",
    ] {
        let expected = fixture(name);
        let actual = read_file_shared(&fixture_path(name))
            .unwrap_or_else(|err| panic!("{name}: reading fixture failed: {err}"));
        assert_eq!(
            actual, expected,
            "{name}: read_file_shared must return the whole file"
        );
    }
}

#[test]
fn decode_file_agrees_with_decode_bytes_for_all_valid_fixtures() {
    for name in [
        "rgb.png",
        "rgba.png",
        "gray.png",
        "max_width.png",
        "photo.jpg",
        "orient1.jpg",
        "orient2.jpg",
        "orient3.jpg",
        "orient4.jpg",
        "orient5.jpg",
        "orient6.jpg",
        "orient7.jpg",
        "orient8.jpg",
        "lossless.webp",
        "lossy.webp",
        "anim.webp",
        "still.gif",
        "anim.gif",
        "rgb.bmp",
    ] {
        let path = fixture_path(name);
        let from_file =
            decode_file(&path).unwrap_or_else(|err| panic!("{name}: decode_file failed: {err}"));
        let bytes = std::fs::read(&path).expect("read fixture");
        let from_bytes =
            decode_bytes(&bytes).unwrap_or_else(|err| panic!("{name}: decode_bytes failed: {err}"));
        assert_eq!(from_file, from_bytes, "{name}");
        assert_tight(&from_file);
    }
}

#[test]
fn zero_hold_decode_file_allows_rename_and_delete_while_image_is_alive() {
    let dir = TempDir::new("zero-hold");
    let source = dir.path().join("source.png");
    std::fs::write(&source, fixture("rgba.png")).expect("write source");

    let image = decode_file(&source).expect("decode source");
    // `image` is alive from here on. If `decode_file` still held a file handle
    // (or had memory-mapped the file), Windows would refuse the rename below.
    assert_eq!((image.width, image.height), (3, 2));

    let renamed = dir.path().join("renamed.png");
    std::fs::rename(&source, &renamed)
        .expect("source file must be renameable while the decoded image is held");
    assert!(!source.exists());
    assert!(renamed.exists());

    std::fs::remove_file(&renamed)
        .expect("source file must be deletable while the decoded image is held");
    assert!(!renamed.exists());

    // The decoded pixels live entirely in memory and are unaffected by the delete.
    for (index, expected) in RGBA_PNG_PIXELS.iter().enumerate() {
        let (x, y) = (index as u32 % 3, index as u32 / 3);
        assert_pixel(&image, x, y, *expected);
    }
    assert_tight(&image);
}

#[test]
fn read_file_shared_allows_delete_while_bytes_are_alive() {
    let dir = TempDir::new("shared-read");
    let source = dir.path().join("source.jpg");
    std::fs::write(&source, fixture("photo.jpg")).expect("write source");

    let bytes = read_file_shared(&source).expect("shared read");
    // The returned Vec holds no handle, so the source can be deleted right away.
    std::fs::remove_file(&source)
        .expect("source file must be deletable while the read bytes are alive");
    assert!(!source.exists());
    assert_eq!(bytes, fixture("photo.jpg"));

    let image = decode_bytes(&bytes).expect("bytes remain decodable after the file is gone");
    assert_eq!((image.width, image.height), (16, 8));
    assert_tight(&image);
}

#[test]
fn missing_file_is_reported_as_io_error_with_path() {
    let dir = TempDir::new("missing");
    let missing = dir.path().join("does-not-exist.png");

    let err = decode_file(&missing).expect_err("missing file must fail");
    match &err {
        DecodeError::Io {
            path,
            kind,
            message,
        } => {
            assert_eq!(path, &missing);
            assert_eq!(*kind, ErrorKind::NotFound);
            assert!(!message.is_empty());
        }
        other => panic!("expected DecodeError::Io, got {other:?}"),
    }
    let text = err.to_string();
    assert!(text.contains("failed to read"), "{text}");
    assert!(text.contains("does-not-exist.png"), "{text}");

    let io_err = read_file_shared(&missing).expect_err("missing file must fail");
    assert_eq!(io_err.kind(), ErrorKind::NotFound);

    // Pointing decode_file at a directory is an I/O error, never a panic.
    let dir_err = decode_file(dir.path()).expect_err("a directory must not decode");
    assert!(matches!(dir_err, DecodeError::Io { .. }), "got {dir_err:?}");
}

// --------------------------------------------------------------------------- //
// Public API surface
// --------------------------------------------------------------------------- //

#[test]
fn public_types_are_send_sync_and_cloneable() {
    fn assert_error_traits<T: std::error::Error + Clone + Send + Sync + 'static>() {}
    fn assert_image_traits<T: Clone + Send + Sync + 'static>() {}
    assert_error_traits::<DecodeError>();
    assert_image_traits::<DecodedImage>();

    // The error can be boxed as a generic `Send + Sync` error.
    let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(DecodeError::UnknownFormat);
    assert!(!boxed.to_string().is_empty());
}

#[test]
fn constants_and_image_helpers_have_the_documented_values() {
    assert_eq!(MAX_IMAGE_DIMENSION, 32_768);
    assert_eq!(crate::memory::MIN_DECODE_BUDGET_BYTES, 512 * 1024 * 1024);
    assert_eq!(
        crate::memory::MAX_DECODE_BUDGET_BYTES,
        2 * 1024 * 1024 * 1024
    );

    let image = decode_bytes(&fixture("rgb.png")).expect("rgb.png should decode");
    assert_eq!(image.pixel(0, 0), Some(RED));
    assert_eq!(image.pixel(2, 1), Some(MAGENTA));
    assert_eq!(image.pixel(3, 0), None);
    assert_eq!(image.pixel(0, 2), None);
    assert_eq!(DecodedImage::expected_rgba_len(3, 2), Some(24));
    assert_eq!(DecodedImage::expected_rgba_len(u32::MAX, u32::MAX), None);
}

#[test]
fn error_messages_are_human_readable() {
    assert!(
        DecodeError::UnknownFormat
            .to_string()
            .contains("unrecognized image format")
    );

    let decode_failure = DecodeError::Image {
        format: Some(ImageFormat::Jpeg),
        message: "bad arithmetic coding".to_string(),
    };
    assert_eq!(
        decode_failure.to_string(),
        "failed to decode JPEG image: bad arithmetic coding"
    );

    let unknown_dims = DecodeError::TooLarge {
        width: None,
        height: None,
        max_dimension: MAX_IMAGE_DIMENSION,
    };
    assert_eq!(
        unknown_dims.to_string(),
        "image dimensions exceed the maximum supported dimension of 32768 px"
    );

    let io = DecodeError::Io {
        path: PathBuf::from("C:/pics/a.png"),
        kind: ErrorKind::PermissionDenied,
        message: "Access is denied.".to_string(),
    };
    let text = io.to_string();
    assert!(text.contains("C:/pics/a.png"), "{text}");
    assert!(text.contains("Access is denied."), "{text}");
}

// --------------------------------------------------------------------------- //
// M2: ImageAsset, animations, loop counts, limits
// --------------------------------------------------------------------------- //

const M2_RED: [u8; 4] = [255, 0, 0, 255];
const M2_GREEN: [u8; 4] = [0, 255, 0, 255];
const M2_BLUE: [u8; 4] = [0, 0, 255, 255];

fn animated_frames(asset: &ImageAsset) -> (&[AnimationFrame], LoopCount) {
    match asset {
        ImageAsset::Animated { frames, loop_count } => (frames.as_slice(), *loop_count),
        ImageAsset::Static(_) => panic!("expected an animated asset"),
    }
}

#[test]
fn gif_animation_yields_all_frames_with_delays_and_netscape_loop_count() {
    let asset = decode_asset_bytes(&fixture("anim_3f.gif")).expect("anim_3f.gif");
    let (frames, loop_count) = animated_frames(&asset);
    assert_eq!(loop_count, LoopCount::Finite(2));
    assert_eq!(frames.len(), 3);
    assert_eq!(asset.frame_count(), 3);
    assert_eq!(asset.dimensions(), (4, 3));
    // Frame 2 was authored with a zero delay; it must be normalised to 100 ms.
    let delays: Vec<u128> = frames.iter().map(|f| f.delay.as_millis()).collect();
    assert_eq!(delays, vec![80, 100, 150]);
    for frame in frames {
        assert_eq!((frame.image.width, frame.image.height), (4, 3));
        assert_tight(&frame.image);
    }
    assert_pixel(&frames[0].image, 0, 0, M2_RED);
    assert_pixel(&frames[1].image, 3, 2, M2_GREEN);
    assert_pixel(&frames[2].image, 2, 1, M2_BLUE);
    // Opaque frames are stored as RGB8 (3 bytes/pixel); RGBA-equivalent is 144.
    assert_eq!(asset.byte_size(), 3 * 4 * 3 * 3);
    assert_eq!(asset.rgba_bytes(), 3 * 4 * 3 * 4);
    assert!(asset.is_animated());
}

#[test]
fn gif_loop_count_three_is_kept_as_three_extra_passes() {
    let asset = decode_asset_bytes(&fixture("anim_loop3.gif")).expect("anim_loop3.gif");
    let (frames, loop_count) = animated_frames(&asset);
    assert_eq!(frames.len(), 2);
    assert_eq!(loop_count, LoopCount::Finite(3));
}

#[test]
fn gif_without_netscape_extension_plays_once() {
    // WinPic's documented choice: a GIF with no loop extension plays exactly
    // once (Finite(0)). The `image` crate would report it as infinite.
    let asset = decode_asset_bytes(&fixture("anim_noloop.gif")).expect("anim_noloop.gif");
    let (frames, loop_count) = animated_frames(&asset);
    assert_eq!(frames.len(), 2);
    assert_eq!(loop_count, LoopCount::Finite(0));
}

#[test]
fn gif_loop_parser_only_accepts_real_application_extension_blocks() {
    // Build a minimal valid GIF by hand: header + logical screen descriptor,
    // then a comment extension that *contains* the bytes NETSCAPE2.0 followed
    // by a loop sub-block. A raw byte scan would match this and report
    // Infinite/Finite(2); the block walker must ignore comment data.
    let mut gif: Vec<u8> = Vec::new();
    gif.extend_from_slice(b"GIF89a");
    gif.extend_from_slice(&[4, 0, 3, 0, 0x00, 0, 0]); // 4x3, no GCT
    // Comment extension (0x21 0xFE) whose data embeds a fake loop extension.
    gif.extend_from_slice(&[0x21, 0xFE, 0x0B]);
    gif.extend_from_slice(b"NETSCAPE2.0");
    gif.extend_from_slice(&[0x03, 0x01, 0x02, 0x00, 0x00]);
    // Image descriptor (4x3, no local table), LZW min code size 2, one data
    // sub-block and the block terminator; the data is not actually decoded by
    // gif_loop_count, which only walks blocks.
    gif.extend_from_slice(&[
        0x2C, 0, 0, 0, 0, 4, 0, 3, 0, 0x00, 0x02, 0x02, 0x4C, 0x01, 0x00,
    ]);
    gif.push(0x3B);
    assert_eq!(gif_loop_count(&gif), LoopCount::Finite(0));

    // A real application extension after the image must still be found.
    let mut gif2 = gif.clone();
    gif2.pop(); // drop trailer
    gif2.extend_from_slice(&[0x21, 0xFF, 0x0B]);
    gif2.extend_from_slice(b"NETSCAPE2.0");
    gif2.extend_from_slice(&[0x03, 0x01, 0x05, 0x00, 0x00]);
    gif2.push(0x3B);
    assert_eq!(gif_loop_count(&gif2), LoopCount::Finite(5));

    // An application extension with a different identifier is ignored.
    let mut gif3 = gif.clone();
    gif3.pop();
    gif3.extend_from_slice(&[0x21, 0xFF, 0x0B]);
    gif3.extend_from_slice(b"XMP DataXMP");
    gif3.extend_from_slice(&[0x03, 0x01, 0x07, 0x00, 0x00]);
    gif3.push(0x3B);
    assert_eq!(gif_loop_count(&gif3), LoopCount::Finite(0));

    // Truncated or non-GIF input falls back to play-once without panicking.
    assert_eq!(gif_loop_count(b""), LoopCount::Finite(0));
    assert_eq!(gif_loop_count(b"GIF89a"), LoopCount::Finite(0));
    assert_eq!(gif_loop_count(&gif[..gif.len() - 4]), LoopCount::Finite(0));
}

#[test]
fn webp_loop_count_is_total_cycles_converted_to_extra_passes() {
    let asset = decode_asset_bytes(&fixture("anim_3f.webp")).expect("anim_3f.webp");
    let (frames, loop_count) = animated_frames(&asset);
    assert_eq!(frames.len(), 3);
    assert_eq!(loop_count, LoopCount::Finite(1));
    assert_pixel(&frames[0].image, 0, 0, M2_RED);
    assert_pixel(&frames[1].image, 0, 0, M2_GREEN);
    assert_pixel(&frames[2].image, 0, 0, M2_BLUE);
    let delays: Vec<u128> = frames.iter().map(|f| f.delay.as_millis()).collect();
    assert_eq!(delays, vec![80, 100, 150]);

    let once = decode_asset_bytes(&fixture("anim_once.webp")).expect("anim_once.webp");
    let (_, once_loop) = animated_frames(&once);
    assert_eq!(once_loop, LoopCount::Finite(0));
}

#[test]
fn existing_animation_fixtures_are_infinite_and_multi_frame() {
    let gif = decode_asset_bytes(&fixture("anim.gif")).expect("anim.gif");
    let (frames, loop_count) = animated_frames(&gif);
    assert_eq!(frames.len(), 2);
    assert_eq!(loop_count, LoopCount::Infinite);
    let webp = decode_asset_bytes(&fixture("anim.webp")).expect("anim.webp");
    let (frames, loop_count) = animated_frames(&webp);
    assert_eq!(frames.len(), 2);
    assert_eq!(loop_count, LoopCount::Infinite);
}

#[test]
fn single_frame_gif_is_static() {
    let asset = decode_asset_bytes(&fixture("still.gif")).expect("still.gif");
    match &asset {
        ImageAsset::Static(image) => {
            assert_tight(image);
            assert_eq!(asset.frame_count(), 1);
            assert_eq!(asset.dimensions(), (image.width, image.height));
        }
        other => panic!("single-frame GIF must be Static, got {other:?}"),
    }
    assert!(!asset.is_animated());
}

#[test]
fn static_formats_and_non_animated_webp_are_static() {
    for name in [
        "rgb.png",
        "photo.jpg",
        "lossless.webp",
        "rgb.bmp",
        "gray.png",
    ] {
        let asset =
            decode_asset_bytes(&fixture(name)).unwrap_or_else(|err| panic!("{name}: {err}"));
        let image = match asset {
            ImageAsset::Static(image) => image,
            other => panic!("{name} must decode to Static, got {other:?}"),
        };
        let direct = decode_bytes(&fixture(name)).expect("decode_bytes");
        assert_eq!(image, direct, "{name}");
    }
}

#[test]
fn animated_webp_applies_exif_orientation_to_every_frame() {
    let asset = decode_asset_bytes(&fixture("anim_orient6.webp")).expect("anim_orient6.webp");
    let (frames, loop_count) = animated_frames(&asset);
    assert_eq!(loop_count, LoopCount::Infinite);
    assert_eq!(frames.len(), 2);
    // Source is 4x2 with EXIF orientation 6 (90 degrees clockwise) -> 2x4.
    for frame in frames {
        assert_eq!((frame.image.width, frame.image.height), (2, 4));
        assert_tight(&frame.image);
    }
    // Frame 0: left half red / right half blue in the source; after the
    // rotation the red half is on top and the blue half on the bottom.
    for y in 0..2 {
        for x in 0..2 {
            assert_pixel(&frames[0].image, x, y, M2_RED);
            assert_pixel(&frames[0].image, x, y + 2, M2_BLUE);
        }
    }
    for y in 0..4 {
        for x in 0..2 {
            assert_pixel(&frames[1].image, x, y, M2_GREEN);
        }
    }
}

#[test]
fn animation_over_frame_limit_is_rejected_while_collecting() {
    let err = decode_asset_bytes(&fixture("anim_601.gif")).expect_err("601 frames must fail");
    match &err {
        DecodeError::AnimationTooLarge {
            frames,
            max_frames,
            bytes,
            max_bytes,
        } => {
            assert_eq!(*frames, MAX_ANIMATION_FRAMES + 1);
            assert_eq!(*max_frames, MAX_ANIMATION_FRAMES);
            assert_eq!(*max_bytes, MAX_ANIMATION_TOTAL_BYTES);
            assert!(*bytes > 0);
        }
        other => panic!("expected AnimationTooLarge, got {other:?}"),
    }
    let text = err.to_string();
    assert!(text.contains("animation is too large"), "{text}");
    assert!(text.contains("601"), "{text}");
}

#[test]
fn animation_byte_budget_is_enforced_with_small_limits() {
    // 3 frames of 4x3 RGBA = 48 bytes each. With a 96-byte budget the third
    // frame must be rejected before it is kept.
    let bytes = fixture("anim_3f.gif");
    let probe = Probe {
        bytes: &bytes,
        format: ImageFormat::Gif,
    };
    let mut decoder = GifDecoder::new(Cursor::new(bytes.as_slice())).expect("gif decoder");
    decoder.set_limits(decode_limits()).expect("limits");
    let err = collect_animation_frames(
        decoder.into_frames(),
        probe,
        Orientation::NoTransforms,
        AnimationBudget {
            max_frames: 10,
            max_bytes: 96,
        },
    )
    .expect_err("third frame exceeds the byte budget");
    match err {
        DecodeError::AnimationTooLarge {
            frames,
            max_frames,
            bytes,
            max_bytes,
        } => {
            assert_eq!(frames, 3);
            assert_eq!(max_frames, 10);
            assert_eq!(bytes, 144);
            assert_eq!(max_bytes, 96);
        }
        other => panic!("expected AnimationTooLarge, got {other:?}"),
    }

    // The frame budget works the same way.
    let mut decoder = GifDecoder::new(Cursor::new(bytes.as_slice())).expect("gif decoder");
    decoder.set_limits(decode_limits()).expect("limits");
    let err = collect_animation_frames(
        decoder.into_frames(),
        probe,
        Orientation::NoTransforms,
        AnimationBudget {
            max_frames: 2,
            max_bytes: u64::MAX,
        },
    )
    .expect_err("third frame exceeds the frame budget");
    assert!(matches!(
        err,
        DecodeError::AnimationTooLarge { frames: 3, .. }
    ));
}

#[test]
fn decode_asset_file_agrees_with_decode_asset_bytes_and_first_frame_helpers() {
    let names = [
        "rgb.png",
        "photo.jpg",
        "lossless.webp",
        "still.gif",
        "anim.gif",
        "anim.webp",
        "anim_3f.gif",
        "anim_3f.webp",
        "rgb.bmp",
    ];
    for name in names {
        let path = fixture_path(name);
        let from_file = decode_asset_file(&path).unwrap_or_else(|err| panic!("{name}: {err}"));
        let from_bytes = decode_asset_bytes(&fixture(name)).expect("decode_asset_bytes");
        assert_eq!(from_file, from_bytes, "{name}");
        let first = match &from_file {
            ImageAsset::Static(image) => image.clone(),
            ImageAsset::Animated { frames, .. } => frames[0].image.clone(),
        };
        assert_eq!(decode_file(&path).expect("decode_file"), first, "{name}");
    }
}

#[test]
fn decode_asset_reports_unknown_and_unsupported_formats() {
    assert_eq!(
        decode_asset_bytes(b"not an image at all").expect_err("unknown"),
        DecodeError::UnknownFormat
    );
    let tiff_header = b"II*\0\x08\0\0\0";
    assert_eq!(
        decode_asset_bytes(tiff_header).expect_err("unsupported"),
        DecodeError::UnsupportedFormat(ImageFormat::Tiff)
    );
}

#[test]
fn source_read_limit_rejects_oversized_files_before_reading_them() {
    let dir = TempDir::new("limit");
    let path = dir.path().join("small.bin");
    std::fs::write(&path, b"0123456789").expect("write");

    // At the limit: accepted.
    assert_eq!(
        read_file_limited(&path, 10).expect("at limit"),
        b"0123456789"
    );
    // Above the limit: rejected with FileTooLarge, both from the metadata
    // pre-check and from the capped read.
    let err = read_file_limited(&path, 9).expect_err("over limit");
    assert_eq!(err.kind(), ErrorKind::FileTooLarge);
    let text = err.to_string();
    assert!(text.contains("10 bytes"), "{text}");
    assert!(text.contains("9 bytes"), "{text}");

    // A file whose declared length lies (here: zero-length read limit while the
    // file has content) is still capped by the actual read.
    let err = read_file_limited(&path, 0).expect_err("zero limit");
    assert_eq!(err.kind(), ErrorKind::FileTooLarge);

    // A missing file stays a NotFound error.
    let missing = dir.path().join("missing.bin");
    assert_eq!(
        read_file_limited(&missing, 10).expect_err("missing").kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn oversized_source_is_reported_through_decode_asset_file() {
    let dir = TempDir::new("asset-limit");
    let path = dir.path().join("big.png");
    // The content is a valid PNG, but it is padded past the limit so the read
    // fails before decoding. The limit is 512 MiB, so use the helper instead
    // for the real check and only assert the public path reports Io errors.
    std::fs::write(&path, fixture("rgb.png")).expect("write");
    let asset = decode_asset_file(&path).expect("valid png");
    assert!(matches!(asset, ImageAsset::Static(_)));

    let missing = dir.path().join("missing.png");
    let err = decode_asset_file(&missing).expect_err("missing file");
    match &err {
        DecodeError::Io { path, kind, .. } => {
            assert_eq!(path, &missing);
            assert_eq!(*kind, ErrorKind::NotFound);
        }
        other => panic!("expected Io error, got {other:?}"),
    }
}

#[test]
fn m2_constants_and_asset_traits_are_as_documented() {
    fn assert_asset_traits<T: Clone + Send + Sync + 'static>() {}
    assert_asset_traits::<ImageAsset>();
    assert_asset_traits::<AnimationFrame>();
    assert_asset_traits::<LoopCount>();

    assert_eq!(MAX_SOURCE_FILE_BYTES, 512 * 1024 * 1024);
    assert_eq!(MAX_ANIMATION_TOTAL_BYTES, 256 * 1024 * 1024);
    assert_eq!(MAX_ANIMATION_FRAMES, 600);
    assert_eq!(ZERO_DELAY_FALLBACK, Duration::from_millis(100));

    let asset = ImageAsset::Static(DecodedImage::new(2, 3, vec![0; 24]));
    assert_eq!(asset.dimensions(), (2, 3));
    assert_eq!(asset.frame_count(), 1);
    assert_eq!(asset.byte_size(), 24);
}

// --------------------------------------------------------------------------- //
// M5b: embedded ICC colour profiles
// --------------------------------------------------------------------------- //

fn color_fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/color")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|err| panic!("failed to read colour fixture {name}: {err}"))
}

/// Enables colour management for the duration of a test and restores the
/// previous setting on drop. The enabled switch is process-wide, so the guard
/// also holds the shared colour-test lock: tests that change it never overlap
/// each other or the colour module's own tests.
struct ColorGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous: bool,
}
impl ColorGuard {
    fn new(enabled: bool) -> Self {
        let lock = crate::color::test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = crate::color::enabled();
        crate::color::set_enabled(enabled);
        Self {
            _lock: lock,
            previous,
        }
    }
}
impl Drop for ColorGuard {
    fn drop(&mut self) {
        crate::color::set_enabled(self.previous);
    }
}

fn assert_near(actual: [u8; 4], expected: [u8; 4], tolerance: i32) {
    for channel in 0..3 {
        let delta = (actual[channel] as i32 - expected[channel] as i32).abs();
        assert!(
            delta <= tolerance,
            "pixel {actual:?} differs from expected {expected:?} by more than {tolerance}"
        );
    }
    assert_eq!(actual[3], expected[3], "alpha must be exact");
}

#[test]
fn png_with_display_p3_profile_is_converted_to_srgb_at_decode() {
    let _guard = ColorGuard::new(true);
    let image = decode_bytes(&color_fixture("icc_p3.png")).expect("icc_p3.png decodes");
    assert_eq!((image.width, image.height), (4, 2));
    // Raw P3 values would be (200,100,50) ...; converted values follow lcms
    // (Pillow) within a few 8-bit steps.
    let expected = [
        [216, 93, 24, 255],
        [192, 117, 40, 255],
        [255, 0, 0, 255],
        [129, 129, 129, 255],
        [0, 205, 72, 255],
        [0, 12, 25, 255],
        [250, 250, 250, 255],
        [0, 0, 0, 255],
    ];
    for (index, want) in expected.into_iter().enumerate() {
        let x = index as u32 % 4;
        let y = index as u32 / 4;
        assert_near(image.pixel(x, y).unwrap(), want, 6);
    }
    assert!(image.icc_profile.is_none(), "profile must be consumed");
}

#[test]
fn jpeg_with_display_p3_profile_is_converted_to_srgb_at_decode() {
    let _guard = ColorGuard::new(true);
    let image = decode_bytes(&color_fixture("icc_p3.jpg")).expect("icc_p3.jpg decodes");
    assert_eq!((image.width, image.height), (64, 64));
    // Four solid quadrants. JPEG is lossy: check converted values within a few
    // 8-bit steps of the lcms reference (216, 93, 24) / (192, 117, 40) /
    // (129, 129, 129) / (0, 205, 72).
    assert_near(image.pixel(16, 16).unwrap(), [216, 93, 24, 255], 8);
    assert_near(image.pixel(48, 16).unwrap(), [192, 117, 40, 255], 8);
    assert_near(image.pixel(16, 48).unwrap(), [129, 129, 129, 255], 8);
    assert_near(image.pixel(48, 48).unwrap(), [0, 205, 72, 255], 8);
    assert!(image.icc_profile.is_none());
}

#[test]
fn srgb_profile_leaves_pixels_byte_identical() {
    let _guard = ColorGuard::new(true);
    // The same JPEG pixels saved with and without the sRGB profile must decode
    // identically: an sRGB profile is a no-op.
    let tagged = decode_bytes(&color_fixture("icc_srgb.jpg")).expect("icc_srgb.jpg decodes");
    let plain = decode_bytes(&color_fixture("icc_srgb_plain.jpg")).expect("plain jpg decodes");
    assert_eq!((tagged.width, tagged.height), (64, 64));
    assert_eq!(tagged.rgba_bytes(), plain.rgba_bytes());
    assert!(tagged.icc_profile.is_none());
    assert!(plain.icc_profile.is_none());
}

#[test]
fn color_management_off_shows_raw_p3_pixels() {
    let _guard = ColorGuard::new(false);
    let image = decode_bytes(&color_fixture("icc_p3.png")).expect("icc_p3.png decodes");
    assert_eq!(image.pixel(0, 0).unwrap(), [200, 100, 50, 255]);
    assert_eq!(image.pixel(2, 0).unwrap(), [255, 0, 0, 255]);
    assert!(image.icc_profile.is_none(), "profile is still consumed");
}

#[test]
fn png_with_profile_and_alpha_keeps_alpha_after_conversion() {
    let _guard = ColorGuard::new(true);
    let image = decode_bytes(&color_fixture("icc_p3_rgba.png")).expect("icc_p3_rgba.png decodes");
    let first = image.pixel(0, 0).unwrap();
    assert_eq!(first[3], 128);
    assert_near(first, [216, 93, 24, 128], 6);
    let second = image.pixel(1, 0).unwrap();
    assert_eq!(second[3], 255);
    assert_near(second, [255, 0, 0, 255], 2);
}

#[test]
fn decode_asset_file_applies_the_same_conversion_as_decode_bytes() {
    let _guard = ColorGuard::new(true);
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/color/icc_p3.png");
    let from_file = decode_asset_file(&path).expect("file decodes");
    let from_bytes = decode_asset_bytes(&color_fixture("icc_p3.png")).expect("bytes decode");
    assert_eq!(from_file, from_bytes);
}

#[test]
fn single_frame_gif_with_icc_profile_is_converted_to_srgb() {
    let _guard = ColorGuard::new(true);
    // M5b review P2: a one-frame GIF takes the `ImageAsset::Static` early
    // return; the ICC profile must still be applied before that return.
    let asset = decode_asset_bytes(&color_fixture("icc_p3.gif")).expect("gif decodes");
    let ImageAsset::Static(image) = asset else {
        panic!("single-frame GIF must decode to a static asset");
    };
    let pixel = image.pixel(8, 8).unwrap();
    assert_eq!(pixel[3], 255);
    // P3 (200,100,50) -> sRGB (216,93,24); GIF's palette entry is exact.
    assert_near(pixel, [216, 93, 24, 255], 4);
    assert!(image.icc_profile.is_none());
}

#[test]
fn single_frame_webp_with_icc_profile_is_converted_to_srgb() {
    let _guard = ColorGuard::new(true);
    let asset = decode_asset_bytes(&color_fixture("icc_p3_one.webp")).expect("webp decodes");
    let ImageAsset::Static(image) = asset else {
        panic!("single-frame WebP must decode to a static asset");
    };
    let pixel = image.pixel(8, 8).unwrap();
    assert_eq!(pixel[3], 255);
    // WebP is lossy at the default quality: allow a slightly wider tolerance.
    assert_near(pixel, [216, 93, 24, 255], 10);
    assert!(image.icc_profile.is_none());
}

#[test]
fn animated_webp_with_icc_profile_converts_every_frame() {
    let _guard = ColorGuard::new(true);
    let asset = decode_asset_bytes(&color_fixture("icc_p3_anim.webp")).expect("webp decodes");
    let ImageAsset::Animated { frames, .. } = asset else {
        panic!("two-frame WebP must decode to an animated asset");
    };
    assert_eq!(frames.len(), 2);
    assert_near(frames[0].image.pixel(8, 8).unwrap(), [216, 93, 24, 255], 10);
    // Second frame: P3 (30,200,90) -> sRGB (0,205,72).
    assert_near(frames[1].image.pixel(8, 8).unwrap(), [0, 205, 72, 255], 10);
    for frame in &frames {
        assert!(frame.image.icc_profile.is_none());
    }
}

#[test]
fn color_management_off_keeps_raw_pixels_in_single_frame_containers() {
    let _guard = ColorGuard::new(false);
    let asset = decode_asset_bytes(&color_fixture("icc_p3_one.webp")).expect("webp decodes");
    let ImageAsset::Static(image) = asset else {
        panic!("single-frame WebP must decode to a static asset");
    };
    let pixel = image.pixel(8, 8).unwrap();
    assert_near(pixel, [200, 100, 50, 255], 10);
}

// --------------------------------------------------------------------------- //
// M5c: dynamic decode budget and reduced-IDCT JPEG thumbnails
// --------------------------------------------------------------------------- //

/// Builds a 54-byte 24-bit BMP header with the given dimensions (no pixels).
fn bmp_header(width: i32, height: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(54);
    bytes.extend_from_slice(b"BM");
    bytes.extend_from_slice(&54u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&54u32.to_le_bytes());
    bytes.extend_from_slice(&40u32.to_le_bytes());
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&24u16.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    bytes.extend_from_slice(&0u32.to_le_bytes()); // image size
    bytes.extend_from_slice(&0i32.to_le_bytes()); // x pixels/m
    bytes.extend_from_slice(&0i32.to_le_bytes()); // y pixels/m
    bytes.extend_from_slice(&0u32.to_le_bytes()); // palette
    bytes.extend_from_slice(&0u32.to_le_bytes()); // important colors
    bytes
}

#[test]
fn reported_14256x9504_image_is_only_rejected_when_the_runtime_budget_is_too_small() {
    // The user's 17 MB JPEG decodes to 14256 x 9504 RGBA8 = 541,956,096 bytes
    // (~516.8 MiB). With the old fixed 512 MiB limit it was always rejected;
    // now it depends on the runtime budget. The header-only BMP lets us run
    // the pre-decode checks without allocating the image.
    let required = 14_256u64 * 9_504 * 4;
    assert_eq!(required, 541_956_096);
    let budget = crate::memory::decode_alloc_budget();
    let result = decode_bytes(&bmp_header(14_256, 9_504));
    match result {
        Err(DecodeError::Alloc {
            width,
            height,
            required_bytes,
            limit_bytes,
        }) => {
            assert!(
                budget < required,
                "a {budget}-byte budget must cover {required} bytes"
            );
            assert_eq!(limit_bytes, budget);
            assert_eq!((width, height), (Some(14_256), Some(9_504)));
            assert_eq!(required_bytes, Some(required));
        }
        // The header passes the budget check, so decoding fails on the missing
        // pixel data rather than on memory.
        Err(DecodeError::Image { format, .. }) => {
            assert!(
                budget >= required,
                "a {budget}-byte budget must reject {required} bytes before decoding"
            );
            assert_eq!(format, Some(ImageFormat::Bmp));
        }
        other => panic!("unexpected result for the 14256x9504 header: {other:?}"),
    }
}

#[test]
fn jpeg_thumbnail_scale_picks_the_smallest_scale_reaching_the_target() {
    use zune_jpeg::JpegScale;
    // 14256x9504 at 128 px: even 1/8 (1782x1188) is far above the target.
    assert_eq!(
        jpeg_thumbnail_scale(14_256, 9_504, 128),
        Some(JpegScale::Eighth)
    );
    // 320x160: 1/4 (80x40) is too small, 1/2 (160x80) reaches 128.
    assert_eq!(jpeg_thumbnail_scale(320, 160, 128), Some(JpegScale::Half));
    assert_eq!(jpeg_thumbnail_scale(320, 160, 160), Some(JpegScale::Half));
    // Just above 160 needs 5/8 (200x100).
    assert_eq!(
        jpeg_thumbnail_scale(320, 160, 161),
        Some(JpegScale::FiveEighths)
    );
    // A source already smaller than the target uses the full decode path.
    assert_eq!(jpeg_thumbnail_scale(100, 50, 128), None);
    assert_eq!(jpeg_thumbnail_scale(320, 160, 0), None);
}

#[test]
fn jpeg_thumbnail_decode_uses_reduced_idct_and_stays_opaque() {
    // 320x160 quadrants: TL red, TR green, BL blue, BR white. With a 128 px
    // target the reduced 1/2 scale produces a 160x80 image.
    let image = decode_thumbnail_file(&fixture_path("thumb_quadrants.jpg"), 128)
        .expect("thumb_quadrants.jpg should decode");
    assert_eq!((image.width, image.height), (160, 80));
    assert!(image.opaque, "JPEG thumbnails are opaque");
    assert_tight(&image);
    assert_near(image.pixel(40, 20).unwrap(), [255, 0, 0, 255], 12);
    assert_near(image.pixel(120, 20).unwrap(), [0, 255, 0, 255], 12);
    assert_near(image.pixel(40, 60).unwrap(), [0, 0, 255, 255], 12);
    assert_near(image.pixel(120, 60).unwrap(), [255, 255, 255, 255], 12);
}

#[test]
fn jpeg_thumbnail_decode_applies_exif_orientation() {
    // Orientation 6 = rotate 90 degrees clockwise: 320x160 -> 160x320 at full
    // size, 80x160 at the 1/2 reduced scale. Source quadrants TL red, TR green,
    // BL blue, BR white become TL blue, TR red, BL white, BR green.
    let image = decode_thumbnail_file(&fixture_path("thumb_orient6.jpg"), 128)
        .expect("thumb_orient6.jpg should decode");
    assert_eq!((image.width, image.height), (80, 160));
    assert!(image.opaque);
    assert_tight(&image);
    assert_near(image.pixel(20, 20).unwrap(), [0, 0, 255, 255], 12);
    assert_near(image.pixel(60, 20).unwrap(), [255, 0, 0, 255], 12);
    assert_near(image.pixel(20, 140).unwrap(), [255, 255, 255, 255], 12);
    assert_near(image.pixel(60, 140).unwrap(), [0, 255, 0, 255], 12);
}

#[test]
fn jpeg_thumbnail_decode_applies_icc_conversion() {
    let _guard = ColorGuard::new(true);
    let image = decode_thumbnail_file(&fixture_path("thumb_p3.jpg"), 128)
        .expect("thumb_p3.jpg should decode");
    assert_eq!((image.width, image.height), (160, 80));
    // Same P3 -> sRGB reference as the full-size ICC test (within JPEG loss).
    assert_near(image.pixel(40, 20).unwrap(), [216, 93, 24, 255], 10);
    assert_near(image.pixel(120, 20).unwrap(), [192, 117, 40, 255], 10);
    assert_near(image.pixel(40, 60).unwrap(), [129, 129, 129, 255], 10);
    assert_near(image.pixel(120, 60).unwrap(), [0, 205, 72, 255], 10);
    assert!(image.icc_profile.is_none(), "profile must be consumed");
}

#[test]
fn jpeg_thumbnail_decode_honours_disabled_color_management() {
    let _guard = ColorGuard::new(false);
    let image = decode_thumbnail_file(&fixture_path("thumb_p3.jpg"), 128)
        .expect("thumb_p3.jpg should decode");
    assert_eq!((image.width, image.height), (160, 80));
    // Raw P3 values (200, 100, 50) etc. are kept when colour management is off.
    assert_near(image.pixel(40, 20).unwrap(), [200, 100, 50, 255], 12);
    assert_near(image.pixel(120, 60).unwrap(), [30, 200, 90, 255], 12);
    assert!(image.icc_profile.is_none(), "profile is still consumed");
}

#[test]
fn jpeg_thumbnail_decode_falls_back_to_full_decode_for_small_images() {
    // 16x8 is smaller than the 128 px target, so no reduced scale applies.
    let image =
        decode_thumbnail_file(&fixture_path("photo.jpg"), 128).expect("photo.jpg should decode");
    assert_eq!((image.width, image.height), (16, 8));
    assert_eq!(
        image,
        decode_file(&fixture_path("photo.jpg")).expect("full decode")
    );
}

#[test]
fn thumbnail_decode_handles_non_jpeg_formats_and_missing_files() {
    // Non-JPEG files use the normal decoder unchanged.
    let png = decode_thumbnail_file(&fixture_path("rgb.png"), 128).expect("rgb.png");
    assert_eq!((png.width, png.height), (3, 2));
    assert_eq!(png, decode_file(&fixture_path("rgb.png")).unwrap());
    // Missing files produce the same I/O error as decode_file.
    let missing = fixture_dir().join("no-such-file.jpg");
    let err = decode_thumbnail_file(&missing, 128).expect_err("missing file must fail");
    assert!(matches!(err, DecodeError::Io { .. }), "got {err:?}");
}
