// WinPic image canvas shader (M5b: Tile Pyramid aware).
//
// The image is drawn as a fullscreen triangle. For each physical pixel we
// reconstruct the image coordinate from the Camera2D uniform, discard
// fragments outside the image, then sample the bound texture:
//   * zoom == 1.0  -> textureLoad on the exact pixel (1 image px == 1 physical px)
//   * zoom >= 2.0  -> nearest-neighbour magnification (crisp pixels)
//   * otherwise    -> trilinear mipmapped minification / bilinear magnification
//
// The bound texture is either the whole image (normal path, `tile_origin = 0`,
// `tile_size = source_size`) or one tile / the downscaled base level of an
// oversized image. `tile_origin`/`tile_size` are in source pixels; fragments
// outside the tile are discarded, so tiles of one image can be drawn with the
// same fullscreen pipeline and only the tiles intersecting the viewport need
// to be drawn. `texel_scale` is texture texels per source pixel per axis
// ((1, 1) for the single texture and full-resolution tiles, `preview_texels /
// source_size` components < 1 for the staged preview).
//
// A procedural checkerboard is composited behind transparent pixels. Cell size
// is expressed in physical screen pixels, so it never scales with the camera.
//
// M3: the uniform carries a display transform (rotation by quarter turns plus
// optional horizontal mirror). The fragment shader converts the display-space
// position into source texels, so R/L/H/V never copy or re-upload pixels.

struct ImageUniforms {
    center: vec2<f32>,
    zoom: f32,
    checker_size: f32,
    display_size: vec2<f32>,
    viewport_size: vec2<f32>,
    // x = clockwise quarter turns (0..3), y = horizontal mirror (0 or 1).
    // Canonical form: display = flip_h(rot_cw^rotation(source)).
    transform: vec4<f32>,
    // Source image size in pixels (untransformed).
    source_size: vec2<f32>,
    // Region of the source image covered by the bound texture.
    tile_origin: vec2<f32>,
    tile_size: vec2<f32>,
    // Size of the bound texture in texels.
    tile_texels: vec2<f32>,
    // Texture texels per source pixel (1.0 for full-resolution tiles).
    texel_scale: vec2<f32>,
    apron: vec2<f32>,
};

@group(0) @binding(0) var image_texture: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var nearest_sampler: sampler;
@group(0) @binding(3) var<uniform> uniforms: ImageUniforms;

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let p = positions[vertex_index];
    var out: VertexOutput;
    out.position = vec4<f32>(p, 0.0, 1.0);
    // Texture space starts at the top-left corner (v = 0 is the first row).
    out.uv = vec2<f32>((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return out;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let frag_px = in.uv * uniforms.viewport_size;
    let screen_center = uniforms.viewport_size * 0.5;
    let display_pos = (frag_px - screen_center) / uniforms.zoom + uniforms.center;

    if (display_pos.x < 0.0 || display_pos.y < 0.0
        || display_pos.x >= uniforms.display_size.x || display_pos.y >= uniforms.display_size.y) {
        discard;
    }

    // Display-space normalized position.
    let d = display_pos / uniforms.display_size;
    let vd = d.y;
    var ud = d.x;
    // Undo the horizontal mirror first (it was applied last).
    if (uniforms.transform.y > 0.5) {
        ud = 1.0 - ud;
    }
    // Undo the clockwise rotation to get source-normalized coordinates.
    let rot = i32(uniforms.transform.x + 0.5) & 3;
    var us: f32;
    var vs: f32;
    if (rot == 0) {
        us = ud;
        vs = vd;
    } else if (rot == 1) {
        us = vd;
        vs = 1.0 - ud;
    } else if (rot == 2) {
        us = 1.0 - ud;
        vs = 1.0 - vd;
    } else {
        us = 1.0 - vd;
        vs = ud;
    }
    // Source pixel coordinate (top-left origin).
    let source_px = vec2<f32>(us, vs) * uniforms.source_size;
    // Only the core part of the image covered by the bound texture is drawn.
    // `tile_origin` is the texture's top-left in source pixels (core origin
    // minus the 1 px apron border, when present), so the core occupies
    // [apron, apron + tile_size) in texture-local coordinates. The apron
    // texels exist so mip/filter footprints near tile borders sample the
    // true neighbouring pixels instead of clamped edge texels (no seams).
    let local = source_px - uniforms.tile_origin;
    if (local.x < uniforms.apron.x || local.y < uniforms.apron.y
        || local.x >= uniforms.apron.x + uniforms.tile_size.x
        || local.y >= uniforms.apron.y + uniforms.tile_size.y) {
        discard;
    }
    let local_uv = local * uniforms.texel_scale / uniforms.tile_texels;
    var sampled: vec4<f32>;

    if (abs(uniforms.zoom - 1.0) < 0.0001) {
        // Exact 1:1 view: pick the texel under the physical pixel instead of
        // filtering, so 100% never blurs regardless of fractional pan offsets.
        let texel = vec2<i32>(floor(local * uniforms.texel_scale));
        let max_texel = vec2<i32>(
            max(i32(uniforms.tile_texels.x) - 1, 0),
            max(i32(uniforms.tile_texels.y) - 1, 0),
        );
        sampled = textureLoad(image_texture, clamp(texel, vec2<i32>(0, 0), max_texel), 0);
    } else if (uniforms.zoom >= 2.0) {
        // Enlarged view: nearest-neighbour keeps hard pixel edges.
        sampled = textureSampleLevel(image_texture, nearest_sampler, local_uv, 0.0);
    } else {
        // Normal view: hardware trilinear filtering across the mip chain.
        // `zoom * texel_scale` is screen pixels per texture texel; with a
        // per-axis scale (staged preview) the smaller component gives the
        // larger (safer, anti-aliased) lod.
        let scale = min(uniforms.texel_scale.x, uniforms.texel_scale.y);
        let lod = max(0.0, -log2(max(uniforms.zoom * scale, 0.000001)));
        sampled = textureSampleLevel(image_texture, linear_sampler, local_uv, lod);
    }

    // Checkerboard in fixed physical pixels.
    let cell = floor(frag_px / uniforms.checker_size);
    let parity = (i32(cell.x) + i32(cell.y)) % 2;
    let checker_dark = vec3<f32>(0.156, 0.156, 0.172);
    let checker_light = vec3<f32>(0.211, 0.211, 0.231);
    let checker = select(checker_dark, checker_light, parity == 1);

    // Pixels are stored in sRGB-encoded RGBA8 and the surface is non-sRGB, so
    // no gamma conversion is needed here. The texture holds premultiplied
    // alpha (M4) so mip levels do not bleed black from transparent texels:
    // composite as `rgb + checker * (1 - a)`.
    let rgb = sampled.rgb + checker * (1.0 - sampled.a);
    return vec4<f32>(rgb, 1.0);
}
