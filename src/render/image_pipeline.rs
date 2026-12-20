//! GPU image upload, mip-chain generation and shader draw pipeline.
//!
//! The canvas is rendered by a fullscreen triangle whose fragment shader maps
//! physical screen pixels through the Camera2D uniform. The same render pass is
//! later used by egui, so the picture is drawn first and HUD/placeholder layers
//! are composited on top.
//!
//! M3 view transforms (rotate by quarter turns, horizontal mirror) are applied
//! in the shader: the uniform carries the display transform and the fragment
//! shader converts the display-space position into source texels. No pixel
//! data is copied or re-uploaded when the transform changes.

use std::fmt;
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};

use std::borrow::Cow;

use crate::camera::{Camera2D, Point};
use crate::decoder::{DecodedImage, PixelStorage};

/// Checkerboard cell edge length in physical screen pixels.
pub const CHECKER_CELL_SIZE_PX: f32 = 8.0;

/// Base texture format. Pixels are uploaded as sRGB-encoded, **premultiplied**
/// RGBA8 and sampled as normalized values; the swapchain is non-sRGB, so no
/// conversion is done. Premultiplying before the GPU mip chain averages the
/// colour of transparent texels correctly (straight alpha would bleed black
/// into the edges of transparent icons when minified). The main shader
/// composites `sampled.rgb + checker * (1 - sampled.a)`.
pub const IMAGE_TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Premultiplies straight RGBA8 pixels in place. Fully opaque images are left
/// byte-identical; transparent pixels get `rgb * a / 255` so linear filtering
/// and mip generation never pull in undefined colour from invisible texels.
pub fn premultiply_rgba(rgba: &mut [u8]) {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha == 255 {
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageUploadError {
    EmptyImage,
    DimensionOverflow { width: u32, height: u32 },
    BufferSizeMismatch { expected: usize, actual: usize },
}

impl fmt::Display for ImageUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyImage => write!(f, "image has zero width or height"),
            Self::DimensionOverflow { width, height } => {
                write!(
                    f,
                    "image dimensions {width}x{height} overflow the RGBA buffer size"
                )
            }
            Self::BufferSizeMismatch { expected, actual } => write!(
                f,
                "RGBA buffer length mismatch: expected {expected} bytes, got {actual}"
            ),
        }
    }
}

impl std::error::Error for ImageUploadError {}

/// Edge length of one GPU tile (source pixels). 2048 x 2048 RGBA8 is 16 MiB
/// plus its mip chain; every texture stays well below any DX12 feature level's
/// `max_texture_dimension_2d` (8192 at feature level 11_0).
pub const TILE_SIZE: u32 = 2048;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct ImageUniforms {
    center: [f32; 2],
    zoom: f32,
    checker_size: f32,
    /// Display-space size (source size with width/height swapped for odd
    /// quarter turns). The shader discards fragments outside this rectangle.
    display_size: [f32; 2],
    viewport_size: [f32; 2],
    /// Canonical transform: `display = flip_h(rot_cw^rotation(source))`.
    /// `[rotation & 3, flip_h as 0/1, 0, 0]`.
    transform: [f32; 4],
    /// Source image size in pixels (untransformed).
    source_size: [f32; 2],
    /// Region of the source image covered by the bound texture.
    tile_origin: [f32; 2],
    tile_size: [f32; 2],
    /// Size of the bound texture in texels.
    tile_texels: [f32; 2],
    /// Texture texels per source pixel, per axis (`[1.0, 1.0]` for
    /// full-resolution tiles; `preview_texels / source_size` for the staged
    /// preview, whose axes can round differently under `div_ceil`).
    texel_scale: [f32; 2],
    /// Apron (overlap border) width in source pixels on the left/top of the
    /// core tile, included in the texture before the core region:
    /// `tile_origin` is the texture origin (core origin minus apron), the
    /// core occupies `[apron, apron + tile_size)` in texture-local coords.
    apron: [f32; 2],
}

const _: () = assert!(std::mem::size_of::<ImageUniforms>() == 96);

/// Number of mip levels for a 2D texture, including the base level.
pub fn mip_count_for(width: u32, height: u32) -> u32 {
    let max_dim = width.max(height);
    if max_dim == 0 {
        1
    } else {
        32 - max_dim.leading_zeros()
    }
}

/// Snaps the view center for the 1:1 nearest-neighbour path so that pixel
/// centers land safely away from texel boundaries.
///
/// At `zoom == 1` the fragment shader maps each physical screen pixel center to
/// `image_pos = center + (screen - viewport / 2)`. Rounding that to a texel can
/// go either way when it sits exactly on an integer boundary (e.g. a tiny
/// negative f32 error from a pan), dropping or duplicating a column/row. By
/// making `center - viewport / 2` an integer, every pixel center maps to a
/// half-integer `image_pos` regardless of whether the viewport or image size is
/// even or odd, so the nearest lookup is stable.
pub fn snap_center_for_actual_size(
    center: crate::camera::Point,
    viewport: (u32, u32),
) -> crate::camera::Point {
    let half_w = viewport.0 as f64 * 0.5;
    let half_h = viewport.1 as f64 * 0.5;
    crate::camera::Point::new(
        (center.x - half_w).round() + half_w,
        (center.y - half_h).round() + half_h,
    )
}

/// Tolerance used to decide whether the camera is at 1:1 for snapping.
const ACTUAL_SIZE_SNAP_EPSILON: f64 = 1e-4;

