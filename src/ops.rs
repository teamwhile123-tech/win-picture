//! Pure pixel operations used by the M4 system integration.
//!
//! The clipboard and wallpaper actions need the picture as the user currently
//! sees it: the canonical `ViewTransform` (clockwise quarter turns plus an
//! optional horizontal mirror) is baked into a fresh RGBA buffer here. Zoom,
//! panning and the window size are view state and are intentionally *not*
//! applied — the copied/wallpaper image always has the source resolution
//! (width/height swapped for odd rotations), so pasting it elsewhere keeps
//! full quality.

use crate::camera::ViewTransform;
use crate::decoder::DecodedImage;

/// Returns the image with `transform` applied to its pixels.
///
/// `display = flip_h(rot_cw^rotation(source))`, matching the shader path in
/// `render/checkerboard.wgsl`. The source is left untouched.
pub fn transform_image(image: &DecodedImage, transform: ViewTransform) -> DecodedImage {
    let (width, height) = (image.width, image.height);
    let rotation = transform.rotation();
    let flip_h = transform.flipped();
    let (out_w, out_h) = transform.display_size((width, height));
    let mut rgba = vec![0u8; out_w as usize * out_h as usize * 4];
    if width == 0 || height == 0 || out_w == 0 || out_h == 0 {
        return DecodedImage::new(out_w, out_h, rgba);
    }
    for dy in 0..out_h {
        for dx in 0..out_w {
            // Undo the horizontal mirror first (it was applied last).
            let (px, py) = if flip_h {
                (out_w - 1 - dx, dy)
            } else {
                (dx, dy)
            };
            // Then undo the clockwise rotation.
            let (sx, sy) = match rotation & 3 {
                0 => (px, py),
                1 => (py, height - 1 - px),
                2 => (width - 1 - px, height - 1 - py),
                _ => (width - 1 - py, px),
            };
            let src = (sy as usize * width as usize + sx as usize) * 4;
            let dst = (dy as usize * out_w as usize + dx as usize) * 4;
            rgba[dst..dst + 4].copy_from_slice(&image.rgba[src..src + 4]);
        }
    }
    DecodedImage::new(out_w, out_h, rgba)
}

/// True when the original file can be handed to Windows as a wallpaper as-is.
///
/// Windows only accepts BMP, JPEG and PNG. An identity view transform can pass
/// the original path (Windows honours EXIF orientation for JPEG itself); a
/// rotated/flipped view, GIF or WebP needs a rendered PNG instead.
pub fn can_use_original_as_wallpaper(path: &std::path::Path, transform: ViewTransform) -> bool {
    if transform != ViewTransform::IDENTITY {
        return false;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("bmp")
                || ext.eq_ignore_ascii_case("jpg")
                || ext.eq_ignore_ascii_case("jpeg")
                || ext.eq_ignore_ascii_case("png")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::Point;
    use std::path::Path;

    /// 2x3 source where every pixel is unique: (x, y, 0, 255).
    fn source() -> DecodedImage {
        let mut rgba = Vec::new();
        for y in 0..3u8 {
            for x in 0..2u8 {
                rgba.extend_from_slice(&[x, y, 0, 255]);
            }
        }
        DecodedImage::new(2, 3, rgba)
    }

    fn pixel(image: &DecodedImage, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * image.width as usize + x as usize) * 4;
        [
            image.rgba[i],
            image.rgba[i + 1],
            image.rgba[i + 2],
            image.rgba[i + 3],
        ]
    }

    #[test]
    fn identity_copies_pixels() {
        let out = transform_image(&source(), ViewTransform::IDENTITY);
        assert_eq!((out.width, out.height), (2, 3));
        assert_eq!(out.rgba, source().rgba);
    }

    #[test]
    fn rotate_clockwise_swaps_axes_and_matches_camera_mapping() {
        let transform = ViewTransform::IDENTITY.rotate_clockwise();
        let out = transform_image(&source(), transform);
        assert_eq!((out.width, out.height), (3, 2));
        // Display (0,0) samples source (0,2): the bottom-left corner moves to
        // the top-left under a clockwise turn.
        assert_eq!(pixel(&out, 0, 0), [0, 2, 0, 255]);
        assert_eq!(pixel(&out, 2, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&out, 0, 1), [1, 2, 0, 255]);
        // Every display pixel agrees with the camera's display→image mapping.
        let display_size = transform.display_size((2, 3));
        for dy in 0..display_size.1 {
            for dx in 0..display_size.0 {
                let p = transform
                    .display_to_image(Point::new(dx as f64 + 0.5, dy as f64 + 0.5), display_size);
                let sx = p.x.floor() as u32;
                let sy = p.y.floor() as u32;
                let expected = pixel(&source(), sx.min(1), sy.min(2));
                assert_eq!(pixel(&out, dx, dy), expected, "display ({dx},{dy})");
            }
        }
    }

    #[test]
    fn rotate_half_and_counter_clockwise_map_corners() {
        let half = ViewTransform::IDENTITY
            .rotate_clockwise()
            .rotate_clockwise();
        let out = transform_image(&source(), half);
        assert_eq!((out.width, out.height), (2, 3));
        assert_eq!(pixel(&out, 0, 0), [1, 2, 0, 255]);
        assert_eq!(pixel(&out, 1, 2), [0, 0, 0, 255]);

        let ccw = ViewTransform::IDENTITY.rotate_counter_clockwise();
        let out = transform_image(&source(), ccw);
        assert_eq!((out.width, out.height), (3, 2));
        // CCW: source (1,0) (top-right) becomes display (0,0).
        assert_eq!(pixel(&out, 0, 0), [1, 0, 0, 255]);
    }

    #[test]
    fn flip_horizontal_mirrors_the_displayed_image() {
        let out = transform_image(&source(), ViewTransform::IDENTITY.flip_horizontal());
        assert_eq!((out.width, out.height), (2, 3));
        assert_eq!(pixel(&out, 0, 0), [1, 0, 0, 255]);
        assert_eq!(pixel(&out, 1, 2), [0, 2, 0, 255]);
    }

    #[test]
    fn flip_after_rotation_applies_in_display_space() {
        let transform = ViewTransform::IDENTITY.rotate_clockwise().flip_horizontal();
        let out = transform_image(&source(), transform);
        assert_eq!((out.width, out.height), (3, 2));
        // Rotated image had source (0,2) at display (0,0); flipping puts it at (2,0).
        assert_eq!(pixel(&out, 2, 0), [0, 2, 0, 255]);
        assert_eq!(pixel(&out, 0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn wallpaper_passthrough_only_for_identity_and_supported_formats() {
        assert!(can_use_original_as_wallpaper(
            Path::new("a.PNG"),
            ViewTransform::IDENTITY
        ));
        assert!(can_use_original_as_wallpaper(
            Path::new("a.jpg"),
            ViewTransform::IDENTITY
        ));
        assert!(can_use_original_as_wallpaper(
            Path::new("a.bmp"),
            ViewTransform::IDENTITY
        ));
        assert!(!can_use_original_as_wallpaper(
            Path::new("a.gif"),
            ViewTransform::IDENTITY
        ));
        assert!(!can_use_original_as_wallpaper(
            Path::new("a.webp"),
            ViewTransform::IDENTITY
        ));
        let rotated = ViewTransform::IDENTITY.rotate_clockwise();
        assert!(!can_use_original_as_wallpaper(Path::new("a.png"), rotated));
    }
}
