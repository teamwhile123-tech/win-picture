//! M5b: embedded ICC colour profile handling.
//!
//! Images may carry an ICC profile (JPEG `APP2 ICC_PROFILE`, PNG `iCCP`, WebP
//! `ICCP`, GIF application extension). When the profile is not sRGB, WinPic
//! converts the decoded RGBA pixels to sRGB with `qcms` (little CMS, pure
//! Rust) before the image enters the cache, so the GPU path and the CPU
//! thumbnail/histogram paths all see display-ready colours.
//!
//! * No profile, or an sRGB profile: pixels stay byte-identical.
//! * Unparseable/unsupported profile: the image is still shown, unconverted,
//!   and a trace line records why.
//! * `color_management = false` in config.toml disables the conversion; the
//!   raw pixel values are then shown unchanged.
//!
//! The profile bytes live in [`crate::decoder::DecodedImage::icc_profile`]
//! only until [`manage_image`] has run; the field is cleared afterwards so
//! the conversion is never applied twice.

use std::sync::atomic::{AtomicBool, Ordering};

use qcms::{DataType, Intent, Profile, Transform};

use crate::decoder::{AnimationFrame, DecodedImage, PixelStorage};

/// Process-wide switch, initialised from `config.color_management` at startup.
static ENABLED: AtomicBool = AtomicBool::new(true);

/// Sets whether embedded non-sRGB profiles are converted (config.toml).
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// True when colour management is enabled (default).
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// What happened to an image's embedded profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IccOutcome {
    /// The embedded profile describes sRGB; pixels are already display-ready.
    Srgb,
    /// A non-sRGB profile was converted to sRGB in place.
    Converted,
    /// The profile could not be parsed or has no RGB transform; pixels are
    /// shown unconverted.
    Unsupported,
}

/// Decodes the first record of an ICC `mluc` (multi-localized Unicode) tag
/// into a String. Layout: `mluc` + 4 reserved + u32 record count + u32 record
/// size, then records of (u16 language, u16 country, u32 byte length,
/// u32 byte offset). Every read is bounds-checked: malformed or truncated
/// tags simply yield `None` instead of panicking.
fn decode_mluc(data: &[u8]) -> Option<String> {
    if !data.starts_with(b"mluc") || data.len() < 16 {
        return None;
    }
    let u32_at = |at: usize| -> Option<usize> {
        let bytes = data.get(at..at + 4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
    };
    let record_count = u32_at(8)?;
    let record_size = u32_at(12)?;
    if record_count == 0 || record_size < 12 {
        return None;
    }
    // First record starts at byte 16.
    let length = u32_at(16 + 4)?;
    let offset = u32_at(16 + 8)?;
    let end = offset.checked_add(length)?;
    let bytes = data.get(offset..end)?;
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect();
    Some(String::from_utf16_lossy(&units))
}

/// True when the profile's `desc` tag names sRGB ("sRGB", "sRGB IEC61966-2.1", ...).
///
/// `qcms::Profile::is_sRGB` is only set for profiles constructed by qcms itself,
/// never for parsed ones, so a parsed sRGB profile would otherwise go through a
/// full identity transform (correct but wasted CPU, and it would rewrite the
/// bytes with rounding). The description check is a cheap, safe fast path: a
/// profile that is really sRGB is left byte-identical.
pub fn looks_like_srgb(profile: &[u8]) -> bool {
    if profile.len() < 132 {
        return false;
    }
    let read_u32 = |at: usize| -> Option<usize> {
        let bytes = profile.get(at..at + 4)?;
        Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize)
    };
    let Some(tag_count) = read_u32(128) else {
        return false;
    };
    for index in 0..tag_count.min(64) {
        let entry = 132 + index * 12;
        let Some(signature) = profile.get(entry..entry + 4) else {
            return false;
        };
        if signature != b"desc" {
            continue;
        }
        let (Some(offset), Some(length)) = (read_u32(entry + 4), read_u32(entry + 8)) else {
            return false;
        };
        let Some(data) = profile.get(offset..offset.saturating_add(length)) else {
            return false;
        };
        // `desc` may be plain ASCII (`desc` type) or a multi-localized Unicode
        // tag (`mluc` type, UTF-16BE). Check both representations.
        let ascii: String = data.iter().take(512).map(|&b| b as char).collect();
        if ascii.to_ascii_lowercase().contains("srgb") {
            return true;
        }
        if let Some(mluc) = decode_mluc(data)
            && mluc.to_lowercase().contains("srgb")
        {
            return true;
        }
    }
    false
}

