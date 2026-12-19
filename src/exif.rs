//! EXIF metadata extraction for the information panel (M5a).
//!
//! Parsing happens on a background thread from the file bytes (read with the
//! same shared, zero-hold reader as decoding); the UI thread only receives a
//! small [`ExifSummary`] value. Nothing here touches the Windows Shell or a
//! COM thumbnail/preview handler: the metadata comes from the file itself.
//!
//! The crate (`kamadak-exif`) understands JPEG, PNG, WebP and TIFF containers.
//! GIF/BMP have no EXIF block, so they simply yield an empty summary.

use std::io::Cursor;
use std::path::Path;

/// Photographic metadata shown in the information panel. All fields are
/// optional because most images carry only a subset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExifSummary {
    /// Camera make and model, e.g. `Canon EOS R5`.
    pub camera: Option<String>,
    /// Lens model.
    pub lens: Option<String>,
    /// Shutter time as a display string, e.g. `1/250 s`.
    pub exposure: Option<String>,
    /// Aperture as a display string, e.g. `f/2.8`.
    pub aperture: Option<String>,
    /// ISO sensitivity, e.g. `ISO 200`.
    pub iso: Option<String>,
    /// Focal length as a display string, e.g. `50 mm`.
    pub focal_length: Option<String>,
    /// Capture time as stored, e.g. `2024:05:01 12:34:56`.
    pub taken: Option<String>,
}

/// Converts an EXIF ASCII value to text, dropping the trailing NUL padding
/// some writers keep and trimming surrounding whitespace.
fn clean_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
        .to_owned()
}

/// Formats a shutter time in seconds as `1/N s` (below 0.5 s) or `x.x s`.
/// Zero, negative and non-finite values are rejected (no exposure line).
pub fn format_exposure(seconds: f64) -> Option<String> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    if seconds < 0.5 {
        let denominator = (1.0 / seconds).round() as u64;
        // A tiny positive value rounds to 0; guard against `1/0 s`.
        if denominator == 0 {
            return None;
        }
        Some(format!("1/{denominator} s"))
    } else {
        Some(format!("{seconds:.1} s"))
    }
}

impl ExifSummary {
    /// True when at least one field is present.
    pub fn is_empty(&self) -> bool {
        self.camera.is_none()
            && self.lens.is_none()
            && self.exposure.is_none()
            && self.aperture.is_none()
            && self.iso.is_none()
            && self.focal_length.is_none()
            && self.taken.is_none()
    }

    /// Parses EXIF metadata from in-memory file bytes.
    ///
    /// Malformed EXIF data never fails the image: whatever could be parsed is
    /// returned, and a missing/unsupported block yields an empty summary.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut reader = Cursor::new(bytes);
        let exif = match exif::Reader::new().read_from_container(&mut reader) {
            Ok(exif) => exif,
            Err(_) => return Self::default(),
        };
        use exif::{In, Tag, Value};

        let text = |tag: Tag| -> Option<String> {
            let field = exif.get_field(tag, In::PRIMARY)?;
            let value = match &field.value {
                Value::Ascii(parts) => parts.first().map(|bytes| clean_text(bytes)),
                _ => Some(field.display_value().to_string().trim().to_owned()),
            };
            value.filter(|text| !text.is_empty())
        };

        let make = text(Tag::Make);
        let model = text(Tag::Model);
        let camera = match (make, model) {
            (Some(make), Some(model)) => {
                if model.starts_with(&make) {
                    Some(model)
                } else {
                    Some(format!("{make} {model}"))
                }
            }
            (Some(make), None) => Some(make),
            (None, Some(model)) => Some(model),
            (None, None) => None,
        };

        let rational = |tag: Tag| -> Option<f64> {
            let field = exif.get_field(tag, In::PRIMARY)?;
            match &field.value {
                Value::Rational(values) => values.first().map(|value| value.to_f64()),
                // Tolerate writers that store a rational as a SHORT/LONG pair
                // (numerator, denominator); real cameras use RATIONAL.
                Value::Short(values) if values.len() >= 2 && values[1] != 0 => {
                    Some(f64::from(values[0]) / f64::from(values[1]))
                }
                Value::Long(values) if values.len() >= 2 && values[1] != 0 => {
                    Some(values[0] as f64 / values[1] as f64)
                }
                _ => None,
            }
        };

        let exposure = rational(Tag::ExposureTime).and_then(format_exposure);

        let aperture = rational(Tag::FNumber).map(|value| format!("f/{value:.1}"));

        let iso = exif
            .get_field(Tag::PhotographicSensitivity, In::PRIMARY)
            .or_else(|| exif.get_field(Tag::ISOSpeed, In::PRIMARY))
            .and_then(|field| field.value.get_uint(0))
            .map(|value| format!("ISO {value}"));

        let focal_length = rational(Tag::FocalLength).map(|value| format!("{value:.0} mm"));

