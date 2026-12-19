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

use bytemuck::{Pod, Zeroable};

use std::borrow::Cow;

use crate::camera::{Camera2D, Point};
use crate::decoder::DecodedImage;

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
    /// Texture texels per source pixel (1.0 for full-resolution tiles).
    texel_scale: f32,
    _pad: [f32; 3],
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

/// Copies the source rectangle `(x, y, w, h)` out of `image` and premultiplies
/// it when the image has transparency. Fully opaque full-image requests borrow
/// the decoded buffer directly (zero copy, unchanged since M4).
fn tile_pixels<'a>(image: &'a DecodedImage, x: u32, y: u32, w: u32, h: u32) -> Cow<'a, [u8]> {
    let full = x == 0 && y == 0 && w == image.width && h == image.height;
    if full && image.opaque {
        return Cow::Borrowed(&image.rgba);
    }
    let row_bytes = w as usize * 4;
    let mut pixels = Vec::with_capacity(row_bytes * h as usize);
    for row in y..y + h {
        let start = (row as usize * image.width as usize + x as usize) * 4;
        pixels.extend_from_slice(&image.rgba[start..start + row_bytes]);
    }
    if !image.opaque {
        premultiply_rgba(&mut pixels);
    }
    Cow::Owned(pixels)
}

/// One GPU texture: either the whole image (normal path) or one tile of an
/// oversized image.
struct GpuTile {
    origin: (u32, u32),
    size: (u32, u32),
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

    /// Creates one texture (with its mip chain), bind group and uniform buffer.
    #[allow(clippy::too_many_arguments)]
    fn create_tile(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pixels: &[u8],
        origin: (u32, u32),
        size: (u32, u32),
    ) -> GpuTile {
        let (width, height) = size;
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
        write_tile(queue, &texture, pixels, width, height);
        if mip_count > 1 {
            self.generate_mipmaps(device, queue, &texture, mip_count);
        }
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
            texture,
            bind_group,
            uniform_buffer,
        }
    }

    /// Uploads the decoded RGBA8 pixels, builds the mip chain on the GPU and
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
        let width = image.width;
        let height = image.height;
        if width == 0 || height == 0 {
            return Err(ImageUploadError::EmptyImage);
        }
        let texels = width as u64 * height as u64;
        let expected_bytes = texels
            .checked_mul(4)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(ImageUploadError::DimensionOverflow { width, height })?;
        if image.rgba.len() != expected_bytes {
            return Err(ImageUploadError::BufferSizeMismatch {
                expected: expected_bytes,
                actual: image.rgba.len(),
            });
        }
        let tile_size = self.tile_size();
        let rects = if tile_size == TILE_SIZE {
            tile_grid(width, height)
        } else {
            tile_rects(width, height, tile_size)
        };
        let mut tiles = Vec::new();
        for (x, y, w, h) in rects {
            let pixels = tile_pixels(image, x, y, w, h);
            tiles.push(self.create_tile(device, queue, &pixels, (x, y), (w, h)));
        }
        Ok(GpuImage {
            width,
            height,
            tiles,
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
        image: &GpuImage,
        frame: &DecodedImage,
    ) -> Result<(), ImageUploadError> {
        if frame.width != image.width || frame.height != image.height {
            return Err(ImageUploadError::BufferSizeMismatch {
                expected: image.width as usize * image.height as usize * 4,
                actual: frame.rgba.len(),
            });
        }
        let width = frame.width;
        let height = frame.height;
        let expected_bytes = width as u64 * height as u64 * 4;
        if frame.rgba.len() as u64 != expected_bytes {
            return Err(ImageUploadError::BufferSizeMismatch {
                expected: expected_bytes as usize,
                actual: frame.rgba.len(),
            });
        }
        for tile in &image.tiles {
            let (x, y) = tile.origin;
            let (w, h) = tile.size;
            let pixels = tile_pixels(frame, x, y, w, h);
            write_tile(queue, &tile.texture, &pixels, w, h);
            let mip_count = mip_count_for(w, h);
            if mip_count > 1 {
                self.generate_mipmaps(device, queue, &tile.texture, mip_count);
            }
        }
        Ok(())
    }

    /// Builds the whole mip chain with one linear blit pass per level.
    fn generate_mipmaps(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        mip_count: u32,
    ) {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("winpic_mipmap_encoder"),
        });
        for level in 1..mip_count {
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
        // values.
        let tiled = image.tiles.len() > 1;
        for tile in &image.tiles {
            if tiled && !tile_intersects_viewport(tile, camera, viewport) {
                continue;
            }
            let uniforms = ImageUniforms {
                center: [center.x as f32, center.y as f32],
                zoom: camera.zoom() as f32,
                checker_size: CHECKER_CELL_SIZE_PX,
                display_size: [display.0 as f32, display.1 as f32],
                viewport_size: [viewport.0 as f32, viewport.1 as f32],
                transform: [rotation as f32, flipped, 0.0, 0.0],
                source_size: [source_w as f32, source_h as f32],
                tile_origin: [tile.origin.0 as f32, tile.origin.1 as f32],
                tile_size: [tile.size.0 as f32, tile.size.1 as f32],
                tile_texels: [tile.size.0 as f32, tile.size.1 as f32],
                texel_scale: 1.0,
                _pad: [0.0; 3],
            };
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
        let tiled = image.tiles.len() > 1;
        for tile in &image.tiles {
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
        // Opaque image: full request borrows the buffer without copying.
        let opaque = DecodedImage {
            width: 2,
            height: 2,
            rgba: vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255],
            opaque: true,
            icc_profile: None,
        };
        let borrowed = tile_pixels(&opaque, 0, 0, 2, 2);
        assert!(matches!(borrowed, Cow::Borrowed(_)));
        // Opaque sub-rect is copied but left unpremultiplied.
        let sub = tile_pixels(&opaque, 1, 0, 1, 2);
        assert_eq!(&*sub, &[4, 5, 6, 255, 10, 11, 12, 255]);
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
