use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

use crate::camera::{Camera2D, Point};
use crate::decoder::{self, DecodedImage};
use crate::i18n::{Lang, Strings};
use crate::platform::window_ext;
use crate::render::context::{FrameOutcome, RenderContext};

const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);
const DOUBLE_CLICK_DISTANCE_PX: f64 = 6.0;
const WHEEL_ZOOM_STEP: f64 = 1.25;
const BUTTON_ZOOM_STEP: f64 = 1.25;

/// Events delivered from background decode workers to the winit event loop.
pub enum AppEvent {
    DecodeFinished {
        generation: u64,
        path: PathBuf,
        result: Result<DecodedImage, String>,
        decode_time: Duration,
    },
}

struct PendingImage {
    generation: u64,
    path: PathBuf,
    image: DecodedImage,
    decode_time: Duration,
}

pub struct WinPicApp {
    current_file: Option<PathBuf>,
    hovered_file: bool,
    dark_mode: bool,
    strings: Strings,

    window: Option<Arc<Window>>,
    render_ctx: Option<RenderContext>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,

    /// Start of the process, used for cold-start diagnostics.
    process_start: Instant,
    startup_elapsed_ms: Option<f64>,

    proxy: EventLoopProxy<AppEvent>,
    generation: u64,
    pending_decode: bool,
    pending_image: Option<PendingImage>,
    loading_error: Option<String>,
    load_started: Instant,

    camera: Option<Camera2D>,
    fit_mode: bool,
    cursor: Option<Point>,
    drag_last: Option<Point>,
    last_click: Option<(Instant, Point)>,
    last_frame_time: Instant,

    trace_target: Option<String>,
    first_frame_logged: bool,
}

impl WinPicApp {
    pub fn new(
        initial_file: Option<PathBuf>,
        proxy: EventLoopProxy<AppEvent>,
        process_start: Instant,
    ) -> Self {
        let lang = Lang::detect_system();
        let strings = Strings::for_lang(lang);
        let dark_mode = window_ext::is_system_dark_mode();

        let egui_ctx = egui::Context::default();
        configure_egui_style(&egui_ctx, dark_mode);
        load_windows_cjk_font(&egui_ctx);

        let trace_target = std::env::var("WINPIC_TRACE")
            .ok()
            .filter(|value| !value.trim().is_empty());

        let mut app = Self {
            current_file: None,
            hovered_file: false,
            dark_mode,
            strings,
            window: None,
            render_ctx: None,
            egui_ctx,
            egui_state: None,
            process_start,
            startup_elapsed_ms: None,
            proxy,
            generation: 0,
            pending_decode: false,
            pending_image: None,
            loading_error: None,
            load_started: Instant::now(),
            camera: None,
            fit_mode: true,
            cursor: None,
            drag_last: None,
            last_click: None,
            last_frame_time: Instant::now(),
            trace_target,
            first_frame_logged: false,
        };

        // Fast-path boot: dispatch the target image decode before any window/GPU
        // setup so it overlaps with winit + wgpu initialization.
        if let Some(path) = initial_file {
            app.start_decode(path);
        }

        app
    }