        let taken = exif
            .get_field(Tag::DateTimeOriginal, In::PRIMARY)
            .or_else(|| exif.get_field(Tag::DateTime, In::PRIMARY))
            .and_then(|field| match &field.value {
                Value::Ascii(parts) => parts.first().map(|bytes| clean_text(bytes)),
                _ => None,
            })
            .filter(|text| !text.is_empty());

        Self {
            camera,
            lens: text(Tag::LensModel),
            exposure,
            aperture,
            iso,
            focal_length,
            taken,
        }
    }

    /// Reads `path` with the shared zero-hold reader and parses its EXIF block.
    ///
    /// I/O and parse failures both yield an empty summary; metadata must never
    /// prevent an image from being shown.
    pub fn from_path(path: &Path) -> Self {
        // GIF and BMP have no EXIF block in `kamadak-exif`; sniff the first
        // bytes with the same shared, zero-hold reader and skip the full read
        // (a large BMP would otherwise be loaded just to return nothing).
        let Some(header) = crate::decoder::read_file_head_shared(path, 16).ok() else {
            return Self::default();
        };
        if header.starts_with(b"GIF87a")
            || header.starts_with(b"GIF89a")
            || header.starts_with(b"BM")
        {
            return Self::default();
        }
        match crate::decoder::read_file_shared(path) {
            Ok(bytes) => Self::from_bytes(&bytes),
            Err(_) => Self::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("decoder")
            .join(name);
        std::fs::read(path).expect("fixture should exist")
    }

    #[test]
    fn fixture_without_exif_yields_an_empty_summary() {
        let summary = ExifSummary::from_bytes(&fixture("rgb.png"));
        assert!(summary.is_empty());
    }

    #[test]
    fn exif_fixture_is_parsed_into_all_fields() {
        let summary = ExifSummary::from_bytes(&fixture("exif_full.jpg"));
        assert_eq!(summary.camera.as_deref(), Some("WinPicCam TestModel X1"));
        assert_eq!(summary.lens.as_deref(), Some("TestLens 50mm"));
        assert_eq!(summary.exposure.as_deref(), Some("1/250 s"));
        assert_eq!(summary.aperture.as_deref(), Some("f/2.8"));
        assert_eq!(summary.iso.as_deref(), Some("ISO 200"));
        assert_eq!(summary.focal_length.as_deref(), Some("50 mm"));
        assert_eq!(summary.taken.as_deref(), Some("2024:05:01 12:34:56"));
    }

    #[test]
    fn corrupt_bytes_yield_an_empty_summary() {
        let summary = ExifSummary::from_bytes(b"not an image at all");
        assert!(summary.is_empty());
    }

    #[test]
    fn missing_file_yields_an_empty_summary() {
        let summary = ExifSummary::from_path(Path::new("Z:\\definitely\\missing\\file.jpg"));
        assert!(summary.is_empty());
    }

    #[test]
    fn summary_reports_empty_only_when_all_fields_are_missing() {
        let summary = ExifSummary {
            camera: Some("Canon EOS R5".to_owned()),
            ..Default::default()
        };
        assert!(!summary.is_empty());
        assert!(ExifSummary::default().is_empty());
    }

    #[test]
    fn clean_text_trims_whitespace_and_nul_padding() {
        assert_eq!(clean_text(b"  WinPicCam \0\0"), "WinPicCam");
        assert_eq!(clean_text(b"\0\tModel X1\r\n\0"), "Model X1");
        assert_eq!(clean_text(b"\0\0\0"), "");
        assert_eq!(clean_text(b""), "");
        assert_eq!(clean_text(b"Lens 50mm\0"), "Lens 50mm");
    }

    #[test]
    fn exposure_formatting_rejects_non_positive_and_non_finite_values() {
        // M5b P3: 0, negative and NaN/Inf must not produce a bogus exposure line.
        assert_eq!(format_exposure(0.0), None);
        assert_eq!(format_exposure(-0.01), None);
        assert_eq!(format_exposure(f64::NAN), None);
        assert_eq!(format_exposure(f64::INFINITY), None);
        assert_eq!(format_exposure(f64::NEG_INFINITY), None);
        assert_eq!(format_exposure(1.0 / 250.0).as_deref(), Some("1/250 s"));
        assert_eq!(format_exposure(0.3).as_deref(), Some("1/3 s"));
        assert_eq!(format_exposure(0.5).as_deref(), Some("0.5 s"));
        assert_eq!(format_exposure(2.5).as_deref(), Some("2.5 s"));
    }

    #[test]
    fn gif_and_bmp_headers_are_skipped_without_reading_the_whole_file() {
        // The head sniffing path returns an empty summary for GIF/BMP bytes.
        for name in ["still.gif", "rgb.bmp"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/decoder")
                .join(name);
            assert!(ExifSummary::from_path(&path).is_empty(), "{name}");
        }
        // A real JPEG with EXIF still parses through from_path.
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/decoder/exif_full.jpg");
        assert_eq!(
            ExifSummary::from_path(&path).camera.as_deref(),
            Some("WinPicCam TestModel X1")
        );
    }
}