/// Splits a `width` x `height` image into tile rectangles `(x, y, w, h)` in
/// source pixels. An image that already fits the GPU texture limit yields one
/// full-image rectangle, so the normal path keeps a single texture and draw.
pub fn tile_grid(width: u32, height: u32) -> Vec<(u32, u32, u32, u32)> {
    let mut tiles = Vec::new();
    let mut y = 0;
    while y < height {
        let tile_h = (height - y).min(TILE_SIZE);
        let mut x = 0;
        while x < width {
            let tile_w = (width - x).min(TILE_SIZE);
            tiles.push((x, y, tile_w, tile_h));
            x += tile_w;
        }
        y += tile_h;
    }
    tiles
}

/// Texture rectangle for a core tile `(x, y, w, h)`: the rectangle expanded
/// by a 1 px apron on every side that has a neighbour inside the image.
/// Returns `(tex_x, tex_y, tex_w, tex_h)` in source pixels; the apron offsets
/// are `(x - tex_x, y - tex_y)`. Edge tiles have no apron on the image border.
pub fn tile_texel_rect(
    image_w: u32,
    image_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> (u32, u32, u32, u32) {
    let left = u32::from(x > 0);
    let top = u32::from(y > 0);
    let right = u32::from(x + w < image_w);
    let bottom = u32::from(y + h < image_h);
    (x - left, y - top, w + left + right, h + top + bottom)
}

/// Copies the source rectangle `(tx, ty, tw, th)` out of `image` as RGBA8,
/// premultiplying when the image has transparency.
fn rect_pixels<'a>(image: &'a DecodedImage, x: u32, y: u32, w: u32, h: u32) -> Cow<'a, [u8]> {
    match &image.storage {
        PixelStorage::Rgba(bytes) => {
            let full = x == 0 && y == 0 && w == image.width && h == image.height;
            if full && image.opaque {
                return Cow::Borrowed(bytes);
            }
            let row_bytes = w as usize * 4;
            let mut pixels = Vec::with_capacity(row_bytes * h as usize);
            for row in y..y + h {
                let start = (row as usize * image.width as usize + x as usize) * 4;
                pixels.extend_from_slice(&bytes[start..start + row_bytes]);
            }
            if !image.opaque {
                premultiply_rgba(&mut pixels);
            }
            Cow::Owned(pixels)
        }
        PixelStorage::Rgb(bytes) => {
            // Expand this tile only (at most ~16 MiB); alpha is implicit 255
            // and opaque images need no premultiplication.
            let mut pixels = Vec::with_capacity(w as usize * h as usize * 4);
            let src_row = w as usize * 3;
            for row in y..y + h {
                let start = (row as usize * image.width as usize + x as usize) * 3;
                for pixel in bytes[start..start + src_row].as_chunks::<3>().0 {
                    pixels.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                }
            }
            Cow::Owned(pixels)
        }
    }
}

/// Copies the core tile rectangle `(x, y, w, h)` out of `image` as RGBA8.
#[cfg(test)]
fn tile_pixels<'a>(image: &'a DecodedImage, x: u32, y: u32, w: u32, h: u32) -> Cow<'a, [u8]> {
    rect_pixels(image, x, y, w, h)
}

/// Copies the *texture* rectangle for a core tile (core plus its 1 px apron)
/// as RGBA8. Returns the pixels and the apron offset `(left, top)` in source
/// pixels (the core starts at that offset inside the texture).
fn tile_texture_pixels(
    image: &DecodedImage,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> (std::borrow::Cow<'_, [u8]>, u32, u32, u32, u32) {
    let (tx, ty, tw, th) = tile_texel_rect(image.width, image.height, x, y, w, h);
    let pixels = rect_pixels(image, tx, ty, tw, th);
    (pixels, x - tx, y - ty, tw, th)
}

/// Downscale factor (a power of two) for the staged-upload preview: the
/// largest factor whose preview still fits one `TILE_SIZE` texture.
pub fn preview_factor(width: u32, height: u32) -> u32 {
    let mut factor = 1u32;
    while factor < 512
        && (width.div_ceil(factor) > TILE_SIZE || height.div_ceil(factor) > TILE_SIZE)
    {
        factor *= 2;
    }
    factor
}

/// Per-axis texels-per-source-pixel scale of a staged preview texture.
/// The preview dimensions come from `div_ceil` per axis, so the axes round
/// differently (e.g. 2049x3 at factor 2 is 1025x2); a single scalar scale
/// would stretch or crop the axis that rounded the other way.
fn preview_texel_scale(preview_texels: (u32, u32), source: (u32, u32)) -> [f32; 2] {
    [
        preview_texels.0 as f32 / source.0.max(1) as f32,
        preview_texels.1 as f32 / source.1.max(1) as f32,
    ]
}

/// Point-sampled preview pixels (block centers) as premultiplied RGBA8, at
/// `preview_factor` reduction. Only used for the first presented frame(s) of
/// a tiled image while the full tiles stream in.
fn decimate_preview(image: &DecodedImage, factor: u32) -> (Vec<u8>, u32, u32) {
    let factor = factor.max(1);
    let out_w = image.width.div_ceil(factor);
    let out_h = image.height.div_ceil(factor);
    let mut pixels = Vec::with_capacity(out_w as usize * out_h as usize * 4);
    for oy in 0..out_h {
        let sy = (oy * factor + factor / 2).min(image.height.saturating_sub(1));
        for ox in 0..out_w {
            let sx = (ox * factor + factor / 2).min(image.width.saturating_sub(1));
            let mut px = image.pixel(sx, sy).unwrap_or([0, 0, 0, 255]);
            if !image.opaque {
                let alpha = u32::from(px[3]);
                if alpha < 255 {
                    for channel in &mut px[..3] {
                        *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
                    }
                }
            }
            pixels.extend_from_slice(&px);
        }
    }
    (pixels, out_w, out_h)
}

/// One GPU texture: either the whole image (normal path) or one tile of an
/// oversized image.
struct GpuTile {
    /// Core tile origin in source pixels (excludes the apron).
    origin: (u32, u32),
    /// Core tile size in source pixels (excludes the apron).
    size: (u32, u32),
    /// Apron included before the core, in source pixels (left, top).
    apron: (u32, u32),
    /// Texture dimensions in texels (core plus apron; preview-sized for the
    /// staged preview tile).
    texels: (u32, u32),
    /// False while a staged upload has created the texture but not yet
    /// written its pixels (see `ImagePipeline::upload_pending_tiles`).
    uploaded: bool,
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
}

/// A decoded image that lives on the GPU, split into one or more textures.
///
/// Images within `max_texture_dimension_2d` are one texture covering the whole
/// image (unchanged M1–M5a behaviour). Larger images are split into
/// [`TILE_SIZE`] tiles; the shader draws each tile over its own source region
/// and the renderer only draws tiles intersecting the viewport.
pub struct GpuImage {
    width: u32,
    height: u32,
    tiles: Vec<GpuTile>,
    /// Downscaled whole-image preview shown while `tiles` are still being
    /// uploaded (staged path). Dropped once every tile is uploaded.
    preview: Option<GpuTile>,
}

impl GpuImage {
    /// Source width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Source height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Number of GPU textures backing this image (1 for normal images).
    #[allow(dead_code)] // Diagnostics and tests.
    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }

    /// True while a staged upload still has tiles without pixel data.
    pub fn has_pending_tiles(&self) -> bool {
        self.tiles.iter().any(|tile| !tile.uploaded)
    }
}