    fn trace(&self, message: &str) {
        let Some(target) = self.trace_target.as_deref() else {
            return;
        };
        if target == "1" || target.eq_ignore_ascii_case("stderr") {
            eprintln!("[winpic-trace] {message}");
        } else if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(target)
        {
            use std::io::Write;
            let _ = writeln!(file, "[winpic-trace] {message}");
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn viewport_size(&self) -> (u32, u32) {
        self.window
            .as_ref()
            .map(|window| {
                let size = window.inner_size();
                (size.width.max(1), size.height.max(1))
            })
            .unwrap_or((1, 1))
    }

    fn center_screen(&self) -> Point {
        let (width, height) = self.viewport_size();
        Point::new(width as f64 * 0.5, height as f64 * 0.5)
    }

    fn update_window_title(&self) {
        let Some(window) = &self.window else {
            return;
        };
        if let Some(path) = &self.current_file
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            window.set_title(&format!("{name} - {}", self.strings.app_title));
            return;
        }
        window.set_title(self.strings.app_title);
    }

    /// Fire-and-forget decode of a single target file on a background thread.
    /// Only metadata/state updates happen here; the main thread never reads or
    /// decodes image data. A newer request invalidates older generations.
    fn start_decode(&mut self, path: PathBuf) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;

        self.pending_decode = true;
        self.pending_image = None;
        self.loading_error = None;
        self.camera = None;
        self.fit_mode = true;
        self.drag_last = None;
        self.last_click = None;
        self.current_file = Some(path.clone());
        if let Some(render_ctx) = &mut self.render_ctx {
            render_ctx.clear_image();
        }
        self.update_window_title();

        self.load_started = Instant::now();
        let proxy = self.proxy.clone();
        let thread_path = path.clone();
        let spawn_result = std::thread::Builder::new()
            .name(format!("winpic-decode-{generation}"))
            .spawn(move || {
                let decode_started = Instant::now();
                let result = decoder::decode_file(&thread_path).map_err(|err| err.to_string());
                let decode_time = decode_started.elapsed();
                let _ = proxy.send_event(AppEvent::DecodeFinished {
                    generation,
                    path: thread_path,
                    result,
                    decode_time,
                });
            });

        if let Err(err) = spawn_result {
            self.pending_decode = false;
            self.loading_error = Some(format!(
                "{}: {err}",
                self.strings.decode_failed_prefix
            ));
            self.trace(&format!("failed to spawn decode worker: {err}"));
        }
        self.request_redraw();
    }

    /// Uploads a decoded image that arrived from a worker thread. Called at the
    /// start of a redraw so the same frame already displays the picture.
    fn try_apply_pending_image(&mut self, window: &Window) {
        let Some(pending) = self.pending_image.take() else {
            return;
        };

        if pending.generation != self.generation
            || self.current_file.as_deref() != Some(pending.path.as_path())
        {
            return;
        }

        let Some(render_ctx) = self.render_ctx.as_mut() else {
            // GPU state is not ready yet; keep the image for the next frame.
            self.pending_image = Some(pending);
            return;
        };

        let upload_started = Instant::now();
        match render_ctx.set_image(&pending.image) {
            Ok(()) => {
                let upload_time = upload_started.elapsed();
                let size = window.inner_size();
                let viewport = (size.width.max(1), size.height.max(1));
                let image_size = (pending.image.width, pending.image.height);

                let mut camera = Camera2D::new(image_size, viewport);
                camera.fit_now();
                self.camera = Some(camera);
                self.fit_mode = true;
                self.loading_error = None;
                self.drag_last = None;
                self.last_click = None;
                self.last_frame_time = Instant::now();

                let ready_ms = self.process_start.elapsed().as_secs_f64() * 1000.0;
                let decode_ms = pending.decode_time.as_secs_f64() * 1000.0;
                let upload_ms = upload_time.as_secs_f64() * 1000.0;
                self.trace(&format!(
                    "decoded {} ({}x{}) in {:.1} ms; uploaded texture + mip chain in {:.1} ms; image ready {:.1} ms after process start",
                    pending.path.display(),
                    image_size.0,
                    image_size.1,
                    decode_ms,
                    upload_ms,
                    ready_ms,
                ));
            }
            Err(err) => {
                render_ctx.clear_image();
                self.camera = None;
                self.loading_error = Some(format!("{}: {err}", self.strings.decode_failed_prefix));
                self.trace(&format!(
                    "texture upload rejected for {}: {err}",
                    pending.path.display()
                ));
            }
        }
    }

    fn handle_resize(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        if let Some(render_ctx) = &mut self.render_ctx {
            render_ctx.resize(size);
        }
        if size.width > 0 && size.height > 0 {
            if let Some(camera) = &mut self.camera {
                camera.set_viewport((size.width, size.height));
                // Stay fitted while the user is in Fit mode; keep relative view
                // position when in 1:1 / manual mode.
                if self.fit_mode {
                    camera.fit_now();
                }
            }
        }
        self.request_redraw();
    }

    fn handle_cursor_moved(&mut self, position: PhysicalPosition<f64>) {
        let current = Point::new(position.x, position.y);
        self.cursor = Some(current);

        let Some(camera) = self.camera.as_mut() else {
            return;
        };
        let Some(last) = self.drag_last else {
            return;
        };
        let delta = Point::new(current.x - last.x, current.y - last.y);
        if delta.x != 0.0 || delta.y != 0.0 {
            camera.pan_by(delta);
            self.drag_last = Some(current);
            self.fit_mode = camera.is_at_fit();
            self.request_redraw();
        }
    }

