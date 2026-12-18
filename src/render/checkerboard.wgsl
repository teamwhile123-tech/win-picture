// WinPic image canvas shader.
//
// The image is drawn as a single fullscreen triangle. For each physical pixel
// we reconstruct the image coordinate from the Camera2D uniformly, discard
// fragments outside the image, and sample the texture:
//   * zoom == 1.0  -> textureLoad on the exact pixel (1 image px == 1 physical px)
//   * zoom >= 2.0  -> nearest-neighbour magnification (crisp pixels)
//   * otherwise    -> trilinear mipmapped minification / bilinear magnification
//
// A procedural checkerboard is composited behind transparent pixels. Cell size
// is expressed in physical screen pixels, so it never scales with the camera.

struct ImageUniforms {
    center: vec2<f32>,
    zoom: f32,
    checker_size: f32,
    image_size: vec2<f32>,
    viewport_size: vec2<f32>,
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
    let image_pos = (frag_px - screen_center) / uniforms.zoom + uniforms.center;

    if (image_pos.x < 0.0 || image_pos.y < 0.0
        || image_pos.x >= uniforms.image_size.x || image_pos.y >= uniforms.image_size.y) {
        discard;
    }

    let uv = image_pos / uniforms.image_size;
    var sampled: vec4<f32>;

    if (abs(uniforms.zoom - 1.0) < 0.0001) {
        // Exact 1:1 view: pick the texel under the physical pixel instead of
        // filtering, so 100% never blurs regardless of fractional pan offsets.
        let pixel = vec2<i32>(floor(image_pos));
        sampled = textureLoad(image_texture, pixel, 0);
    } else if (uniforms.zoom >= 2.0) {
        // Enlarged view: nearest-neighbour keeps hard pixel edges.
        sampled = textureSampleLevel(image_texture, nearest_sampler, uv, 0.0);
    } else {
        // Normal view: hardware trilinear filtering across the mip chain.
        let lod = max(0.0, -log2(max(uniforms.zoom, 0.000001)));
        sampled = textureSampleLevel(image_texture, linear_sampler, uv, lod);
    }

    // Checkerboard in fixed physical pixels.
    let cell = floor(frag_px / uniforms.checker_size);
    let parity = (i32(cell.x) + i32(cell.y)) % 2;
    let checker_dark = vec3<f32>(0.156, 0.156, 0.172);
    let checker_light = vec3<f32>(0.211, 0.211, 0.231);
    let checker = select(checker_dark, checker_light, parity == 1);

    // Pixels are stored in sRGB-encoded RGBA8 and the surface is non-sRGB, so
    // no gamma conversion is needed here.
    let rgb = mix(checker, sampled.rgb, sampled.a);
    return vec4<f32>(rgb, 1.0);
}
