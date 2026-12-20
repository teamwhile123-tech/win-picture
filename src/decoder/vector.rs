//! M5b: SVG vector image rasterisation (resvg / usvg / tiny-skia, pure Rust).
//!
//! SVG files are not handled by the `image` crate. They are recognised by
//! content sniffing (an XML/text document whose root element is `<svg`), then
//! parsed with `usvg` and rasterised with `resvg` into straight-alpha RGBA8
//! at decode time, so the rest of WinPic (cache, thumbnails, histogram, ICC,
//! Tile Pyramid) treats an SVG exactly like any other image.
//!
//! Rasterisation resolution: the SVG's intrinsic size is used (CSS px, 96 DPI)
//! with a minimum longest side of [`MIN_BASE_SIDE`] px so that moderate zoom
//! stays crisp. Everything is still bounded by [`MAX_IMAGE_DIMENSION`] and the
//! runtime decode budget ([`crate::memory::decode_alloc_budget`]); deeper zoom
//! shows the cached raster scaled up
//! (dynamic re-rasterisation per zoom level is a documented M5b limitation).

use std::path::Path;

use super::{
    DecodeError, DecodedImage, MAX_IMAGE_DIMENSION, check_rgba_allocation, validate_dimensions,
};

/// Longest side (px) of the cached raster for small SVG documents.
pub const MIN_BASE_SIDE: u32 = 1024;

/// Largest raster produced for an SVG (keeps decode time and memory sane).
pub const MAX_BASE_SIDE: u32 = 8192;

/// Maximum number of leading bytes inspected for the `<svg` root element.
const SNIFF_WINDOW: usize = 4096;

/// Returns true when `bytes` look like an SVG document.
///
/// Only text/XML content is recognised: UTF-8 BOM and leading whitespace are
/// skipped, then an XML declaration, comment, DOCTYPE or the `<svg` element
/// must appear within the first [`SNIFF_WINDOW`] bytes. Binary image formats
/// and plain text are rejected.
pub fn looks_like_svg(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let window = &bytes[..bytes.len().min(SNIFF_WINDOW)];
    let text = match std::str::from_utf8(window) {
        Ok(text) => text,
        Err(err) => {
            // The window may cut a multi-byte character; use the valid prefix.
            match std::str::from_utf8(&window[..err.valid_up_to()]) {
                Ok(text) => text,
                Err(_) => return false,
            }
        }
    };
    let trimmed = text.trim_start_matches(|c: char| c.is_whitespace());
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if first != '<' {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    // Root element must be <svg (possibly after an XML declaration, comments
    // or a DOCTYPE). `<svgfoo` is not SVG.
    let mut rest = lower.as_str();
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("<?") {
            match after.find("?>") {
                Some(end) => rest = &after[end + 2..],
                None => return false,
            }
        } else if let Some(after) = rest.strip_prefix("<!--") {
            match after.find("-->") {
                Some(end) => rest = &after[end + 3..],
                None => return false,
            }
        } else if let Some(after) = rest.strip_prefix("<!doctype") {
            // DOCTYPE may have an internal subset in brackets; the root element
            // follows the closing `>`. Search generously within the window.
            match after.find('>') {
                Some(end) => rest = &after[end + 1..],
                None => return false,
            }
        } else {
            break;
        }
    }
    if let Some(after) = rest.strip_prefix("<svg") {
        // Must be followed by whitespace, `>`, or `/` (not `<svgx`).
        match after.chars().next() {
            None => true,
            Some(c) => c.is_whitespace() || c == '>' || c == '/',
        }
    } else {
        false
    }
}

