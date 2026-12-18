//! GPU image upload, mip-chain generation and shader draw pipeline for M1.
//!
//! The canvas is rendered by a fullscreen triangle whose fragment shader maps
//! physical screen pixels through the Camera2D uniform. The same render pass is
//! later used by egui, so the picture is drawn first and HUD/placeholder layers
//! are composited on top.

use std::fmt;

use bytemuck::{Pod, Zeroable};

use crate::camera::Camera2D;
use crate::decoder::DecodedImage;

/// Checkerboard cell edge length in physical screen pixels.
pub const CHECKER_CELL_SIZE_PX: f32 = 8.0;

/// Base texture format. Pixels are uploaded as sRGB-encoded RGBA8 and sampled
/// as normalized values; the swapchain is non-sRGB, so no conversion is done.
pub const IMAGE_TEXTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageUploadError {
    EmptyImage,
    DimensionOverflow { width: u32, height: u32 },
    BufferSizeMismatch { expected: usize, actual: usize },
    TextureTooLarge { width: u32, height: u32, limit: u32 },
}

impl fmt::Display for ImageUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyImage => write!(f, "image has zero width or height"),
            Self::DimensionOverflow { width, height } => {
                write!(f, "image dimensions {width}x{height} overflow the RGBA buffer size")
            }
            Self::BufferSizeMismatch { expected, actual } => write!(
                f,
                "RGBA buffer length mismatch: expected {expected} bytes, got {actual}"
            ),
            Self::TextureTooLarge { width, height, limit } => write!(
                f,
                "image {width}x{height} exceeds the GPU texture limit {limit}px (tiled rendering is planned for M5)"
            ),
        }
    }
}

impl std::error::Error for ImageUploadError {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
struct ImageUniforms {
    center: [f32; 2],
    zoom: f32,
    checker_size: f32,
    image_size: [f32; 2],
    viewport_size: [f32; 2],
}

/// Number of mip levels for a 2D texture, including the base level.
pub fn mip_count_for(width: u32, height: u32) -> u32 {
    let max_dim = width.max(height);
    if max_dim == 0 {
        1
    } else {
        32 - max_dim.leading_zeros()
    }
}

/// A decoded image that lives on the GPU, including its full mip chain.
pub struct GpuImage {
    width: u32,
    height: u32,
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
}

impl GpuImage {
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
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

    pub fn max_texture_dimension_2d(&self) -> u32 {
        self.max_texture_dimension_2d
    }

    /// Uploads the decoded RGBA8 pixels, builds the mip chain on the GPU and
    /// returns the resources needed to draw the image.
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
        if width > self.max_texture_dimension_2d || height > self.max_texture_dimension_2d {
            return Err(ImageUploadError::TextureTooLarge {
                width,
                height,
                limit: self.max_texture_dimension_2d,
            });
        }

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

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &image.rgba,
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

        Ok(GpuImage {
            width,
            height,
            _texture: texture,
            bind_group,
            uniform_buffer,
        })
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

    /// Writes the Camera2D snapshot for the next draw call.
    pub fn update_uniforms(
        &self,
        queue: &wgpu::Queue,
        image: &GpuImage,
        camera: &Camera2D,
        viewport: (u32, u32),
    ) {
        let center = camera.center();
        let uniforms = ImageUniforms {
            center: [center.x as f32, center.y as f32],
            zoom: camera.zoom() as f32,
            checker_size: CHECKER_CELL_SIZE_PX,
            image_size: [image.width as f32, image.height as f32],
            viewport_size: [viewport.0 as f32, viewport.1 as f32],
        };
        queue.write_buffer(
            &image.uniform_buffer,
            0,
            bytemuck::bytes_of(&uniforms),
        );
    }

    /// Records the fullscreen image draw into an existing render pass.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'static>, image: &GpuImage) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &image.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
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
}