    fn handle_left_button(&mut self, state: ElementState) {
        if state == ElementState::Released {
            self.drag_last = None;
            return;
        }
        if self.camera.is_none() {
            return;
        }

        let anchor = self.cursor.unwrap_or_else(|| self.center_screen());
        let now = Instant::now();
        let is_double_click = self.last_click.is_some_and(|(click_time, click_pos)| {
            now.duration_since(click_time) <= DOUBLE_CLICK_INTERVAL
                && (click_pos.x - anchor.x).hypot(click_pos.y - anchor.y)
                    <= DOUBLE_CLICK_DISTANCE_PX
        });

        if is_double_click {
            self.last_click = None;
            self.drag_last = None;
            let go_actual = self.fit_mode
                || self
                    .camera
                    .as_ref()
                    .is_some_and(|camera| camera.is_at_fit());
            if let Some(camera) = self.camera.as_mut() {
                if go_actual {
                    camera.animate_to_actual(anchor);
                    self.fit_mode = false;
                } else {
                    camera.animate_to_fit();
                    self.fit_mode = true;
                }
            }
            self.request_redraw();
            return;
        }

        self.last_click = Some((now, anchor));
        self.drag_last = Some(anchor);
    }

    fn handle_wheel(&mut self, delta: MouseScrollDelta) {
        if self.camera.is_none() {
            return;
        }

        let factor = match delta {
            MouseScrollDelta::LineDelta(_, y) => {
                if y == 0.0 {
                    return;
                }
                WHEEL_ZOOM_STEP.powf(y.clamp(-8.0, 8.0) as f64)
            }
            MouseScrollDelta::PixelDelta(pos) => {
                if pos.y == 0.0 {
                    return;
                }
                (pos.y * 0.002).exp()
            }
        };

        let anchor = self.cursor.unwrap_or_else(|| self.center_screen());
        if let Some(camera) = self.camera.as_mut() {
            camera.zoom_at(anchor, factor);
            self.fit_mode = camera.is_at_fit();
        }
        self.last_click = None;
        self.request_redraw();
    }

    fn handle_key(&mut self, key_event: &KeyEvent) {
        if self.camera.is_none() {
            return;
        }
        let Key::Character(character) = &key_event.logical_key else {
            return;
        };
        let anchor = self.center_screen();

        match character.as_str() {
            "0" if !key_event.repeat => {
                if let Some(camera) = self.camera.as_mut() {
                    camera.animate_to_fit();
                }
                self.fit_mode = true;
                self.request_redraw();
            }
            "1" if !key_event.repeat => {
                if let Some(camera) = self.camera.as_mut() {
                    camera.animate_to_actual(anchor);
                }
                self.fit_mode = false;
                self.request_redraw();
            }
            "+" | "=" => {
                if let Some(camera) = self.camera.as_mut() {
                    camera.zoom_at(anchor, BUTTON_ZOOM_STEP);
                    self.fit_mode = camera.is_at_fit();
                }
                self.request_redraw();
            }
            "-" | "_" => {
                if let Some(camera) = self.camera.as_mut() {
                    camera.zoom_at(anchor, 1.0 / BUTTON_ZOOM_STEP);
                    self.fit_mode = camera.is_at_fit();
                }
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn render_frame(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };

        // A worker may have finished before the window / GPU existed; apply the
        // decoded image before building the UI so there is no loading flash.
        self.try_apply_pending_image(&window);

        // Advance the 120ms Fit <-> 1:1 transition, if any.
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last_frame_time);
        self.last_frame_time = now;
        if let Some(camera) = self.camera.as_mut() {
            camera.tick(dt);
        }

        let (Some(egui_state), Some(render_ctx)) =
            (self.egui_state.as_mut(), self.render_ctx.as_mut())
        else {
            return;
        };

        let raw_input = egui_state.take_egui_input(&window);
        let has_image = self.camera.is_some();
        let full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            if !has_image {
                self.draw_placeholder_ui(ui);
            }
        });