/// Converts premultiplied RGBA8 (tiny-skia's native format) to straight alpha.
fn demultiply_premultiplied_rgba(pixels: &mut [u8]) {
    let (pixels, _) = pixels.as_chunks_mut::<4>();
    for pixel in pixels {
        let alpha = pixel[3] as u32;
        if alpha == 0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
        } else if alpha < 255 {
            pixel[0] = ((pixel[0] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            pixel[1] = ((pixel[1] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            pixel[2] = ((pixel[2] as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

/// Computes the raster size for an SVG whose intrinsic size is
/// `width` x `height` CSS px. Small documents are upscaled to
/// [`MIN_BASE_SIDE`] on the longest side; large ones are kept, but the
/// longest side is capped at [`MAX_BASE_SIDE`] and by the dimension / memory
/// limits.
pub fn raster_size(width: f32, height: f32) -> Result<(u32, u32, f32), DecodeError> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(DecodeError::Image {
            format: None,
            message: format!("SVG has an invalid intrinsic size {width}x{height}"),
        });
    }
    let max_side = width.max(height);
    // Scale so that the longest side lands in [MIN_BASE_SIDE, MAX_BASE_SIDE].
    let mut scale = 1.0f32;
    if max_side < MIN_BASE_SIDE as f32 {
        scale = MIN_BASE_SIDE as f32 / max_side;
    } else if max_side > MAX_BASE_SIDE as f32 {
        scale = MAX_BASE_SIDE as f32 / max_side;
    }
    let mut out_w = (width * scale).ceil().max(1.0);
    let mut out_h = (height * scale).ceil().max(1.0);
    // Never exceed the decoder's hard dimension limit.
    let longest = out_w.max(out_h);
    if longest > MAX_IMAGE_DIMENSION as f32 {
        let shrink = MAX_IMAGE_DIMENSION as f32 / longest;
        out_w *= shrink;
        out_h *= shrink;
        scale *= shrink;
    }
    let out_w = out_w.max(1.0) as u32;
    let out_h = out_h.max(1.0) as u32;
    validate_dimensions(out_w, out_h, None)?;
    check_rgba_allocation(out_w, out_h)?;
    // The final RGBA buffer must fit the memory budget (checked above).
    debug_assert!(u64::from(out_w) * u64::from(out_h) * 4 <= crate::memory::decode_alloc_budget());
    Ok((out_w, out_h, scale))
}

/// Process-wide system font database for SVG text, loaded on first use.
///
/// `FontdbResolver` is `Send + Sync` and its `LazyLock` state is initialised
/// once; keeping one instance avoids rescanning the system font directory for
/// every SVG (including thumbnails rasterised on the worker thread).
fn system_fonts() -> &'static resvg::usvg::FontdbResolver {
    static FONTS: std::sync::OnceLock<resvg::usvg::FontdbResolver> = std::sync::OnceLock::new();
    FONTS.get_or_init(resvg::usvg::FontdbResolver::system)
}

/// Parses and rasterises SVG bytes into a straight-alpha RGBA8 image.
///
/// `resources_dir` is the directory used to resolve relative `<image href>`
/// references (normally the SVG file's folder); `None` disables external
/// resources (only data: URIs and inline content render).
pub fn decode_svg_bytes(
    bytes: &[u8],
    resources_dir: Option<&Path>,
) -> Result<DecodedImage, DecodeError> {
    let mut options = resvg::usvg::Options {
        resources_dir: resources_dir.map(Path::to_path_buf),
        ..resvg::usvg::Options::default()
    };
    // Keep default DPI (96) but make sure the directory is absolute when
    // given, as usvg resolves relative hrefs against it.
    if let Some(dir) = options.resources_dir.as_mut()
        && let Ok(canonical) = std::fs::canonicalize(&*dir)
    {
        *dir = canonical;
    }
    // One shared, lazily loaded system font database for the whole process:
    // `FontdbResolver::system` itself is lazy (fonts are scanned on first
    // text), and caching the resolver keeps later SVGs and thumbnail workers
    // from scanning C:\Windows\Fonts again.
    let resolvers = resvg::usvg::Resolvers {
        font: system_fonts(),
        ..resvg::usvg::Resolvers::default()
    };
    let tree = resvg::usvg::Tree::from_data(bytes, &options, &resolvers).map_err(|err| {
        DecodeError::Image {
            format: None,
            message: format!("invalid SVG document: {err}"),
        }
    })?;
    let size = tree.size();
    let (out_w, out_h, scale) = raster_size(size.width(), size.height())?;
    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(out_w, out_h).ok_or_else(|| DecodeError::Alloc {
            width: Some(out_w),
            height: Some(out_h),
            required_bytes: Some(u64::from(out_w) * u64::from(out_h) * 4),
            limit_bytes: crate::memory::decode_alloc_budget(),
        })?;
    // The tree's own size is in CSS px; scale it to the raster size. When the
    // target size was clamped by the dimension limit, `scale` already accounts
    // for it; otherwise the raster size is the rounded-up intrinsic size, so
    // derive the exact transform from the actual pixel dimensions.
    let sx = out_w as f32 / size.width().max(f32::EPSILON);
    let sy = out_h as f32 / size.height().max(f32::EPSILON);
    let _ = scale;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );
    let mut rgba = pixmap.take();
    demultiply_premultiplied_rgba(&mut rgba);
    let image = DecodedImage::new(out_w, out_h, rgba);
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn svg_sniffing_accepts_xml_declarations_and_rejects_other_text() {
        assert!(looks_like_svg(
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"
        ));
        assert!(looks_like_svg(
            b"\xEF\xBB\xBF\n<?xml version=\"1.0\"?>\n<!-- c -->\n<svg width=\"10\" height=\"10\"/>"
        ));
        assert!(looks_like_svg(
            b"<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n<svg/>"
        ));
        assert!(looks_like_svg(b"<SVG viewBox=\"0 0 1 1\"></SVG>"));
        assert!(!looks_like_svg(b"hello, this is not an image"));
        assert!(!looks_like_svg(b"<svgx></svgx>"));
        assert!(!looks_like_svg(b"<html><body></body></html>"));
        assert!(!looks_like_svg(b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_svg(b""));
    }

    #[test]
    fn raster_size_upscales_small_svgs_and_clamps_large_ones() {
        // 200x100 -> longest side 1024, aspect preserved: 1024x512.
        assert_eq!(raster_size(200.0, 100.0).unwrap(), (1024, 512, 5.12));
        // 2000x1000 is already above MIN_BASE_SIDE and stays at intrinsic size.
        assert_eq!(raster_size(2000.0, 1000.0).unwrap(), (2000, 1000, 1.0));
        // 1000x500 is just below MIN_BASE_SIDE: upscaled to 1024x512.
        assert_eq!(raster_size(1000.0, 500.0).unwrap(), (1024, 512, 1.024));
        // 20000x100 is capped to MAX_BASE_SIDE on the longest side.
        let (w, h, _) = raster_size(20_000.0, 100.0).unwrap();
        assert_eq!(w, MAX_BASE_SIDE);
        assert!(h <= 64);
        // Invalid sizes are rejected.
        assert!(raster_size(0.0, 10.0).is_err());
        assert!(raster_size(f32::NAN, 10.0).is_err());
        assert!(raster_size(f32::INFINITY, 10.0).is_err());
    }

    #[test]
    fn demultiply_round_trips_premultiplied_alpha() {
        let mut pixels = [128, 64, 0, 128, 0, 0, 0, 0, 255, 255, 255, 255, 1, 0, 0, 1];
        demultiply_premultiplied_rgba(&mut pixels);
        assert_eq!(&pixels[0..4], &[255, 128, 0, 128]);
        assert_eq!(&pixels[4..8], &[0, 0, 0, 0]);
        assert_eq!(&pixels[8..12], &[255, 255, 255, 255]);
        assert_eq!(&pixels[12..16], &[255, 0, 0, 1]);
    }

    #[test]
    fn simple_svg_renders_to_rgba_with_expected_colours_and_alpha() {
        // 200x100 viewBox: red left half, transparent right half with a blue
        // square. The raster is upscaled to 1024x512.
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
            <rect x="0" y="0" width="100" height="100" fill="#ff0000"/>
            <rect x="150" y="25" width="50" height="50" fill="#0000ff"/>
        </svg>"##;
        let image = decode_svg_bytes(svg, None).expect("svg renders");
        assert_eq!((image.width, image.height), (1024, 512));
        // Left half opaque red.
        let red = image.pixel(100, 256).unwrap();
        assert_eq!(red[3], 255);
        assert!(red[0] > 240 && red[1] < 10 && red[2] < 10, "red: {red:?}");
        // Middle area transparent (checkerboard shows through).
        let clear = image.pixel(700, 256).unwrap();
        assert_eq!(clear[3], 0);
        // Blue square at the right.
        let blue = image.pixel(900, 256).unwrap();
        assert_eq!(blue[3], 255);
        assert!(blue[2] > 240 && blue[0] < 10, "blue: {blue:?}");
        assert!(
            !image.opaque,
            "transparent areas must clear the opaque flag"
        );
    }

    #[test]
    fn half_transparent_shape_is_demultiplied_to_straight_alpha() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <rect x="0" y="0" width="64" height="64" fill="#ff0000" fill-opacity="0.5"/>
        </svg>"##;
        let image = decode_svg_bytes(svg, None).expect("svg renders");
        let pixel = image.pixel(32, 32).unwrap();
        assert!((pixel[3] as i32 - 128).abs() <= 2, "alpha: {}", pixel[3]);
        // Straight alpha: the red channel must be ~255, not ~128.
        assert!(
            pixel[0] >= 250,
            "red must be straight (not premultiplied): {pixel:?}"
        );
    }

    #[test]
    fn invalid_svg_is_reported_as_an_image_error() {
        let err = decode_svg_bytes(b"<svg><not-closed", None).expect_err("must fail");
        assert!(matches!(err, DecodeError::Image { .. }), "{err:?}");
    }
}
