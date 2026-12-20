//! RGB + luminance histogram computation for the information panel.
//!
//! The histogram is computed from the decoded RGBA pixels already in memory
//! (no file access). Fully transparent pixels are skipped so the shape of the
//! visible picture is measured. The luminance bin uses the Rec. 601 weights
//! `0.299 R + 0.587 G + 0.114 B`, matching most image editors.

/// Number of bins per channel (8-bit samples).
pub const BINS: usize = 256;

use crate::decoder::{DecodedImage, PixelStorage};

/// Channel histograms of one image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Histogram {
    /// Red channel counts.
    pub red: [u32; BINS],
    /// Green channel counts.
    pub green: [u32; BINS],
    /// Blue channel counts.
    pub blue: [u32; BINS],
    /// Luminance counts.
    pub luma: [u32; BINS],
    /// Number of pixels that contributed (alpha != 0).
    pub sampled: u64,
}

impl Histogram {
    /// Computes the histogram of tightly packed RGBA8 pixels.
    ///
    /// Fully transparent pixels (alpha 0) are skipped. Returns an empty
    /// histogram (`sampled == 0`) for an empty or malformed buffer.
    pub fn from_rgba(rgba: &[u8]) -> Self {
        let mut histogram = Self {
            red: [0; BINS],
            green: [0; BINS],
            blue: [0; BINS],
            luma: [0; BINS],
            sampled: 0,
        };
        for pixel in rgba.as_chunks::<4>().0 {
            if pixel[3] == 0 {
                continue;
            }
            histogram.add_rgb(pixel[0], pixel[1], pixel[2]);
        }
        histogram
    }

    /// Computes the histogram directly from a decoded image's storage form,
    /// without expanding opaque RGB8 images to a full RGBA8 buffer.
    pub fn from_decoded(image: &DecodedImage) -> Self {
        match &image.storage {
            PixelStorage::Rgba(rgba) => Self::from_rgba(rgba),
            PixelStorage::Rgb(rgb) => {
                let mut histogram = Self {
                    red: [0; BINS],
                    green: [0; BINS],
                    blue: [0; BINS],
                    luma: [0; BINS],
                    sampled: 0,
                };
                for pixel in rgb.as_chunks::<3>().0 {
                    histogram.add_rgb(pixel[0], pixel[1], pixel[2]);
                }
                histogram
            }
        }
    }

    fn add_rgb(&mut self, r: u8, g: u8, b: u8) {
        self.red[usize::from(r)] += 1;
        self.green[usize::from(g)] += 1;
        self.blue[usize::from(b)] += 1;
        let luma = (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) + 500) / 1000;
        self.luma[luma.min(255) as usize] += 1;
        self.sampled += 1;
    }

    /// True when no pixel was sampled (empty image or all transparent).
    pub fn is_empty(&self) -> bool {
        self.sampled == 0
    }

    /// Highest count across all four channels; 1 for an empty histogram so
    /// callers can normalize without a special case.
    pub fn peak(&self) -> u32 {
        let peak = self
            .red
            .iter()
            .chain(self.green.iter())
            .chain(self.blue.iter())
            .chain(self.luma.iter())
            .copied()
            .max()
            .unwrap_or(0);
        peak.max(1)
    }

    /// Normalizes one channel to `0.0..=1.0` against `peak`.
    pub fn normalized(channel: &[u32; BINS], peak: u32) -> [f32; BINS] {
        let peak = peak.max(1) as f32;
        let mut out = [0.0f32; BINS];
        for (slot, count) in out.iter_mut().zip(channel.iter()) {
            *slot = *count as f32 / peak;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_produces_an_empty_histogram() {
        let histogram = Histogram::from_rgba(&[]);
        assert!(histogram.is_empty());
        assert_eq!(histogram.sampled, 0);
        assert_eq!(histogram.peak(), 1);
    }

    #[test]
    fn counts_each_channel_and_luma() {
        // One red, one green, one blue, one white pixel.
        let rgba = [
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            255, 255, 255, 255, // white
        ];
        let histogram = Histogram::from_rgba(&rgba);
        assert_eq!(histogram.sampled, 4);
        assert_eq!(histogram.red[255], 2);
        assert_eq!(histogram.red[0], 2);
        assert_eq!(histogram.green[255], 2);
        assert_eq!(histogram.blue[255], 2);
        // Luma of red = 76.245 -> 76; green = 149.685 -> 150; blue = 29.07 -> 29; white = 255.
        assert_eq!(histogram.luma[76], 1);
        assert_eq!(histogram.luma[150], 1);
        assert_eq!(histogram.luma[29], 1);
        assert_eq!(histogram.luma[255], 1);
        assert_eq!(histogram.peak(), 2);
    }

    #[test]
    fn transparent_pixels_are_skipped() {
        let rgba = [255, 0, 0, 0, 10, 20, 30, 1];
        let histogram = Histogram::from_rgba(&rgba);
        assert_eq!(histogram.sampled, 1);
        assert_eq!(histogram.red[10], 1);
        assert_eq!(histogram.red[255], 0);
    }

    #[test]
    fn trailing_bytes_are_ignored() {
        let rgba = [1, 2, 3, 255, 9, 9];
        let histogram = Histogram::from_rgba(&rgba);
        assert_eq!(histogram.sampled, 1);
        assert_eq!(histogram.red[1], 1);
    }

    #[test]
    fn normalization_uses_the_peak() {
        let channel = [0u32; BINS];
        let normalized = Histogram::normalized(&channel, 0);
        assert!(normalized.iter().all(|value| *value == 0.0));
        let mut channel = [0u32; BINS];
        channel[10] = 50;
        channel[20] = 100;
        let normalized = Histogram::normalized(&channel, 100);
        assert_eq!(normalized[10], 0.5);
        assert_eq!(normalized[20], 1.0);
    }
}