        if self.startup_elapsed_ms.is_none() {
            self.startup_elapsed_ms =
                Some(self.process_start.elapsed().as_secs_f64() * 1000.0);
        }

        let outcome = render_ctx.render_egui(
            &window,
            &self.egui_ctx,
            egui_state,
            full_output,
            self.camera.as_ref(),
        );

        let mut presented = false;
        match outcome {
            FrameOutcome::Presented => presented = true,
            FrameOutcome::Skip => {}
            FrameOutcome::Reconfigure => {
                render_ctx.resize(window.inner_size());
                window.request_redraw();
            }
        }

        if presented && has_image && !self.first_frame_logged {
            self.first_frame_logged = true;
            let elapsed = self.process_start.elapsed().as_secs_f64() * 1000.0;
            self.trace(&format!(
                "first frame with image presented {:.1} ms after process start",
                elapsed
            ));
        }

        // Keep repainting only while the short Fit/1:1 animation is running.
        if self
            .camera
            .as_ref()
            .is_some_and(|camera| camera.is_animating())
        {
            window.request_redraw();
        }
    }

    fn draw_placeholder_ui(&self, ui: &mut egui::Ui) {
        let panel_fill = if self.dark_mode {
            egui::Color32::from_rgb(18, 18, 20)
        } else {
            egui::Color32::from_rgb(243, 243, 245)
        };

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(panel_fill))
            .show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() * 0.34);

                        let title_color = if self.hovered_file {
                            egui::Color32::from_rgb(96, 165, 250)
                        } else if self.dark_mode {
                            egui::Color32::from_rgb(240, 240, 244)
                        } else {
                            egui::Color32::from_rgb(28, 28, 32)
                        };

                        let sub_color = if self.dark_mode {
                            egui::Color32::from_rgb(156, 163, 175)
                        } else {
                            egui::Color32::from_rgb(90, 96, 108)
                        };

                        if self.loading_error.is_some() {
                            ui.label(
                                egui::RichText::new(self.strings.error_title)
                                    .size(22.0)
                                    .color(egui::Color32::from_rgb(248, 113, 113)),
                            );
                            ui.add_space(8.0);
                            if let Some(error) = &self.loading_error {
                                ui.label(
                                    egui::RichText::new(error).size(13.0).color(sub_color),
                                );
                            }
                            if let Some(path) = &self.current_file {
                                ui.add_space(10.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}{}",
                                        self.strings.current_file_label,
                                        path.display()
                                    ))
                                    .size(12.0)
                                    .color(sub_color),
                                );
                            }
                            ui.add_space(18.0);
                            ui.label(
                                egui::RichText::new(self.strings.drop_hint_sub)
                                    .size(12.0)
                                    .color(sub_color),
                            );
                        } else if self.pending_decode {
                            ui.label(
                                egui::RichText::new(self.strings.loading_label)
                                    .size(21.0)
                                    .color(title_color),
                            );
                            ui.add_space(10.0);
                            if let Some(path) = &self.current_file {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}{}",
                                        self.strings.current_file_label,
                                        path.display()
                                    ))
                                    .size(13.0)
                                    .color(egui::Color32::from_rgb(96, 165, 250)),
                                );
                            }
                        } else {
                            ui.label(
                                egui::RichText::new(self.strings.drop_hint_title)
                                    .size(22.0)
                                    .color(title_color),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new(self.strings.drop_hint_sub)
                                    .size(13.0)
                                    .color(sub_color),
                            );

                            if let Some(path) = &self.current_file {
                                ui.add_space(18.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}{}",
                                        self.strings.current_file_label,
                                        path.display()
                                    ))
                                    .size(13.0)
                                    .color(egui::Color32::from_rgb(96, 165, 250)),
                                );
                            }

                            ui.add_space(14.0);
                            let status_text = match self.startup_elapsed_ms {
                                Some(ms) => {
                                    format!("{} · {:.1} ms", self.strings.ready_status, ms)
                                }
                                None => self.strings.ready_status.to_owned(),
                            };
                            ui.label(
                                egui::RichText::new(status_text)
                                    .size(11.5)
                                    .color(sub_color),
                            );
                        }
                    });
                });
            });
    }
}