/// Converts straight-alpha RGBA8 pixels described by `profile` to sRGB in
/// place. Alpha bytes are preserved by `qcms`; only R, G and B change.
///
/// Pure function (no global state) so it can be tested directly;
/// [`manage_image`] is the decoder-facing wrapper.
pub fn convert_to_srgb(rgba: &mut [u8], profile: &[u8]) -> IccOutcome {
    let Some(source) = Profile::new_from_slice(profile, false) else {
        return IccOutcome::Unsupported;
    };
    if source.is_sRGB() || looks_like_srgb(profile) {
        return IccOutcome::Srgb;
    }
    let target = Profile::new_sRGB();
    let Some(transform) = Transform::new(&source, &target, DataType::RGBA8, Intent::Perceptual)
    else {
        return IccOutcome::Unsupported;
    };
    transform.apply(rgba);
    IccOutcome::Converted
}

/// Converts tightly packed RGB8 pixels described by `profile` to sRGB in
/// place (the opaque-storage counterpart of [`convert_to_srgb`]).
pub fn convert_to_srgb_rgb(rgb: &mut [u8], profile: &[u8]) -> IccOutcome {
    let Some(source) = Profile::new_from_slice(profile, false) else {
        return IccOutcome::Unsupported;
    };
    if source.is_sRGB() || looks_like_srgb(profile) {
        return IccOutcome::Srgb;
    }
    let target = Profile::new_sRGB();
    let Some(transform) = Transform::new(&source, &target, DataType::RGB8, Intent::Perceptual)
    else {
        return IccOutcome::Unsupported;
    };
    transform.apply(rgb);
    IccOutcome::Converted
}

/// Applies colour management to a freshly decoded image, if needed and
/// enabled. Always consumes the embedded profile so a second call is a no-op.
pub fn manage_image(image: &mut DecodedImage) {
    let Some(profile) = image.icc_profile.take() else {
        return;
    };
    if !enabled() {
        return;
    }
    if image.width == 0 || image.height == 0 {
        return;
    }
    let outcome = match &mut image.storage {
        PixelStorage::Rgb(rgb) => convert_to_srgb_rgb(rgb, &profile),
        PixelStorage::Rgba(rgba) => convert_to_srgb(rgba, &profile),
    };
    if outcome == IccOutcome::Converted && crate::trace::enabled() {
        crate::trace::log(format!(
            "icc: converted {}x{} from embedded profile to sRGB",
            image.width, image.height
        ));
    }
}

/// Applies `profile` to every animation frame, building the qcms transform
/// once. The profile is consumed (each frame's `icc_profile` is cleared).
pub fn manage_frames(frames: &mut [AnimationFrame], profile: &[u8]) {
    if !enabled() || frames.is_empty() {
        return;
    }
    let Some(source) = Profile::new_from_slice(profile, false) else {
        return;
    };
    if source.is_sRGB() || looks_like_srgb(profile) {
        return;
    }
    let target = Profile::new_sRGB();
    let rgba_transform = Transform::new(&source, &target, DataType::RGBA8, Intent::Perceptual);
    let rgb_transform = Transform::new(&source, &target, DataType::RGB8, Intent::Perceptual);
    if rgba_transform.is_none() && rgb_transform.is_none() {
        return;
    }
    let count = frames.len();
    for frame in frames {
        match &mut frame.image.storage {
            PixelStorage::Rgba(rgba) => {
                if let Some(transform) = &rgba_transform {
                    transform.apply(rgba);
                }
            }
            PixelStorage::Rgb(rgb) => {
                if let Some(transform) = &rgb_transform {
                    transform.apply(rgb);
                }
            }
        }
        frame.image.icc_profile = None;
    }
    if crate::trace::enabled() {
        crate::trace::log(format!(
            "icc: converted {count} animation frame(s) from embedded profile to sRGB"
        ));
    }
}