/// Owns the pipelines, layouts and samplers needed to upload and draw images.
pub struct ImagePipeline {
    pipeline: wgpu::RenderPipeline,
    mip_pipeline: wgpu::RenderPipeline,
    main_layout: wgpu::BindGroupLayout,
    mip_layout: wgpu::BindGroupLayout,
    linear_sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    max_texture_dimension_2d: u32,
}

impl ImagePipeline {
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        // (constructor unchanged: layouts, samplers, shaders, pipelines)
        let main_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("winpic_image_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let mip_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("winpic_mip_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("winpic_linear_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            lod_min_clamp: 0.0,
            lod_max_clamp: 32.0,
            ..Default::default()
        });

        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("winpic_nearest_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            lod_min_clamp: 0.0,
            lod_max_clamp: 0.0,
            ..Default::default()
        });

        let image_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("winpic_checkerboard_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("checkerboard.wgsl").into()),
        });
        let mip_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("winpic_mipmap_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("mipmap.wgsl").into()),
        });

        let main_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("winpic_image_pipeline_layout"),
            bind_group_layouts: &[Some(&main_layout)],
            immediate_size: 0,
        });
        let mip_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("winpic_mip_pipeline_layout"),
            bind_group_layouts: &[Some(&mip_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("winpic_image_pipeline"),
            layout: Some(&main_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &image_shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &image_shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let mip_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("winpic_mip_pipeline"),
            layout: Some(&mip_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &mip_shader,
                entry_point: Some("vs_blit"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &mip_shader,
                entry_point: Some("fs_blit"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: IMAGE_TEXTURE_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Self {
            pipeline,
            mip_pipeline,
            main_layout,
            mip_layout,
            linear_sampler,
            nearest_sampler,
            max_texture_dimension_2d: device.limits().max_texture_dimension_2d,
        }
    }

    /// Largest tile edge that fits this device's texture limit (a 2048 tile
    /// always fits a DX12 device, but the limit is checked defensively).
    fn tile_size(&self) -> u32 {
        TILE_SIZE.min(self.max_texture_dimension_2d).max(1)
    }

    /// Creates one texture (with its mip chain), bind group and uniform
    /// buffer, without writing any pixels yet (see `write_tile_data`).
    #[allow(clippy::too_many_arguments)]
    fn create_tile(
        &self,
        device: &wgpu::Device,
        origin: (u32, u32),
        size: (u32, u32),
        apron: (u32, u32),
        texels: (u32, u32),
    ) -> GpuTile {
        let (width, height) = texels;
        let mip_count = mip_count_for(width, height);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("winpic_image_texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: mip_count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: IMAGE_TEXTURE_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("winpic_image_uniform_buffer"),
            size: std::mem::size_of::<ImageUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("winpic_image_bind_group"),
            layout: &self.main_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: uniform_buffer.as_entire_binding(),
                },
            ],
        });
        GpuTile {
            origin,
            size,
            apron,
            texels,
            uploaded: false,
            texture,
            bind_group,
            uniform_buffer,
        }
    }

    /// Validates dimensions and storage length of a decoded image.
    fn validate_storage(image: &DecodedImage) -> Result<(u32, u32), ImageUploadError> {
        let (width, height) = (image.width, image.height);
        if width == 0 || height == 0 {
            return Err(ImageUploadError::EmptyImage);
        }
        let texels = width as u64 * height as u64;
        let _ = texels
            .checked_mul(4)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(ImageUploadError::DimensionOverflow { width, height })?;
        let expected_storage = (texels * image.channels() as u64) as usize;
        if image.storage_len() as usize != expected_storage {
            return Err(ImageUploadError::BufferSizeMismatch {
                expected: expected_storage,
                actual: image.storage_len() as usize,
            });
        }
        Ok((width, height))
    }

    /// Writes RGBA `pixels` (texel-sized) into `tile`, marks it uploaded and
    /// queues its mip chain into `mip_jobs` for one batched submit.
    fn write_tile_data(
        tile: &mut GpuTile,
        queue: &wgpu::Queue,
        pixels: &[u8],
        mip_jobs: &mut Vec<(wgpu::Texture, u32)>,
    ) {
        write_tile(queue, &tile.texture, pixels, tile.texels.0, tile.texels.1);
        tile.uploaded = true;
        let mip_count = mip_count_for(tile.texels.0, tile.texels.1);
        if mip_count > 1 {
            mip_jobs.push((tile.texture.clone(), mip_count));
        }
    }

    /// Uploads the decoded pixels, builds the mip chain on the GPU and
    /// returns the resources needed to draw the image.
    ///
    /// Images within the GPU texture limit become a single texture (the M1–M5a
    /// path). Oversized images are split into [`TILE_SIZE`] tiles; the caller
    /// does not need to care, the shader draws each tile over its own region.
    pub fn upload(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image: &DecodedImage,
    ) -> Result<GpuImage, ImageUploadError> {
        let (width, height) = Self::validate_storage(image)?;
        let tile_size = self.tile_size();
        let rects = if tile_size == TILE_SIZE {
            tile_grid(width, height)
        } else {
            tile_rects(width, height, tile_size)
        };
        let trace_on = crate::trace::enabled();
        let started = Instant::now();
        let mut copy_time = Duration::ZERO;
        let mut write_time = Duration::ZERO;
        let mut mip_jobs: Vec<(wgpu::Texture, u32)> = Vec::new();
        let mut tiles = Vec::with_capacity(rects.len());
        for (x, y, w, h) in rects {
            let t = Instant::now();
            let (pixels, ax, ay, tw, th) = tile_texture_pixels(image, x, y, w, h);
            copy_time += t.elapsed();
            let mut tile = self.create_tile(device, (x, y), (w, h), (ax, ay), (tw, th));
            let t = Instant::now();
            Self::write_tile_data(&mut tile, queue, &pixels, &mut mip_jobs);
            write_time += t.elapsed();
            tiles.push(tile);
        }
        // One encoder + one submit for every tile's mip chain (previously
        // one submit per tile: 35 submits for a 14256x9504 image).
        let t = Instant::now();
        self.generate_mipmaps_batch(device, queue, &mip_jobs);
        let mip_time = t.elapsed();
        if trace_on {
            crate::trace::log(format!(
                "upload breakdown: {width}x{height} ({} tile(s)): copy/expand {:.1} ms, write_texture {:.1} ms, mipmaps [{}, 1 submit] {:.1} ms, total {:.1} ms",
                tiles.len(),
                copy_time.as_secs_f64() * 1000.0,
                write_time.as_secs_f64() * 1000.0,
                mip_jobs.len(),
                mip_time.as_secs_f64() * 1000.0,
                started.elapsed().as_secs_f64() * 1000.0,
            ));
        }
        Ok(GpuImage {
            width,
            height,
            tiles,
            preview: None,
        })
    }

    /// Re-uploads pixels for an animation frame with the same dimensions as
    /// `image`, reusing the existing textures, bind groups and uniform buffers
    /// (tile by tile for oversized images).
    ///
    /// Returns an error when the dimensions or buffer length do not match the
    /// existing GPU image, so callers can fall back to a full [`upload`].
    pub fn update(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image: &mut GpuImage,
        frame: &DecodedImage,
    ) -> Result<(), ImageUploadError> {
        if frame.width != image.width || frame.height != image.height {
            return Err(ImageUploadError::BufferSizeMismatch {
                expected: image.width as usize * image.height as usize * 4,
                actual: frame.storage_len() as usize,
            });
        }
        let width = frame.width;
        let height = frame.height;
        let expected_storage = width as u64 * height as u64 * frame.channels() as u64;
        if frame.storage_len() != expected_storage {
            return Err(ImageUploadError::BufferSizeMismatch {
                expected: expected_storage as usize,
                actual: frame.storage_len() as usize,
            });
        }
        let mut mip_jobs: Vec<(wgpu::Texture, u32)> = Vec::new();
        for tile in &mut image.tiles {
            let (x, y) = tile.origin;
            let (w, h) = tile.size;
            let (pixels, _, _, _, _) = tile_texture_pixels(frame, x, y, w, h);
            Self::write_tile_data(tile, queue, &pixels, &mut mip_jobs);
        }
        self.generate_mipmaps_batch(device, queue, &mip_jobs);
        // Every tile now holds the new frame at full resolution, so a
        // staged-upload preview (if any) is obsolete: drop it instead of
        // keeping it allocated and drawn underneath forever. (Previously
        // the preview was even re-uploaded here before being kept.)
        image.preview = None;
        Ok(())
    }

    /// Staged upload for tiled images: creates all tile textures empty plus
    /// one downscaled whole-image preview (uploaded immediately, with its
    /// mip chain), so the first frame can be presented in a few ms instead
    /// of after uploading every full-resolution tile. Call
    /// [`upload_pending_tiles`](Self::upload_pending_tiles) on subsequent
    /// frames to stream the full tiles in; the preview is drawn underneath
    /// until then. Returns a single-tile image unchanged via [`upload`] when
    /// the image fits one tile.
    pub fn upload_auto(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        image: &DecodedImage,
    ) -> Result<GpuImage, ImageUploadError> {
        let (width, height) = Self::validate_storage(image)?;
        let tile_size = self.tile_size();
        let rects = if tile_size == TILE_SIZE {
            tile_grid(width, height)
        } else {
            tile_rects(width, height, tile_size)
        };
        if rects.len() <= 1 {
            return self.upload(device, queue, image);
        }
        let trace_on = crate::trace::enabled();
        let started = Instant::now();
        let factor = preview_factor(width, height);
        let (preview_pixels, pw, ph) = decimate_preview(image, factor);
        let mut mip_jobs: Vec<(wgpu::Texture, u32)> = Vec::new();
        let mut preview = self.create_tile(device, (0, 0), (width, height), (0, 0), (pw, ph));
        Self::write_tile_data(&mut preview, queue, &preview_pixels, &mut mip_jobs);
        self.generate_mipmaps_batch(device, queue, &mip_jobs);
        let mut tiles = Vec::with_capacity(rects.len());
        for (x, y, w, h) in rects {
            let (tx, ty, tw, th) = tile_texel_rect(width, height, x, y, w, h);
            tiles.push(self.create_tile(device, (x, y), (w, h), (x - tx, y - ty), (tw, th)));
        }
        if trace_on {
            crate::trace::log(format!(
                "staged upload: {width}x{height} preview {pw}x{ph} (factor {factor}) in {:.1} ms; {} full tiles pending",
                started.elapsed().as_secs_f64() * 1000.0,
                tiles.len()
            ));
        }
        Ok(GpuImage {
            width,
            height,
            tiles,
            preview: Some(preview),
        })
    }

    /// Uploads pending staged tiles from `source` until `budget` elapses
    /// (always at least one tile), prioritising tiles intersecting the
    /// viewport. The mip chains of the uploaded tiles are built with one
    /// batched submit. Returns true when every tile is uploaded (the preview
    /// is then dropped). Frame budget keeps the UI thread responsive while
    /// the preview stays on screen underneath.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_pending_tiles(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &DecodedImage,
        image: &mut GpuImage,
        camera: Option<&Camera2D>,
        viewport: (u32, u32),
        budget: Duration,
    ) -> bool {
        if source.width != image.width || source.height != image.height {
            return !image.has_pending_tiles();
        }
        let trace_on = crate::trace::enabled();
        let started = Instant::now();
        let mut order: Vec<usize> = image
            .tiles
            .iter()
            .enumerate()
            .filter(|(_, tile)| !tile.uploaded)
            .map(|(index, _)| index)
            .collect();
        if let Some(camera) = camera {
            // Visible tiles first; stable sort keeps grid order within groups.
            order.sort_by_key(|&index| {
                !tile_intersects_viewport(&image.tiles[index], camera, viewport)
            });
        }
        let pending_total = order.len();
        let mut mip_jobs: Vec<(wgpu::Texture, u32)> = Vec::new();
        let mut uploaded_now = 0usize;
        for index in order {
            let tile = &mut image.tiles[index];
            let (x, y) = tile.origin;
            let (w, h) = tile.size;
            let (pixels, _, _, _, _) = tile_texture_pixels(source, x, y, w, h);
            Self::write_tile_data(tile, queue, &pixels, &mut mip_jobs);
            uploaded_now += 1;
            if started.elapsed() >= budget {
                break;
            }
        }
        let t = Instant::now();
        self.generate_mipmaps_batch(device, queue, &mip_jobs);
        let complete = !image.has_pending_tiles();
        if complete {
            image.preview = None;
        }
        if trace_on && uploaded_now > 0 {
            crate::trace::log(format!(
                "staged upload chunk: {uploaded_now}/{pending_total} tiles, mipmaps {:.1} ms, chunk total {:.1} ms, remaining {}",
                t.elapsed().as_secs_f64() * 1000.0,
                started.elapsed().as_secs_f64() * 1000.0,
                image.tiles.iter().filter(|tile| !tile.uploaded).count()
            ));
        }
        complete
    }

    /// Builds the mip chains of many textures with one linear blit pass per
    /// level per texture, all recorded into a **single** command encoder and
    /// submitted once. (Previously every tile submitted separately.)
    fn generate_mipmaps_batch(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        jobs: &[(wgpu::Texture, u32)],
    ) {
        if jobs.is_empty() {
            return;
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("winpic_mipmap_encoder"),
        });
        for (texture, mip_count) in jobs {
            for level in 1..*mip_count {
                let source_view = texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("winpic_mip_source_view"),
                    base_mip_level: level - 1,
                    mip_level_count: Some(1),
                    ..Default::default()
                });
                let target_view = texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("winpic_mip_target_view"),
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    ..Default::default()
                });
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("winpic_mip_bind_group"),
                    layout: &self.mip_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&source_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                        },
                    ],
                });
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("winpic_mipmap_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.mip_pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        queue.submit(Some(encoder.finish()));
    }

    /// Writes the Camera2D snapshot for every tile of the next draw call.
    pub fn update_uniforms(
        &self,
        queue: &wgpu::Queue,
        image: &GpuImage,
        camera: &Camera2D,
        viewport: (u32, u32),
    ) {
        let center = if (camera.zoom() - 1.0).abs() < ACTUAL_SIZE_SNAP_EPSILON {
            snap_center_for_actual_size(camera.center(), viewport)
        } else {
            camera.center()
        };
        let (source_w, source_h) = camera.image_size();
        let display = camera.display_size();
        let rotation = camera.transform().rotation();
        let flipped = if camera.transform().flipped() {
            1.0
        } else {
            0.0
        };
        // Only tiles that will actually be drawn need fresh uniforms (M5b
        // review P3): a 32768 x 32768 image is 256 tiles, and at high zoom
        // most of them are outside the viewport. `draw` uses the very same
        // culling predicate, so a skipped tile is never sampled with stale
        // values. Not-yet-uploaded staged tiles are skipped too (the
        // preview tile underneath is drawn instead).
        let make_uniforms = |tile: &GpuTile, texel_scale: [f32; 2]| ImageUniforms {
            center: [center.x as f32, center.y as f32],
            zoom: camera.zoom() as f32,
            checker_size: CHECKER_CELL_SIZE_PX,
            display_size: [display.0 as f32, display.1 as f32],
            viewport_size: [viewport.0 as f32, viewport.1 as f32],
            transform: [rotation as f32, flipped, 0.0, 0.0],
            source_size: [source_w as f32, source_h as f32],
            tile_origin: [
                tile.origin.0.saturating_sub(tile.apron.0) as f32,
                tile.origin.1.saturating_sub(tile.apron.1) as f32,
            ],
            tile_size: [tile.size.0 as f32, tile.size.1 as f32],
            tile_texels: [tile.texels.0 as f32, tile.texels.1 as f32],
            texel_scale,
            apron: [tile.apron.0 as f32, tile.apron.1 as f32],
        };
        if let Some(preview) = &image.preview {
            let scale = preview_texel_scale(preview.texels, (source_w, source_h));
            let uniforms = make_uniforms(preview, scale);
            queue.write_buffer(&preview.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        }
        let tiled = image.tiles.len() > 1;
        for tile in &image.tiles {
            if !tile.uploaded {
                continue;
            }
            if tiled && !tile_intersects_viewport(tile, camera, viewport) {
                continue;
            }
            let uniforms = make_uniforms(tile, [1.0, 1.0]);
            queue.write_buffer(&tile.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
        }
    }

    /// Records the image draw into an existing render pass. For tiled images
    /// only tiles whose screen-space bounds intersect the viewport are drawn.
    pub fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'static>,
        image: &GpuImage,
        camera: &Camera2D,
        viewport: (u32, u32),
    ) {
        pass.set_pipeline(&self.pipeline);
        // Staged preview first (whole image, downscaled), then the
        // full-resolution tiles that have been uploaded so far on top.
        if let Some(preview) = &image.preview {
            pass.set_bind_group(0, &preview.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        let tiled = image.tiles.len() > 1;
        for tile in &image.tiles {
            if !tile.uploaded {
                continue;
            }
            if tiled && !tile_intersects_viewport(tile, camera, viewport) {
                continue;
            }
            pass.set_bind_group(0, &tile.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Splits an image into tiles of at most `tile_size` edge length.
fn tile_rects(width: u32, height: u32, tile_size: u32) -> Vec<(u32, u32, u32, u32)> {
    let tile_size = tile_size.max(1);
    let mut tiles = Vec::new();
    let mut y = 0;
    while y < height {
        let tile_h = (height - y).min(tile_size);
        let mut x = 0;
        while x < width {
            let tile_w = (width - x).min(tile_size);
            tiles.push((x, y, tile_w, tile_h));
            x += tile_w;
        }
        y += tile_h;
    }
    tiles
}

/// Uploads `pixels` (tightly packed, `width` x `height` RGBA8) into mip level 0.
fn write_tile(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    pixels: &[u8],
    width: u32,
    height: u32,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * 4),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// True when any part of `tile`'s source rectangle maps onto the viewport.
fn tile_intersects_viewport(tile: &GpuTile, camera: &Camera2D, viewport: (u32, u32)) -> bool {
    let source_size = camera.image_size();
    let transform = camera.transform();
    let (x0, y0) = (tile.origin.0 as f64, tile.origin.1 as f64);
    let (x1, y1) = (x0 + tile.size.0 as f64, y0 + tile.size.1 as f64);
    let corners = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)];
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (sx, sy) in corners {
        let display = transform.image_to_display(Point::new(sx, sy), source_size);
        let screen = camera.image_to_screen(display);
        min_x = min_x.min(screen.x);
        max_x = max_x.max(screen.x);
        min_y = min_y.min(screen.y);
        max_y = max_y.max(screen.y);
    }
    max_x > 0.0 && max_y > 0.0 && min_x < viewport.0 as f64 && min_y < viewport.1 as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mip_count_covers_full_chain() {
        assert_eq!(mip_count_for(0, 0), 1);
        assert_eq!(mip_count_for(1, 1), 1);
        assert_eq!(mip_count_for(8, 1), 4);
        assert_eq!(mip_count_for(1, 8), 4);
        assert_eq!(mip_count_for(1024, 512), 11);
        assert_eq!(mip_count_for(7680, 4320), 13);
        assert_eq!(mip_count_for(8192, 8192), 14);
    }

    #[test]
    fn premultiply_rgba_scales_colour_by_alpha() {
        let mut pixels = [
            255u8, 128, 0, 255, 255, 128, 0, 128, 10, 20, 30, 0, 200, 100, 50, 1,
        ];
        premultiply_rgba(&mut pixels);
        // Opaque pixels are untouched.
        assert_eq!(&pixels[0..4], &[255, 128, 0, 255]);
        // Half alpha halves the colour (rounded).
        assert_eq!(&pixels[4..8], &[128, 64, 0, 128]);
        // Fully transparent pixels lose their colour.
        assert_eq!(&pixels[8..12], &[0, 0, 0, 0]);
        // Near-transparent pixels keep a rounded contribution.
        assert_eq!(&pixels[12..16], &[1, 0, 0, 1]);
    }

    #[test]
    fn premultiply_rgba_leaves_opaque_images_byte_identical() {
        let mut original = Vec::new();
        for value in 0..64u8 {
            original.extend_from_slice(&[value, value.wrapping_mul(3), 255 - value, 255]);
        }
        let mut pixels = original.clone();
        premultiply_rgba(&mut pixels);
        assert_eq!(pixels, original);
    }

    #[test]
    fn actual_size_center_snap_puts_pixel_centers_on_half_texels() {
        for viewport in [(1400, 900), (1401, 901), (1400, 901), (1, 1)] {
            for raw in [(10.0, 20.0), (10.3, 20.7), (-3.5, 7.5), (0.0001, -0.0001)] {
                let snapped =
                    snap_center_for_actual_size(crate::camera::Point::new(raw.0, raw.1), viewport);
                // center - viewport/2 is an integer, so every screen pixel
                // center (viewport/2 + k + 0.5) maps to a half-integer image
                // coordinate, never to a texel boundary.
                for axis in [0, 1] {
                    let half = if axis == 0 {
                        viewport.0 as f64 * 0.5
                    } else {
                        viewport.1 as f64 * 0.5
                    };
                    let c = if axis == 0 { snapped.x } else { snapped.y };
                    assert!((c - half).fract().abs() < 1e-9, "{viewport:?} {raw:?}");
                }
                assert!((snapped.x - raw.0).abs() <= 0.5 + 1e-9);
                assert!((snapped.y - raw.1).abs() <= 0.5 + 1e-9);
            }
        }
    }

    #[test]
    fn tile_grid_is_one_full_rect_for_normal_images() {
        assert_eq!(tile_grid(800, 600), vec![(0, 0, 800, 600)]);
        assert_eq!(tile_grid(2048, 2048), vec![(0, 0, 2048, 2048)]);
        assert_eq!(tile_grid(1, 1), vec![(0, 0, 1, 1)]);
    }

    #[test]
    fn tile_grid_splits_oversized_images_without_gaps_or_overlap() {
        // 32768 x 4096: 16 x 2 tiles of 2048.
        let grid = tile_grid(32_768, 4096);
        assert_eq!(grid.len(), 32);
        assert_eq!(grid[0], (0, 0, 2048, 2048));
        assert_eq!(grid[15], (30_720, 0, 2048, 2048));
        assert_eq!(grid[16], (0, 2048, 2048, 2048));
        assert_eq!(grid[31], (30_720, 2048, 2048, 2048));
        // Non-multiple sizes: last row/column are clipped.
        let grid = tile_grid(5000, 3000);
        assert_eq!(
            grid,
            vec![
                (0, 0, 2048, 2048),
                (2048, 0, 2048, 2048),
                (4096, 0, 904, 2048),
                (0, 2048, 2048, 952),
                (2048, 2048, 2048, 952),
                (4096, 2048, 904, 952),
            ]
        );
        // Every source pixel is covered exactly once.
        let mut covered = 0u64;
        for (x, y, w, h) in tile_grid(5000, 3000) {
            assert!(x + w <= 5000 && y + h <= 3000);
            assert!(w <= TILE_SIZE && h <= TILE_SIZE);
            covered += u64::from(w) * u64::from(h);
        }
        assert_eq!(covered, 5000 * 3000);
    }

    #[test]
    fn tile_rects_respects_a_smaller_device_limit() {
        assert_eq!(
            tile_rects(3000, 1000, 1024),
            vec![
                (0, 0, 1024, 1000),
                (1024, 0, 1024, 1000),
                (2048, 0, 952, 1000)
            ]
        );
        // A zero limit is clamped to 1 px rather than looping forever.
        let tiny = tile_rects(2, 2, 0);
        assert_eq!(tiny.len(), 4);
        assert!(tiny.iter().all(|&(_, _, w, h)| w == 1 && h == 1));
    }

    #[test]
    fn tile_pixels_copies_regions_and_premultiplies_only_transparent_images() {
        let mut rgba = Vec::new();
        for y in 0..4u8 {
            for x in 0..6u8 {
                rgba.extend_from_slice(&[
                    x * 10,
                    y * 20,
                    0,
                    if (x + y) % 2 == 0 { 255 } else { 128 },
                ]);
            }
        }
        let image = DecodedImage::new(6, 4, rgba);
        assert!(!image.opaque);
        // Full request of a transparent image must be premultiplied.
        let full = tile_pixels(&image, 0, 0, 6, 4);
        // (0,0) is opaque: [0,0,0,255]; (1,0) is half transparent: [10,0,0] * 128 / 255 = 5.
        assert_eq!(&full[0..4], &[0, 0, 0, 255]);
        assert_eq!(&full[4..8], &[5, 0, 0, 128]);
        // Sub-rectangle: 3x2 at (2, 1).
        let part = tile_pixels(&image, 2, 1, 3, 2);
        assert_eq!(part.len(), 3 * 2 * 4);
        // (2,1) has odd sum -> alpha 128; premultiplied red = 20*128/255 = 10.
        assert_eq!(&part[0..4], &[10, 10, 0, 128]);
        // Opaque image: stored as RGB8, full request expands it back to RGBA8.
        let opaque = DecodedImage::from_rgb(2, 2, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let expanded = tile_pixels(&opaque, 0, 0, 2, 2);
        assert_eq!(
            &*expanded,
            &[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
        // Opaque sub-rect is copied but left unpremultiplied.
        let sub = tile_pixels(&opaque, 1, 0, 1, 2);
        assert_eq!(&*sub, &[4, 5, 6, 255, 10, 11, 12, 255]);
    }

    #[test]
    fn tile_texel_rect_adds_one_pixel_apron_only_towards_neighbours() {
        // Interior tile: apron on all four sides.
        assert_eq!(
            tile_texel_rect(6144, 6144, 2048, 2048, 2048, 2048),
            (2047, 2047, 2050, 2050)
        );
        // Top-left corner tile: no apron on the image border sides.
        assert_eq!(
            tile_texel_rect(6144, 4096, 0, 0, 2048, 2048),
            (0, 0, 2049, 2049)
        );
        // Bottom-right edge tile (clipped core): apron left/top/right only where a neighbour exists.
        assert_eq!(
            tile_texel_rect(5000, 3000, 4096, 2048, 904, 952),
            (4095, 2047, 905, 953)
        );
        // Single-tile image: no apron anywhere.
        assert_eq!(tile_texel_rect(800, 600, 0, 0, 800, 600), (0, 0, 800, 600));
    }

    #[test]
    fn tile_texture_pixels_includes_the_apron_border() {
        // 4x3 RGB image where every pixel encodes its coordinates (r=x, g=y).
        let mut rgb = Vec::new();
        for y in 0..3u8 {
            for x in 0..4u8 {
                rgb.extend_from_slice(&[x, y, 0]);
            }
        }
        let image = DecodedImage::from_rgb(4, 3, rgb);
        // Core tile (1,1,2,1): texel rect starts at (0,0) with size 4x3
        // (right neighbour x=3 exists, bottom row y=2 exists).
        let (pixels, ax, ay, tw, th) = tile_texture_pixels(&image, 1, 1, 2, 1);
        assert_eq!((ax, ay, tw, th), (1, 1, 4, 3));
        assert_eq!(pixels.len(), 4 * 3 * 4);
        // Texture pixel (0,0) is the apron corner = source (0,0).
        assert_eq!(&pixels[0..4], &[0, 0, 0, 255]);
        // Texture pixel (1,1) is the core origin = source (1,1).
        let core = (4 + 1) * 4;
        assert_eq!(&pixels[core..core + 4], &[1, 1, 0, 255]);
        // Texture pixel (3,2) is the bottom-right apron = source (3,2).
        let br = (2 * 4 + 3) * 4;
        assert_eq!(&pixels[br..br + 4], &[3, 2, 0, 255]);
    }

    #[test]
    fn preview_factor_and_decimation() {
        assert_eq!(preview_factor(800, 600), 1);
        assert_eq!(preview_factor(2048, 2048), 1);
        assert_eq!(preview_factor(4096, 100), 2);
        assert_eq!(preview_factor(14256, 9504), 8);
        // 4x4 -> factor 2 -> 2x2 sampled at block centers (1,1),(3,1),(1,3),(3,3).
        let mut rgb = Vec::new();
        for y in 0..4u8 {
            for x in 0..4u8 {
                rgb.extend_from_slice(&[x, y, 0]);
            }
        }
        let image = DecodedImage::from_rgb(4, 4, rgb);
        let (pixels, w, h) = decimate_preview(&image, 2);
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            pixels,
            vec![1, 1, 0, 255, 3, 1, 0, 255, 1, 3, 0, 255, 3, 3, 0, 255,]
        );
    }

    #[test]
    fn preview_texel_scale_is_per_axis_for_uneven_rounding() {
        // 2049x3 at factor 2 -> preview 1025x2. With the old scalar scale
        // (1025/2049) the bottom of the image mapped to uv.y ~= 0.75.
        let factor = preview_factor(2049, 3);
        assert_eq!(factor, 2);
        let preview = (2049u32.div_ceil(factor), 3u32.div_ceil(factor));
        assert_eq!(preview, (1025, 2));
        let [sx, sy] = preview_texel_scale(preview, (2049, 3));
        // The far source corner must map to the far preview corner on both axes.
        assert!(((2049.0 * sx) - 1025.0).abs() < 1e-3, "x scale {sx}");
        assert!(((3.0 * sy) - 2.0).abs() < 1e-3, "y scale {sy}");
        assert!((sy - (2.0 / 3.0)).abs() < 1e-6);
    }

    #[test]
    fn tile_screen_rect_covers_the_transformed_region() {
        // Pure geometry used for culling: a tile's source rectangle maps to a
        // screen rectangle; rotated/flipped views still bound it correctly.
        let mut camera = Camera2D::new((4000, 3000), (1000, 800));
        let bounds = |cam: &Camera2D, tile: (u32, u32, u32, u32)| -> (f64, f64, f64, f64) {
            let (x0, y0, w, h) = tile;
            let (x0, y0) = (x0 as f64, y0 as f64);
            let (x1, y1) = (x0 + w as f64, y0 + h as f64);
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for (sx, sy) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
                let display = cam
                    .transform()
                    .image_to_display(Point::new(sx, sy), cam.image_size());
                let screen = cam.image_to_screen(display);
                min_x = min_x.min(screen.x);
                max_x = max_x.max(screen.x);
                min_y = min_y.min(screen.y);
                max_y = max_y.max(screen.y);
            }
            (min_x, min_y, max_x, max_y)
        };
        let (min_x, min_y, max_x, max_y) = bounds(&camera, (0, 0, 2048, 2048));
        assert!((min_x - 0.0).abs() < 1e-9 && (max_x - 512.0).abs() < 1e-9);
        assert!((min_y - 25.0).abs() < 1e-9 && (max_y - 537.0).abs() < 1e-9);
        // Off-image tile: outside the viewport rectangle.
        let (min_x, _, max_x, _) = bounds(&camera, (10_000, 10_000, 2048, 2048));
        assert!(min_x > 1000.0 && max_x > min_x);
        // Rotate 90 degrees: the same tile now spans a different screen rect
        // (source x becomes display y) but still within the image bounds.
        camera.rotate_clockwise();
        let (min_x, min_y, max_x, max_y) = bounds(&camera, (0, 0, 2048, 2048));
        assert!(
            min_x >= -1e-9 && max_x <= 1000.0 + 1e-9 && min_y >= -1e-9 && max_y <= 800.0 + 1e-9
        );
    }
}