impl ApplicationHandler<AppEvent> for WinPicApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attrs = Window::default_attributes()
            .with_title(self.strings.app_title)
            .with_inner_size(LogicalSize::new(1120.0, 720.0))
            .with_min_inner_size(LogicalSize::new(420.0, 320.0));

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create main window"),
        );

        window_ext::configure_native_window(&window, self.dark_mode);

        let render_ctx =
            RenderContext::new(window.clone(), self.dark_mode).expect("Failed to init wgpu");

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(render_ctx.device.limits().max_texture_dimension_2d as usize),
        );

        self.window = Some(window);
        self.render_ctx = Some(render_ctx);
        self.egui_state = Some(egui_state);
        self.update_window_title();
        self.last_frame_time = Instant::now();

        self.request_redraw();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::DecodeFinished {
                generation,
                path,
                result,
                decode_time,
            } => {
                // Stale results from superseded rapid navigation are dropped.
                if generation != self.generation
                    || self.current_file.as_deref() != Some(path.as_path())
                {
                    return;
                }
                self.pending_decode = false;

                match result {
                    Ok(image) => {
                        self.loading_error = None;
                        self.pending_image = Some(PendingImage {
                            generation,
                            path,
                            image,
                            decode_time,
                        });
                    }
                    Err(err) => {
                        self.loading_error = Some(format!(
                            "{}: {err}",
                            self.strings.decode_failed_prefix
                        ));
                        self.trace(&format!(
                            "decode failed for {} (generation {generation}): {err}",
                            path.display()
                        ));
                    }
                }
                self.request_redraw();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let mut consumed = false;
        if let (Some(window), Some(egui_state)) = (self.window.as_ref(), self.egui_state.as_mut())
        {
            let response = egui_state.on_window_event(window, &event);
            consumed = response.consumed;
            if response.repaint {
                window.request_redraw();
            }
        }

        match &event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                self.render_frame();
            }
            WindowEvent::Resized(size) => {
                self.handle_resize(*size);
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.request_redraw();
            }
            WindowEvent::HoveredFile(_) => {
                self.hovered_file = true;
                self.request_redraw();
            }
            WindowEvent::HoveredFileCancelled => {
                self.hovered_file = false;
                self.request_redraw();
            }
            WindowEvent::DroppedFile(path) => {
                self.hovered_file = false;
                self.start_decode(path.clone());
            }
            WindowEvent::Focused(false) => {
                self.drag_last = None;
                self.last_click = None;
            }
            WindowEvent::KeyboardInput { event: key_event, .. }
                if key_event.state == ElementState::Pressed =>
            {
                if let Key::Named(NamedKey::Escape) = key_event.logical_key {
                    event_loop.exit();
                    return;
                }
                if !consumed {
                    self.handle_key(key_event);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !consumed {
                    self.handle_wheel(*delta);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if !consumed {
                    self.handle_cursor_moved(*position);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if !consumed {
                    self.handle_left_button(*state);
                } else if *state == ElementState::Released {
                    self.drag_last = None;
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                ..
            } => {
                self.drag_last = None;
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Event-driven loop: no continuous repaint, so an idle window uses ~0% CPU.
        event_loop.set_control_flow(ControlFlow::Wait);

        // Safety net in case a decode result arrived before the window existed.
        if self.pending_image.is_some() && self.window.is_some() {
            self.request_redraw();
        }
    }
}

fn configure_egui_style(ctx: &egui::Context, dark_mode: bool) {
    if dark_mode {
        ctx.set_visuals(egui::Visuals::dark());
    } else {
        ctx.set_visuals(egui::Visuals::light());
    }
}

fn load_windows_cjk_font(ctx: &egui::Context) {
    #[cfg(target_os = "windows")]
    {
        let candidates = [
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
        ];
        for path in candidates {
            if let Ok(bytes) = std::fs::read(path) {
                let mut fonts = egui::FontDefinitions::default();
                fonts.font_data.insert(
                    "win_cjk".to_owned(),
                    Arc::new(egui::FontData::from_owned(bytes)),
                );
                if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                    family.push("win_cjk".to_owned());
                }
                if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                    family.push("win_cjk".to_owned());
                }
                ctx.set_fonts(fonts);
                break;
            }
        }
    }
}
