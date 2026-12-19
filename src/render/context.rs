use std::sync::Arc;
use std::time::Instant;
use winit::dpi::PhysicalSize;
use winit::window::Window;

use crate::camera::Camera2D;
use crate::decoder::DecodedImage;
use crate::render::image_pipeline::{GpuImage, ImagePipeline, ImageUploadError};
use crate::trace;

/// Outcome of presenting a single frame.
pub enum FrameOutcome {
    Presented,
    Reconfigure,
    Skip,
}

/// Holds the wgpu device, queue, surface, and egui-wgpu renderer for a window.
pub struct RenderContext {
    pub surface: wgpu::Surface<'static>,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub config: wgpu::SurfaceConfiguration,
    pub egui_renderer: egui_wgpu::Renderer,
    pub image_pipeline: ImagePipeline,
    pub clear_color: wgpu::Color,
    current_image: Option<GpuImage>,
}

impl RenderContext {
    pub fn new(window: Arc<Window>, dark_mode: bool) -> Result<Self, String> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let t0 = Instant::now();
        // WinPic targets DirectX 12 on Windows. Restricting the backend avoids
        // probing Vulkan/GL at startup and keeps the pipeline predictable.
        #[cfg(target_os = "windows")]
        let backends = wgpu::Backends::DX12;
        #[cfg(not(target_os = "windows"))]
        let backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let t1 = Instant::now();

        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("Failed to create wgpu surface: {e}"))?;
        let t2 = Instant::now();

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|e| format!("Failed to find a suitable GPU adapter: {e}"))?;
        let t3 = Instant::now();

        // Request the adapter's maximum 2D texture size so 8K (and wider) images
        // can be uploaded directly. Images beyond this limit are split into
        // 2048x2048 tiles by the image pipeline (M5b Tile Pyramid).
        let adapter_limits = adapter.limits();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("win_picture_device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits {
                max_texture_dimension_2d: adapter_limits.max_texture_dimension_2d,
                ..wgpu::Limits::default()
            },
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| format!("Failed to create wgpu device: {e}"))?;
        let t4 = Instant::now();

        let caps = surface.get_capabilities(&adapter);
        // Prefer a non-sRGB surface format for egui_wgpu so gamma-space UI colors match Windows.
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);
        let t5 = Instant::now();

        let egui_renderer = egui_wgpu::Renderer::new(
            &device,
            surface_format,
            egui_wgpu::RendererOptions {
                msaa_samples: 1,
                ..Default::default()
            },
        );
        let t6 = Instant::now();

        let image_pipeline = ImagePipeline::new(&device, surface_format);
        let t7 = Instant::now();

        let ms =
            |from: Instant, to: Instant| -> f64 { to.duration_since(from).as_secs_f64() * 1000.0 };
        let adapter_info = adapter.get_info();
        trace::log(format!(
            "wgpu init: instance {:.1} ms, surface {:.1} ms, adapter {:.1} ms, device {:.1} ms, configure {:.1} ms, egui renderer {:.1} ms, image pipeline {:.1} ms -> total {:.1} ms ({} / {:?})",
            ms(t0, t1),
            ms(t1, t2),
            ms(t2, t3),
            ms(t3, t4),
            ms(t4, t5),
            ms(t5, t6),
            ms(t6, t7),
            ms(t0, t7),
            adapter_info.name,
            adapter_info.backend,
        ));

        let clear_color = if dark_mode {
            wgpu::Color {
                r: 0.0706,
                g: 0.0706,
                b: 0.0784,
                a: 1.0,
            }
        } else {
            wgpu::Color {
                r: 0.9529,
                g: 0.9529,
                b: 0.9608,
                a: 1.0,
            }
        };

        Ok(Self {
            surface,
            device,
            queue,
            config,
            egui_renderer,
            image_pipeline,
            clear_color,
            current_image: None,
        })
    }

    /// Uploads a decoded image as the current canvas texture(s). Oversized
    /// images become several tiles (M5b); the previous image is released only
    /// after the new upload succeeds.
    pub fn set_image(&mut self, image: &DecodedImage) -> Result<(), ImageUploadError> {
        let gpu_image = self
            .image_pipeline
            .upload(&self.device, &self.queue, image)?;
        if trace::enabled() && gpu_image.tile_count() > 1 {
            trace::log(format!(
                "tile pyramid: {}x{} uploaded as {} tiles",
                gpu_image.width(),
                gpu_image.height(),
                gpu_image.tile_count(),
            ));
        }
        self.current_image = Some(gpu_image);
        Ok(())
    }

    pub fn clear_image(&mut self) {
        self.current_image = None;
    }

    /// Re-uploads an animation frame in place when the dimensions match the
    /// current GPU image, avoiding a new texture allocation and bind group per
    /// frame. Falls back to a full upload when there is no current image or the
    /// dimensions changed.
    pub fn set_frame(&mut self, image: &DecodedImage) -> Result<(), ImageUploadError> {
        if let Some(current) = &self.current_image
            && current.width() == image.width
            && current.height() == image.height
        {
            self.image_pipeline
                .update(&self.device, &self.queue, current, image)?;
            return Ok(());
        }
        self.set_image(image)
    }

    pub fn resize(&mut self, new_size: PhysicalSize<u32>) {
        if new_size.width == 0 || new_size.height == 0 {
            return;
        }
        self.config.width = new_size.width;
        self.config.height = new_size.height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn render_egui(
        &mut self,
        window: &Window,
        egui_ctx: &egui::Context,
        egui_state: &mut egui_winit::State,
        full_output: egui::FullOutput,
        camera: Option<&Camera2D>,
    ) -> FrameOutcome {
        let egui::FullOutput {
            platform_output,
            mut textures_delta,
            shapes,
            pixels_per_point,
            viewport_output: _,
        } = full_output;
        egui_state.handle_platform_output(window, platform_output);

        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point,
        };

        let paint_jobs = egui_ctx.tessellate(shapes, pixels_per_point);

        for (id, deltas) in &textures_delta.set {
            for image_delta in deltas {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *id, image_delta);
            }
        }

        let (output_frame, suboptimal) = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.release_egui_textures(&mut textures_delta);
                return FrameOutcome::Reconfigure;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {
                self.release_egui_textures(&mut textures_delta);
                return FrameOutcome::Skip;
            }
        };

        let view = output_frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("win_picture_encoder"),
            });

        self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            &paint_jobs,
            &screen_descriptor,
        );

        // Update the Camera2D snapshot before recording the image pass.
        if let (Some(image), Some(camera)) = (self.current_image.as_ref(), camera) {
            self.image_pipeline.update_uniforms(
                &self.queue,
                image,
                camera,
                (self.config.width, self.config.height),
            );
        }

        {
            let render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("win_picture_render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(self.clear_color),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            let mut render_pass = render_pass.forget_lifetime();
            // Content first: the image canvas is drawn underneath the egui HUD
            // in the very same render pass.
            if let (Some(image), Some(camera)) = (self.current_image.as_ref(), camera) {
                self.image_pipeline.draw(
                    &mut render_pass,
                    image,
                    camera,
                    (self.config.width, self.config.height),
                );
            }
            self.egui_renderer
                .render(&mut render_pass, &paint_jobs, &screen_descriptor);
        }

        self.queue.submit(Some(encoder.finish()));
        self.queue.present(output_frame);

        self.release_egui_textures(&mut textures_delta);

        if suboptimal {
            FrameOutcome::Reconfigure
        } else {
            FrameOutcome::Presented
        }
    }

    /// Applies egui texture frees and clears the delta set. `epaint`'s
    /// `TexturesDelta` asserts in debug builds if dropped with unapplied deltas,
    /// so every return path in [`Self::render_egui`] must release them.
    fn release_egui_textures(
        &mut self,
        textures_delta: &mut egui::epaint::textures::TexturesDelta,
    ) {
        for id in &textures_delta.free {
            self.egui_renderer.free_texture(id);
        }
        textures_delta.clear();
    }
}