/// Shared lock for tests that toggle the process-wide `ENABLED` switch.
///
/// The colour-management setting is global; tests in this module and decoder
/// tests (via `ColorGuard`) must hold this lock so parallel test threads never
/// observe each other's setting.
#[cfg(test)]
pub(crate) fn test_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &LOCK
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/color")
            .join(name);
        std::fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
    }

    #[test]
    fn srgb_profile_is_detected_and_leaves_pixels_untouched() {
        // Pillow/lcms sRGB profile; qcms's parsed profiles never flag `is_sRGB`,
        // so the profile description is inspected as a fast path.
        let profile = fixture("srgb.icc");
        assert!(looks_like_srgb(&profile));
        assert!(!looks_like_srgb(&fixture("display_p3.icc")));
        let mut pixels = vec![
            10, 20, 30, 255, 200, 100, 50, 128, 0, 0, 0, 0, 255, 255, 255, 7,
        ];
        let original = pixels.clone();
        assert_eq!(convert_to_srgb(&mut pixels, &profile), IccOutcome::Srgb);
        assert_eq!(pixels, original);
    }

    #[test]
    fn display_p3_profile_is_converted_to_srgb_and_alpha_is_preserved() {
        let profile = fixture("display_p3.icc");
        // P3 (200, 100, 50) is a wider-gamut orange; in sRGB it becomes a
        // different, less saturated triple (Pillow/lcms gives 216, 93, 24).
        // Alpha bytes must pass through unchanged.
        let mut pixels = vec![200, 100, 50, 200, 128, 128, 128, 128, 0, 0, 0, 0];
        let outcome = convert_to_srgb(&mut pixels, &profile);
        assert_eq!(outcome, IccOutcome::Converted);
        assert_eq!(pixels[3], 200);
        assert_eq!(pixels[7], 128);
        assert_eq!(pixels[11], 0);
        // Direction matches a known-good CMM (within a few 8-bit steps).
        assert!((pixels[0] as i32 - 216).abs() <= 6, "r={}", pixels[0]);
        assert!((pixels[1] as i32 - 93).abs() <= 6, "g={}", pixels[1]);
        assert!((pixels[2] as i32 - 24).abs() <= 6, "b={}", pixels[2]);
        // Mid grey stays (nearly) neutral.
        let (r, g, b) = (pixels[4] as i32, pixels[5] as i32, pixels[6] as i32);
        assert!(
            (r - g).abs() <= 3 && (g - b).abs() <= 3,
            "grey drift: {r},{g},{b}"
        );
    }

    #[test]
    fn invalid_or_empty_profile_is_reported_as_unsupported_and_pixels_survive() {
        let mut pixels = vec![1, 2, 3, 4];
        assert_eq!(convert_to_srgb(&mut pixels, b""), IccOutcome::Unsupported);
        assert_eq!(
            convert_to_srgb(&mut pixels, b"not a profile"),
            IccOutcome::Unsupported
        );
        // A truncated but otherwise valid header must not panic.
        let mut truncated = fixture("display_p3.icc");
        truncated.truncate(100);
        assert_eq!(
            convert_to_srgb(&mut pixels, &truncated),
            IccOutcome::Unsupported
        );
        assert_eq!(pixels, vec![1, 2, 3, 4]);
    }

    #[test]
    fn manage_image_consumes_the_profile_and_is_idempotent() {
        let _lock = test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set_enabled(true);
        let profile = fixture("display_p3.icc");
        let mut pixels = vec![255, 0, 0, 255];
        let mut expected = pixels.clone();
        assert_eq!(
            convert_to_srgb(&mut expected, &profile),
            IccOutcome::Converted
        );
        let mut image = DecodedImage::new(1, 1, pixels.clone()).with_icc_profile(Some(profile));
        manage_image(&mut image);
        assert!(image.icc_profile.is_none(), "profile must be consumed");
        assert_eq!(image.rgba_bytes().as_ref(), expected.as_slice());
        // Second call: no profile left, nothing changes.
        let once = image.rgba_bytes().into_owned();
        manage_image(&mut image);
        assert_eq!(image.rgba_bytes().as_ref(), once.as_slice());
        // No profile: untouched.
        let mut plain = DecodedImage::new(1, 1, pixels.clone());
        manage_image(&mut plain);
        assert_eq!(plain.rgba_bytes().as_ref(), pixels.as_slice());
        // An sRGB profile is consumed without touching the pixels.
        let srgb = fixture("srgb.icc");
        pixels = vec![7, 8, 9, 255];
        let mut already = DecodedImage::new(1, 1, pixels.clone()).with_icc_profile(Some(srgb));
        manage_image(&mut already);
        assert!(already.icc_profile.is_none());
        assert_eq!(already.rgba_bytes().as_ref(), pixels.as_slice());
    }

    /// Builds a minimal ICC container with one `desc` tag holding `tag_data`.
    fn profile_with_desc(tag_data: &[u8]) -> Vec<u8> {
        // 128-byte header + 4-byte tag count + one 12-byte tag entry.
        let mut profile = vec![0u8; 144];
        profile[0..4].copy_from_slice(&((144 + tag_data.len()) as u32).to_be_bytes());
        profile[36..40].copy_from_slice(b"acsp");
        profile[128..132].copy_from_slice(&1u32.to_be_bytes());
        profile[132..136].copy_from_slice(b"desc");
        profile[136..140].copy_from_slice(&144u32.to_be_bytes());
        profile[140..144].copy_from_slice(&(tag_data.len() as u32).to_be_bytes());
        profile.extend_from_slice(tag_data);
        profile
    }

    #[test]
    fn truncated_mluc_desc_tags_do_not_panic() {
        // M5b review P2: `mluc` with only 4..7 bytes (or a truncated record)
        // used to index `data[8..]` and panic.
        for length in 4..=16usize {
            let mut data = b"mluc".to_vec();
            data.resize(length, 0);
            let profile = profile_with_desc(&data);
            assert!(!looks_like_srgb(&profile), "length {length}");
        }
        // A valid-looking header whose first record points past the end.
        let mut data = b"mluc\0\0\0\0".to_vec();
        data.extend_from_slice(&1u32.to_be_bytes()); // record count
        data.extend_from_slice(&12u32.to_be_bytes()); // record size
        data.extend_from_slice(&[0u8; 12]); // language/country + length + offset (0,0)
        data.extend_from_slice(&9999u32.to_be_bytes()); // bogus offset
        let profile = profile_with_desc(&data);
        assert!(!looks_like_srgb(&profile));
        // A valid mluc with UTF-16BE "sRGB" is still detected.
        let mut text = Vec::new();
        for unit in "sRGB".encode_utf16() {
            text.extend_from_slice(&unit.to_be_bytes());
        }
        let mut data = b"mluc\0\0\0\0".to_vec();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&12u32.to_be_bytes());
        data.extend_from_slice(&[0, 0, 0, 0]); // language + country
        data.extend_from_slice(&(text.len() as u32).to_be_bytes());
        data.extend_from_slice(&28u32.to_be_bytes()); // offset from tag start
        data.extend_from_slice(&text);
        let profile = profile_with_desc(&data);
        assert!(looks_like_srgb(&profile));
    }
}
