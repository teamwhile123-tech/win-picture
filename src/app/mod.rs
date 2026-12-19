//! Application state, event-loop dispatch and frame assembly.
//!
//! M5b split the former single-file `app.rs` into this module (state, input,
//! rendering, event loop) plus three `impl WinPicApp` blocks:
//! [`directory`] (scanning, rescan, navigation, prefetch), [`actions`] (Shell
//! actions, context menu, wallpaper, delete, clipboard, metadata workers) and
//! [`overlays`] (HUD, filmstrip, information panel and toast assembly).

mod actions;
mod directory;
mod overlays;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Window, WindowId, WindowLevel};

use crate::cache::{AssetPool, CacheEvent, PathKey, PoolConfig, ReadyAsset};
use crate::camera::{Camera2D, Point};
use crate::config::{Config, WheelMode};
use crate::decoder::ImageAsset;
use crate::exif::ExifSummary;
use crate::fs::{DirectoryWatcher, paths_equal, scan_directory};
use crate::histogram::Histogram;
use crate::i18n::Strings;
use crate::platform::single_instance::SingleInstance;
use crate::platform::{shell, window_ext};
use crate::render::context::{FrameOutcome, RenderContext};
use crate::session::{self, DirectoryReconcile, PREFETCH_RADIUS, Playback};
use crate::thumbs::{ThumbEvent, ThumbnailService};
use crate::trace;
use crate::ui::filmstrip::{Filmstrip, FilmstripOutput, ThumbLookup};
use crate::ui::hud::{Hud, HudAction, HudInfo, HudOutput};
use crate::ui::info::InfoPanel;
use crate::ui::toast::{ToastKind, ToastQueue};

const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(400);
const DOUBLE_CLICK_DISTANCE_PX: f64 = 6.0;
const WHEEL_ZOOM_STEP: f64 = 1.25;
const BUTTON_ZOOM_STEP: f64 = 1.25;
/// Thumbnails requested on each side of the current image while the filmstrip
/// is visible.
const THUMB_PREFETCH_RADIUS: usize = 12;
/// Pixels of horizontal filmstrip travel per wheel line.
const FILMSTRIP_WHEEL_STEP: f32 = 60.0;
/// Upper bound on filmstrip thumbnails held in GPU textures (256 x 128x128x4
/// is at most 16 MiB; the CPU LRU keeps the pixels for instant re-upload).
const MAX_GPU_THUMB_TEXTURES: usize = 256;

/// View transforms shared by the R/L/H/V keys and the HUD buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewAction {
    RotateClockwise,
    RotateCounterClockwise,
    FlipHorizontal,
    FlipVertical,
}

/// Action attached to each native context-menu entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    OpenFile,
    Reveal,
    CopyImage,
    CopyPath,
    SetWallpaper,
    Delete,
    RotateCw,
    RotateCcw,
    FlipH,
    FlipV,
    Topmost,
    Info,
    Filmstrip,
    RegisterAssoc,
    UnregisterAssoc,
    OpenConfig,
}

/// Events delivered from background decode workers to the winit event loop.
pub enum AppEvent {
    /// A decoded asset (or a decode error) from the prefetch pool.
    AssetReady(ReadyAsset),
    /// A directory listing produced by a background scan. `watcher` is only
    /// present for the initial mount of a directory (and only when watching
    /// succeeded); rescans triggered by the watcher leave it `None`.
    DirectoryScanned {
        scan_id: u64,
        dir: PathBuf,
        result: Result<Vec<PathBuf>, String>,
        /// Metadata of the explicitly opened path, probed on the scan thread so
        /// the UI thread never blocks on a slow disk. A folder whose name ends
        /// in an image extension reaches `open_file` first; this probe lets the
        /// UI switch to folder mode without a blocking metadata call.
        target: TargetProbe,
        watcher: Option<DirectoryWatcher>,
        watch_error: Option<String>,
    },
    /// A background metadata probe for a path that is not obviously an image
    /// (folders, or files with an unknown extension). `token` guards against
    /// stale results after another open request.
    PathProbed {
        token: u64,
        path: PathBuf,
        is_dir: bool,
    },
    /// The directory watcher saw a debounced change and a rescan is needed.
    DirectoryChanged,
    /// A thumbnail (or thumbnail error) from the filmstrip worker.
    ThumbnailReady(ThumbEvent),
    /// EXIF metadata + histogram for the information panel.
    InfoReady(Box<InfoReady>),
    /// A second process asked the running single instance to open a path.
    OpenPath(PathBuf),
    /// A second process asked the running single instance to show its window.
    Activate,
}

struct PendingAsset {
    path: PathBuf,
    asset: Arc<ImageAsset>,
    decode_time: Duration,
}

/// Metadata computed on a background thread for the information panel.
pub struct InfoReady {
    token: u64,
    path: PathBuf,
    frame: usize,
    exif: ExifSummary,
    histogram: Option<Histogram>,
}

/// One uploaded filmstrip thumbnail and the path it was produced for.
struct ThumbTexture {
    path: PathBuf,
    handle: egui::TextureHandle,
    size: (u32, u32),
}

/// Result of probing the explicitly opened path on the scan thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct TargetProbe {
    exists: bool,
    is_dir: bool,
}

/// Owned snapshot of everything the HUD displays for the current canvas image.
/// Built before the egui pass so the HUD closure only borrows this local value
/// (plus `Strings` and `dark_mode`).
struct HudData {
    file_name: String,
    image_size: (u32, u32),
    display_size: (u32, u32),
    zoom_percent: f64,
    index: usize,
    count: usize,
    frame: Option<(usize, usize)>,
    playing: bool,
    animated: bool,
    rotation: u8,
    flipped: bool,
    can_previous: bool,
    can_next: bool,
    fullscreen: bool,
    filmstrip: bool,
}

impl HudData {
    fn info(&self) -> HudInfo<'_> {
        HudInfo {
            file_name: &self.file_name,
            image_size: self.image_size,
            display_size: self.display_size,
            zoom_percent: self.zoom_percent,
            index: self.index,
            count: self.count,
            frame: self.frame,
            playing: self.playing,
            animated: self.animated,
            rotation: self.rotation,
            flipped: self.flipped,
            can_previous: self.can_previous,
            can_next: self.can_next,
            fullscreen: self.fullscreen,
            filmstrip: self.filmstrip,
        }
    }
}

/// Which background directory scan is currently in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanKind {
    Idle,
    /// Opening a folder: scan, then mount the listing and show the first image.
    InitialFolder,
    /// Opening a file: scan its parent to mount the neighbouring images.
    InitialFile,
    /// The watcher reported a change; rescan to reconcile the listing.
    Rescan,
}

pub struct WinPicApp {
    current_file: Option<PathBuf>,
    hovered_file: bool,
    dark_mode: bool,
    strings: Strings,
    scan_error: bool,
    empty_directory: bool,

    window: Option<Arc<Window>>,
    render_ctx: Option<RenderContext>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,

    /// Start of the process, used for cold-start diagnostics.
    process_start: Instant,
    startup_elapsed_ms: Option<f64>,

    proxy: EventLoopProxy<AppEvent>,
    pool: AssetPool,
    generation: u64,
    pending_decode: bool,
    pending_asset: Option<PendingAsset>,
    loading_error: Option<String>,
    load_started: Instant,

    /// Current directory listing (natural-sorted, supported extensions only).
    directory: Option<Arc<[PathBuf]>>,
    /// Directory the listing/watcher belong to.
    directory_dir: Option<PathBuf>,
    index: usize,
    scan_seq: u64,
    scan_target: Option<PathBuf>,
    scan_kind: ScanKind,
    rescan_pending: bool,
    watcher: Option<DirectoryWatcher>,
    /// True while the initial folder scan is still running (no image yet).
    scanning: bool,
    /// Remaining auto-skip attempts when opening a folder whose first entries
    /// fail to decode. Zero during normal navigation.
    auto_skip_remaining: usize,

    current_asset: Option<Arc<ImageAsset>>,
    /// Path of the asset that is actually on the GPU/canvas right now (may
    /// lag behind `current_file` while a new file is still decoding).
    displayed_path: Option<PathBuf>,
    /// Index of the displayed asset in the mounted listing (matches `displayed_path`).
    displayed_index: usize,
    playback: Playback,
    /// True while the window is occluded/hidden (platform reported).
    occluded: bool,
    was_hidden: bool,
    modifiers: ModifiersState,

    camera: Option<Camera2D>,
    fit_mode: bool,
    cursor: Option<Point>,
    drag_last: Option<Point>,
    last_click: Option<(Instant, Point)>,
    last_frame_time: Instant,
    was_animating: bool,

    /// Floating HUD state (fade in/out, hover keep-alive).
    hud: Hud,
    /// Last cursor position seen by the HUD activity tracker (physical pixels).
    hud_cursor: Option<(f64, f64)>,
    /// Logical rectangles of the HUD areas drawn in the last frame (top, bottom).
    /// Used to gate pointer input so clicks/wheel over the HUD never reach the canvas.
    hud_rects: [Option<egui::Rect>; 2],
    /// Window is currently borderless fullscreen (F11 / Enter).
    fullscreen: bool,
    /// Guards stale background metadata probes; bumped by every open request.
    probe_seq: u64,

    /// Persistent user preferences (language/theme/single instance/wheel).
    config: Config,
    /// Keeps the single-instance mutex alive for the whole process lifetime.
    _single_instance: Option<SingleInstance>,
    /// Window is kept above other windows (context menu toggle).
    topmost: bool,
    /// Lightweight auto-dismissing operation feedback.
    toast: ToastQueue,
    /// Toggleable image information panel (I key / context menu).
    info_panel: InfoPanel,
    /// File size cached when the info panel is opened (avoids per-frame I/O).
    info_file_size: Option<u64>,
    /// Path the cached file size belongs to.
    info_file_size_path: Option<PathBuf>,
    /// Path whose last recycle-bin move failed with a sharing violation; the
    /// context menu then offers a retry entry.
    delete_retry_path: Option<PathBuf>,

    /// Thumbnail filmstrip overlay (T key / context menu / HUD button).
    filmstrip: Filmstrip,
    /// Logical rectangle of the filmstrip card drawn last frame.
    filmstrip_rect: Option<egui::Rect>,
    /// Background thumbnail worker (filmstrip only).
    thumbs: ThumbnailService,
    /// Uploaded thumbnails aligned with the mounted listing by index.
    thumb_textures: Vec<Option<ThumbTexture>>,
    /// Indices whose GPU thumbnail is uploaded, least-recently-used first.
    /// Capped at [`MAX_GPU_THUMB_TEXTURES`]; textures scrolled far away are
    /// released and re-uploaded from the worker's CPU LRU when needed again.
    thumb_lru: Vec<usize>,
    /// Paths last handed to the thumbnail worker (avoids redundant set_window).
    thumb_window: Vec<PathBuf>,
    /// Cells the filmstrip drew last frame (scrolled-into-view items get
    /// thumbnails even when they are far from the current image).
    filmstrip_visible: Option<std::ops::Range<usize>>,
    /// EXIF metadata of the file the information panel is showing.
    info_exif: Option<(PathBuf, ExifSummary)>,
    /// Histogram of the frame the information panel is showing.
    info_histogram: Option<(PathBuf, usize, Histogram)>,
    /// (path, frame) last requested from the metadata worker.
    info_requested: Option<(PathBuf, usize)>,
    /// Guards stale metadata results.
    info_seq: u64,

    first_frame_logged: bool,
}

impl WinPicApp {
    pub fn new(
        initial_file: Option<PathBuf>,
        proxy: EventLoopProxy<AppEvent>,
        process_start: Instant,
        config: Config,
        single_instance: Option<SingleInstance>,
    ) -> Self {
        let app_new_start = Instant::now();
        let lang = config.resolve_language();
        let strings = Strings::for_lang(lang);
        let dark_mode = config.resolve_dark_mode();

        let egui_ctx = egui::Context::default();
        configure_egui_style(&egui_ctx, dark_mode);
        load_windows_cjk_font(&egui_ctx);

        // `EventLoopProxy` is `Send` but not `Sync` on Windows; the pool calls its
        // callback from several worker threads, so guard it with a mutex.
        let pool_proxy = std::sync::Mutex::new(proxy.clone());
        let pool = AssetPool::new(PoolConfig::default(), move |event| {
            let CacheEvent::Ready(ready) = event;
            if let Ok(proxy) = pool_proxy.lock() {
                let _ = proxy.send_event(AppEvent::AssetReady(ready));
            }
        });

        // Thumbnail worker: one background thread, results posted to the event loop.
        let thumb_proxy = std::sync::Mutex::new(proxy.clone());
        let thumbs = ThumbnailService::new(
            crate::thumbs::DEFAULT_MAX_SIDE,
            crate::thumbs::DEFAULT_CAPACITY_BYTES,
            move |event| {
                if let Ok(proxy) = thumb_proxy.lock() {
                    let _ = proxy.send_event(AppEvent::ThumbnailReady(event));
                }
            },
        );

        let mut app = Self {
            current_file: None,
            hovered_file: false,
            dark_mode,
            strings,
            scan_error: false,
            empty_directory: false,
            window: None,
            render_ctx: None,
            egui_ctx,
            egui_state: None,
            process_start,
            startup_elapsed_ms: None,
            proxy,
            pool,
            generation: 0,
            pending_decode: false,
            pending_asset: None,
            loading_error: None,
            load_started: Instant::now(),
            directory: None,
            directory_dir: None,
            index: 0,
            scan_seq: 0,
            scan_target: None,
            scan_kind: ScanKind::Idle,
            rescan_pending: false,
            watcher: None,
            scanning: false,
            auto_skip_remaining: 0,
            current_asset: None,
            displayed_path: None,
            displayed_index: 0,
            playback: Playback::default(),
            occluded: false,
            was_hidden: false,
            modifiers: ModifiersState::empty(),
            camera: None,
            fit_mode: true,
            cursor: None,
            drag_last: None,
            last_click: None,
            last_frame_time: Instant::now(),
            was_animating: false,
            hud: Hud::new(),
            hud_cursor: None,
            hud_rects: [None, None],
            fullscreen: false,
            probe_seq: 0,
            config,
            _single_instance: single_instance,
            topmost: false,
            toast: ToastQueue::new(),
            info_panel: InfoPanel::new(),
            info_file_size: None,
            info_file_size_path: None,
            delete_retry_path: None,
            filmstrip: Filmstrip::new(),
            filmstrip_rect: None,
            thumbs,
            thumb_textures: Vec::new(),
            thumb_lru: Vec::new(),
            thumb_window: Vec::new(),
            filmstrip_visible: None,
            info_exif: None,
            info_histogram: None,
            info_requested: None,
            info_seq: 0,
            first_frame_logged: false,
        };

        // Fast-path boot: dispatch the target image decode before any window/GPU
        // setup so it overlaps with winit + wgpu initialization.
        let initial_file_requested = initial_file.is_some();
        if let Some(path) = initial_file {
            app.open_target(path);
        }

        let now = Instant::now();
        trace::log(format!(
            "boot: event-loop setup {:.1} ms; app state + font init {:.1} ms; boot complete at {:.1} ms (initial decode dispatched: {initial_file_requested})",
            app_new_start.duration_since(process_start).as_secs_f64() * 1000.0,
            now.duration_since(app_new_start).as_secs_f64() * 1000.0,
            now.duration_since(process_start).as_secs_f64() * 1000.0,
        ));

        app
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
        let name = self
            .current_file
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_owned);
        let title = match (&name, &self.directory) {
            (Some(name), Some(listing)) => format!(
                "{name} ({}/{}) - {}",
                self.index + 1,
                listing.len(),
                self.strings.app_title
            ),
            (Some(name), None) => format!("{name} - {}", self.strings.app_title),
            (None, Some(listing)) if !listing.is_empty() => {
                format!(
                    "({}/{}) - {}",
                    self.index + 1,
                    listing.len(),
                    self.strings.app_title
                )
            }
            _ => self.strings.app_title.to_owned(),
        };
        window.set_title(&title);
    }

    /// True when the window is hidden/occluded and animation should not run.
    fn window_hidden(&self) -> bool {
        if self.occluded {
            return true;
        }
        match &self.window {
            Some(window) => {
                window.is_minimized().unwrap_or(false) || !window.is_visible().unwrap_or(true)
            }
            None => true,
        }
    }

    /// Advances the animation by at most one frame when its deadline is due.
    /// Returns true when the displayed frame changed.
    fn advance_playback(&mut self, now: Instant) -> bool {
        let Some(asset) = self.current_asset.clone() else {
            return false;
        };
        if !self.playback.advance_due(&asset, now) {
            return false;
        }
        let frame_index = self.playback.frame();
        let Some(frame) = session::frame_image(&asset, frame_index) else {
            return false;
        };
        if trace::enabled() {
            trace::log(format!(
                "animation frame {}/{} due at {:.1} ms after process start",
                frame_index + 1,
                asset.frame_count(),
                self.process_start.elapsed().as_secs_f64() * 1000.0,
            ));
        }
        if let Some(render_ctx) = self.render_ctx.as_mut()
            && let Err(err) = render_ctx.set_frame(frame)
        {
            trace::log(format!("animation frame upload failed: {err}"));
        }
        true
    }

    fn handle_resize(&mut self, size: winit::dpi::PhysicalSize<u32>) {
        if let Some(render_ctx) = &mut self.render_ctx {
            render_ctx.resize(size);
        }
        if size.width > 0
            && size.height > 0
            && let Some(camera) = &mut self.camera
        {
            camera.set_viewport((size.width, size.height));
            // Stay fitted while the user is in Fit mode; keep relative view
            // position when in 1:1 / manual mode.
            if self.fit_mode {
                camera.fit_now();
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
            let before_center = camera.center();
            camera.pan_by(delta);
            self.drag_last = Some(current);
            self.fit_mode = camera.is_at_fit();
            // A real drag is not a click; don't let its press arm a double-click.
            let after_center = camera.center();
            if (after_center.x - before_center.x).abs() > 1e-9
                || (after_center.y - before_center.y).abs() > 1e-9
            {
                self.last_click = None;
            }
            if trace::enabled() {
                let center = camera.center();
                trace::log(format!(
                    "drag pan: delta=({:.1},{:.1}) -> zoom {:.2}%, center=({:.2},{:.2})",
                    delta.x,
                    delta.y,
                    camera.zoom_percent(),
                    center.x,
                    center.y,
                ));
            }
            self.request_redraw();
        }
    }

    fn handle_left_button(&mut self, state: ElementState) {
        if state == ElementState::Released {
            self.drag_last = None;
            if trace::enabled()
                && let Some(camera) = self.camera.as_ref()
            {
                trace::log(format!(
                    "pointer release: zoom {:.2}%, center=({:.2},{:.2})",
                    camera.zoom_percent(),
                    camera.center().x,
                    camera.center().y,
                ));
            }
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
            if trace::enabled()
                && let Some(camera) = self.camera.as_ref()
            {
                trace::log(format!(
                    "double-click at ({:.1},{:.1}) -> {}; zoom now {:.2}%, animating={}",
                    anchor.x,
                    anchor.y,
                    if go_actual { "1:1" } else { "Fit" },
                    camera.zoom_percent(),
                    camera.is_animating(),
                ));
            }
            // Start the animation clock at the user's action. Without this the
            // first frame after an idle period would see a huge dt and skip the
            // 120 ms transition entirely.
            self.last_frame_time = Instant::now();
            self.request_redraw();
            return;
        }

        if trace::enabled() {
            trace::log(format!(
                "pointer down at ({:.1},{:.1}); drag armed",
                anchor.x, anchor.y
            ));
        }
        self.last_click = Some((now, anchor));
        self.drag_last = Some(anchor);
    }

    fn handle_wheel(&mut self, delta: MouseScrollDelta) {
        if self.camera.is_none() {
            return;
        }
        self.hud.notify_activity(Instant::now());
        if self.config.wheel == WheelMode::Navigate {
            // Navigate mode: one wheel notch moves one image; horizontal
            // scrolling or pixel deltas are converted to a direction.
            let steps = match delta {
                MouseScrollDelta::LineDelta(_, y) => y as i32,
                MouseScrollDelta::PixelDelta(pos) => {
                    let y = pos.y;
                    if y > 0.0 {
                        1
                    } else if y < 0.0 {
                        -1
                    } else {
                        0
                    }
                }
            };
            if steps != 0 {
                self.navigate_relative(-steps);
            }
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
            let trace_on = trace::enabled();
            let before = trace_on.then(|| camera.screen_to_image(anchor));
            camera.zoom_at(anchor, factor);
            let fit_mode = camera.is_at_fit();
            if let Some(before) = before {
                let after = camera.screen_to_image(anchor);
                trace::log(format!(
                    "wheel zoom: anchor=({:.1},{:.1}) factor={:.3} -> zoom {:.2}%; image point under cursor ({:.3},{:.3}) -> ({:.3},{:.3})",
                    anchor.x,
                    anchor.y,
                    factor,
                    camera.zoom_percent(),
                    before.x,
                    before.y,
                    after.x,
                    after.y,
                ));
            }
            self.fit_mode = fit_mode;
        }
        self.last_click = None;
        self.request_redraw();
    }

    fn handle_key(&mut self, key_event: &KeyEvent) {
        if self.modifiers.control_key() && !self.modifiers.alt_key() && !self.modifiers.super_key()
        {
            if let Key::Character(character) = &key_event.logical_key
                && !key_event.repeat
            {
                match character.to_ascii_lowercase().as_str() {
                    "c" if self.modifiers.shift_key() => self.copy_current_path(),
                    "c" => self.copy_displayed_image(),
                    "o" => self.open_file_dialog(),
                    _ => {}
                }
            }
            return;
        }
        // Shortcuts only act on the bare key: Alt/Super combinations are left
        // alone so they can keep their usual meaning.
        let modified = self.modifiers.alt_key() || self.modifiers.super_key();
        if modified {
            return;
        }
        // Any bare shortcut counts as user activity: wake the HUD so the
        // new state (index, zoom, transform) is visible, then let it fade.
        self.hud.notify_activity(Instant::now());
        if !key_event.repeat {
            match &key_event.logical_key {
                Key::Named(NamedKey::F11) => {
                    self.toggle_fullscreen();
                    return;
                }
                Key::Named(NamedKey::Enter) => {
                    self.toggle_fullscreen();
                    return;
                }
                _ => {}
            }
        }
        match &key_event.logical_key {
            Key::Named(NamedKey::ArrowLeft) => {
                self.navigate_relative(-1);
                return;
            }
            Key::Named(NamedKey::ArrowRight) => {
                self.navigate_relative(1);
                return;
            }
            Key::Named(NamedKey::Home) if !key_event.repeat => {
                if self.directory.is_some() {
                    self.auto_skip_remaining = 0;
                    self.navigate_to(0);
                }
                return;
            }
            Key::Named(NamedKey::End) if !key_event.repeat => {
                if let Some(len) = self.directory.as_ref().map(|listing| listing.len())
                    && len > 0
                {
                    self.auto_skip_remaining = 0;
                    self.navigate_to(len - 1);
                }
                return;
            }
            Key::Named(NamedKey::Space) if !key_event.repeat => {
                self.toggle_playback();
                return;
            }
            Key::Named(NamedKey::Delete) if !key_event.repeat => {
                self.delete_current_file();
                return;
            }
            _ => {}
        }

        let Key::Character(character) = &key_event.logical_key else {
            return;
        };
        if self.camera.is_none()
            && !matches!(
                character.as_str(),
                "a" | "A" | "d" | "D" | "i" | "I" | "t" | "T"
            )
        {
            return;
        }
        let anchor = self.center_screen();

        match character.as_str() {
            "a" | "A" if !key_event.repeat => {
                self.navigate_relative(-1);
            }
            "d" | "D" if !key_event.repeat => {
                self.navigate_relative(1);
            }
            "." if !key_event.repeat => {
                self.step_playback(1);
            }
            "," if !key_event.repeat => {
                self.step_playback(-1);
            }
            " " if !key_event.repeat => {
                self.toggle_playback();
            }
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
            "r" | "R" if !key_event.repeat => {
                self.apply_view_transform(ViewAction::RotateClockwise);
            }
            "l" | "L" if !key_event.repeat => {
                self.apply_view_transform(ViewAction::RotateCounterClockwise);
            }
            "h" | "H" if !key_event.repeat => {
                self.apply_view_transform(ViewAction::FlipHorizontal);
            }
            "v" | "V" if !key_event.repeat => {
                self.apply_view_transform(ViewAction::FlipVertical);
            }
            "i" | "I" if !key_event.repeat => {
                self.toggle_info_panel();
            }
            "t" | "T" if !key_event.repeat => {
                self.toggle_filmstrip();
            }
            _ => {}
        }

        if !key_event.repeat && matches!(character.as_str(), "0" | "1") {
            self.last_frame_time = Instant::now();
        }

        if trace::enabled()
            && !(key_event.repeat && matches!(character.as_str(), "0" | "1"))
            && matches!(
                character.as_str(),
                "0" | "1"
                    | "+"
                    | "="
                    | "-"
                    | "_"
                    | "a"
                    | "A"
                    | "d"
                    | "D"
                    | "."
                    | ","
                    | "r"
                    | "R"
                    | "l"
                    | "L"
                    | "h"
                    | "H"
                    | "v"
                    | "V"
            )
            && let Some(camera) = self.camera.as_ref()
        {
            trace::log(format!(
                "key '{}': zoom {:.2}%, fit_mode={}, animating={}",
                character,
                camera.zoom_percent(),
                self.fit_mode,
                camera.is_animating(),
            ));
        }
    }

    /// Applies a non-destructive view transform (R/L/H/V) to the camera.
    ///
    /// The camera itself keeps Fit mode when it was fitted before the change
    /// and preserves the zoom/center mapping otherwise; the app only mirrors
    /// the Fit flag and schedules a redraw.
    fn apply_view_transform(&mut self, action: ViewAction) {
        let Some(camera) = self.camera.as_mut() else {
            return;
        };
        match action {
            ViewAction::RotateClockwise => camera.rotate_clockwise(),
            ViewAction::RotateCounterClockwise => camera.rotate_counter_clockwise(),
            ViewAction::FlipHorizontal => camera.flip_horizontal(),
            ViewAction::FlipVertical => camera.flip_vertical(),
        }
        let fit = camera.is_at_fit();
        self.fit_mode = fit;
        let transform = camera.transform();
        let zoom = camera.zoom_percent();
        let center = camera.center();
        trace::log(format!(
            "view transform: rotation={} flipped={} zoom={zoom:.2}% fit_mode={fit} center=({:.2},{:.2})",
            transform.rotation(),
            transform.flipped(),
            center.x,
            center.y,
        ));
        self.request_redraw();
    }

    /// F11 / Enter: toggles borderless fullscreen on the current monitor.
    fn toggle_fullscreen(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        // Query the real window state so an OS-initiated change cannot
        // desynchronise the HUD's fullscreen indicator.
        let entering = window.fullscreen().is_none();
        self.fullscreen = entering;
        if entering {
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            window.set_fullscreen(None);
        }
        trace::log(format!("fullscreen: {}", self.fullscreen));
        self.request_redraw();
    }

    /// Esc: leaves fullscreen first; otherwise closes the window.
    fn handle_escape(&mut self, event_loop: &ActiveEventLoop) {
        if self.info_panel.is_visible() {
            self.info_panel.close();
            self.request_redraw();
            return;
        }
        let in_fullscreen = self
            .window
            .as_ref()
            .is_some_and(|window| window.fullscreen().is_some());
        if in_fullscreen {
            self.toggle_fullscreen();
        } else if self.fullscreen {
            // The window already left fullscreen on its own; only resync the
            // flag so the next Esc closes the window.
            self.fullscreen = false;
            self.request_redraw();
        } else {
            event_loop.exit();
        }
    }

    fn render_frame(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let frame_start = Instant::now();

        // A worker may have finished before the window / GPU existed; apply the
        // decoded image before building the UI so there is no loading flash.
        self.try_apply_pending_asset();
        let applied = Instant::now();

        // Advance the animation before building the UI so the frame drawn in
        // this pass is the one due now (static images never reach the upload).
        let playback_now = Instant::now();
        if !self.window_hidden() {
            self.advance_playback(playback_now);
        }

        // Advance the 120ms Fit <-> 1:1 transition, if any.
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last_frame_time);
        self.last_frame_time = now;
        let was_animating = self.was_animating;
        if let Some(camera) = self.camera.as_mut() {
            camera.tick(dt);
        }
        let is_animating = self
            .camera
            .as_ref()
            .is_some_and(|camera| camera.is_animating());
        if was_animating
            && !is_animating
            && let Some(camera) = self.camera.as_ref()
        {
            trace::log(format!(
                "camera animation finished: zoom {:.2}%, center=({:.2},{:.2})",
                camera.zoom_percent(),
                camera.center().x,
                camera.center().y,
            ));
        }
        self.was_animating = is_animating;

        let raw_input = {
            let Some(egui_state) = self.egui_state.as_mut() else {
                return;
            };
            egui_state.take_egui_input(&window)
        };
        let has_image = self.camera.is_some();
        if !has_image {
            self.hud_rects = [None, None];
        }
        let hud_now = Instant::now();
        let hud_hidden = self.window_hidden() || !has_image;
        self.hud.tick(hud_now, hud_hidden);
        self.toast.tick(hud_now);
        let mut hud = std::mem::take(&mut self.hud);
        let mut toast = std::mem::take(&mut self.toast);
        let hud_info = self.hud_info();
        // The panel state is still on `self` here; `info_panel` is taken below.
        self.refresh_info_file_size();
        self.sync_thumb_textures();
        self.refresh_info_metadata();
        let info_rows = if self.info_panel.is_visible() {
            self.info_rows()
        } else {
            Vec::new()
        };
        let mut info_panel = std::mem::take(&mut self.info_panel);
        let mut hud_output = HudOutput::default();
        // Filmstrip snapshot: only while an image is on screen. `sync_thumb_textures`
        // already uploaded cached thumbnails and queued the missing ones.
        let filmstrip_listing = if has_image && self.filmstrip.is_visible() {
            self.directory.clone()
        } else {
            None
        };
        if !has_image {
            self.filmstrip_rect = None;
        }
        let filmstrip_current = self.displayed_index;
        // The filmstrip itself is taken out of `self` while drawing; the lookup
        // closure only reads the texture vector and the worker's failure cache
        // for the cells that are actually visible.
        let thumb_textures = &self.thumb_textures;
        let thumbs = &self.thumbs;
        let listing_for_failures = filmstrip_listing.as_deref();
        let thumb_lookup = |index: usize| -> ThumbLookup {
            match thumb_textures.get(index).and_then(|entry| entry.as_ref()) {
                Some(texture) => ThumbLookup {
                    texture: Some(texture.handle.id()),
                    size: Some(texture.size),
                    failed: false,
                },
                None => ThumbLookup {
                    failed: listing_for_failures
                        .and_then(|listing| listing.get(index))
                        .is_some_and(|path| thumbs.failure(path).is_some()),
                    ..ThumbLookup::default()
                },
            }
        };
        let histogram = self
            .info_histogram
            .as_ref()
            .filter(|(path, _, _)| {
                self.displayed_path
                    .as_deref()
                    .is_some_and(|current| paths_equal(current, path))
            })
            .map(|(_, _, histogram)| histogram.clone());
        let dark_mode = self.dark_mode;
        let strings = self.strings;
        let filmstrip_visible = self.filmstrip.is_visible();
        let mut filmstrip = std::mem::take(&mut self.filmstrip);
        let mut filmstrip_output = FilmstripOutput::default();
        let full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            if !has_image {
                self.draw_placeholder_ui(ui);
            } else {
                if let Some(info) = hud_info.as_ref() {
                    hud_output = hud.show(ui.ctx(), &info.info(), &strings, dark_mode, hud_now);
                }
                if let Some(listing) = filmstrip_listing.as_deref() {
                    filmstrip_output = filmstrip.show(
                        ui.ctx(),
                        listing,
                        filmstrip_current,
                        dark_mode,
                        &thumb_lookup,
                    );
                }
                // No egui widget may keep keyboard focus: the HUD is
                // click-only, and a stale focus would make egui consume
                // every following shortcut key.
                ui.ctx().memory_mut(|memory| memory.stop_text_input());
            }
            // The information panel and the toast are independent of the
            // HUD fade: they can show on error/empty pages too.
            info_panel.show(
                ui.ctx(),
                strings.info_title,
                &info_rows,
                histogram.as_ref(),
                strings.info_histogram,
                dark_mode,
            );
            if toast.is_visible() {
                // Keep toasts clear of the filmstrip card when it is on screen.
                let toast_offset = if has_image && filmstrip_visible {
                    crate::ui::filmstrip::BOTTOM_OFFSET + crate::ui::filmstrip::CARD_HEIGHT + 8.0
                } else {
                    crate::ui::toast::BOTTOM_OFFSET
                };
                toast.show(ui.ctx(), dark_mode, hud_now, toast_offset);
            }
        });
        self.filmstrip = filmstrip;
        self.hud = hud;
        self.toast = toast;
        self.info_panel = info_panel;
        self.hud_rects = hud_output.rects;
        self.filmstrip_rect = filmstrip_output.rect;
        let previous_visible = self.filmstrip_visible.clone();
        self.filmstrip_visible = filmstrip_output.visible_range.clone();
        if self.filmstrip_visible != previous_visible {
            // The strip scrolled: request the newly visible cells right away.
            // Without this a single wheel event would leave `…` placeholders
            // until the next input event triggered another frame.
            self.sync_thumb_textures();
            self.request_redraw();
        }
        if let Some(index) = filmstrip_output.clicked
            && self
                .directory
                .as_ref()
                .is_some_and(|listing| index < listing.len())
        {
            self.auto_skip_remaining = 0;
            self.navigate_to(index);
        }
        if let Some(action) = hud_output.action {
            self.apply_hud_action(action);
        }
        let ui_done = Instant::now();

        if self.startup_elapsed_ms.is_none() {
            self.startup_elapsed_ms = Some(self.process_start.elapsed().as_secs_f64() * 1000.0);
        }

        let (Some(egui_state), Some(render_ctx)) =
            (self.egui_state.as_mut(), self.render_ctx.as_mut())
        else {
            return;
        };

        let outcome = render_ctx.render_egui(
            &window,
            &self.egui_ctx,
            egui_state,
            full_output,
            self.camera.as_ref(),
        );
        let rendered = Instant::now();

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
            trace::log(format!(
                "first frame with image presented {:.1} ms after process start (frame began at {:.1} ms; apply {:.1} ms, egui UI {:.1} ms, GPU render/present {:.1} ms)",
                elapsed,
                frame_start.duration_since(self.process_start).as_secs_f64() * 1000.0,
                applied.duration_since(frame_start).as_secs_f64() * 1000.0,
                ui_done.duration_since(applied).as_secs_f64() * 1000.0,
                rendered.duration_since(ui_done).as_secs_f64() * 1000.0,
            ));
        }

        // Keep repainting while the short Fit/1:1 transition is running; the
        // animation clock is driven by `WaitUntil` in `about_to_wait`.
        let camera_animating = self
            .camera
            .as_ref()
            .is_some_and(|camera| camera.is_animating());
        if camera_animating {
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
                                egui::RichText::new(if self.scan_error {
                                    self.strings.scan_error_title
                                } else {
                                    self.strings.error_title
                                })
                                .size(22.0)
                                .color(egui::Color32::from_rgb(248, 113, 113)),
                            );
                            ui.add_space(8.0);
                            if let Some(error) = &self.loading_error {
                                // Long paths/OS messages must wrap on narrow windows.
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(error).size(13.0).color(sub_color),
                                    )
                                    .wrap(),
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
                                egui::RichText::new(if self.scanning {
                                    self.strings.scanning_label
                                } else {
                                    self.strings.loading_label
                                })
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
                        } else if self.empty_directory {
                            ui.label(
                                egui::RichText::new(self.strings.empty_directory_title)
                                    .size(22.0)
                                    .color(title_color),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new(self.strings.empty_directory_sub)
                                    .size(13.0)
                                    .color(sub_color),
                            );
                            if let Some(dir) = &self.directory_dir {
                                ui.add_space(14.0);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(format!(
                                            "{}{}",
                                            self.strings.current_file_label,
                                            dir.display()
                                        ))
                                        .size(12.0)
                                        .color(sub_color),
                                    )
                                    .wrap(),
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
                            ui.label(egui::RichText::new(status_text).size(11.5).color(sub_color));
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

        let resumed_start = Instant::now();
        let attrs = Window::default_attributes()
            .with_title(self.strings.app_title)
            .with_inner_size(LogicalSize::new(1120.0, 720.0))
            .with_min_inner_size(LogicalSize::new(420.0, 320.0));

        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .expect("Failed to create main window"),
        );
        let window_created = Instant::now();

        window_ext::configure_native_window(&window, self.dark_mode);

        let render_ctx =
            RenderContext::new(window.clone(), self.dark_mode).expect("Failed to init wgpu");
        let render_ctx_created = Instant::now();

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            Some(render_ctx.device.limits().max_texture_dimension_2d as usize),
        );
        let egui_state_created = Instant::now();

        self.window = Some(window);
        self.render_ctx = Some(render_ctx);
        self.egui_state = Some(egui_state);
        self.update_window_title();
        self.last_frame_time = Instant::now();

        trace::log(format!(
            "resumed at {:.1} ms: create_window {:.1} ms, RenderContext::new {:.1} ms, egui_state {:.1} ms",
            resumed_start
                .duration_since(self.process_start)
                .as_secs_f64()
                * 1000.0,
            window_created.duration_since(resumed_start).as_secs_f64() * 1000.0,
            render_ctx_created
                .duration_since(window_created)
                .as_secs_f64()
                * 1000.0,
            egui_state_created
                .duration_since(render_ctx_created)
                .as_secs_f64()
                * 1000.0,
        ));

        self.request_redraw();
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::AssetReady(ready) => {
                self.handle_asset_ready(ready);
                self.request_redraw();
            }
            AppEvent::DirectoryScanned {
                scan_id,
                dir,
                result,
                target,
                watcher,
                watch_error,
            } => {
                self.handle_directory_scanned(scan_id, dir, result, target, watcher, watch_error);
                self.request_redraw();
            }
            AppEvent::PathProbed {
                token,
                path,
                is_dir,
            } => {
                if token == self.probe_seq {
                    if is_dir {
                        self.open_folder(path);
                    } else {
                        self.open_file(path);
                    }
                }
            }
            AppEvent::ThumbnailReady(event) => {
                self.handle_thumbnail_ready(event);
                self.request_redraw();
            }
            AppEvent::InfoReady(info) => {
                if info.token == self.info_seq {
                    self.info_exif = Some((info.path.clone(), info.exif));
                    if let Some(histogram) = info.histogram {
                        self.info_histogram = Some((info.path, info.frame, histogram));
                    }
                }
                self.request_redraw();
            }
            AppEvent::DirectoryChanged => {
                self.start_rescan();
            }
            AppEvent::OpenPath(path) => {
                // A second process forwarded a file/folder in single-instance mode.
                self.open_target(path);
            }
            AppEvent::Activate => {
                if let Some(window) = &self.window {
                    window.set_minimized(false);
                    window.focus_window();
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
        if let (Some(window), Some(egui_state)) = (self.window.as_ref(), self.egui_state.as_mut()) {
            let response = egui_state.on_window_event(window, &event);
            consumed = response.consumed;
            // egui-winit reports repaint=true for RedrawRequested itself. Acting on
            // that would schedule another redraw forever and pin the CPU at idle.
            if response.repaint && !matches!(&event, WindowEvent::RedrawRequested) {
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
                self.open_target(path.clone());
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = *occluded;
                if !*occluded && let Some(asset) = self.current_asset.clone() {
                    self.playback.rearm(&asset, Instant::now());
                }
                self.request_redraw();
            }
            WindowEvent::Focused(false) => {
                self.drag_last = None;
                self.last_click = None;
                self.modifiers = ModifiersState::empty();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } if key_event.state == ElementState::Pressed => {
                if let Key::Named(NamedKey::Escape) = key_event.logical_key {
                    if !key_event.repeat {
                        self.handle_escape(event_loop);
                    }
                    return;
                }
                if !consumed {
                    self.handle_key(key_event);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.pointer_over_filmstrip() {
                    self.handle_filmstrip_wheel(*delta);
                } else if !consumed && !self.pointer_over_hud() {
                    self.handle_wheel(*delta);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                // Any real pointer movement wakes the HUD (it fades out again
                // after 1.5 s of stillness). Movement over the HUD is still
                // forwarded to the canvas only when egui did not consume it.
                self.note_pointer_activity(*position);
                if !consumed {
                    self.handle_cursor_moved(*position);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                if !consumed && !self.pointer_over_hud() && !self.pointer_over_filmstrip() {
                    self.handle_left_button(*state);
                } else if *state == ElementState::Released {
                    self.drag_last = None;
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Back,
                ..
            } => {
                if !consumed && !self.pointer_over_hud() && !self.pointer_over_filmstrip() {
                    self.navigate_relative(-1);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Forward,
                ..
            } => {
                if !consumed && !self.pointer_over_hud() && !self.pointer_over_filmstrip() {
                    self.navigate_relative(1);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => {
                if !consumed && !self.pointer_over_hud() && !self.pointer_over_filmstrip() {
                    self.show_context_menu();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                ..
            } => {
                self.drag_last = None;
            }
            WindowEvent::CursorLeft { .. } => {
                // Keep the HUD alive only while the pointer is inside the window.
                self.hud_cursor = None;
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Static images, paused animations and hidden windows use a pure
        // `Wait` (zero wake-ups, ~0% CPU). Only a visible, playing animation
        // schedules a wake-up for its next frame.
        let hidden = self.window_hidden();
        if self.was_hidden && !hidden {
            // Shown again after being hidden/minimized: continue from the
            // current frame instead of catching up on missed deadlines.
            if let Some(asset) = self.current_asset.clone() {
                self.playback.rearm(&asset, Instant::now());
            }
            trace::log(format!(
                "window shown again at {:.1} ms: animation clock re-armed",
                self.process_start.elapsed().as_secs_f64() * 1000.0,
            ));
        } else if !self.was_hidden && hidden {
            trace::log(format!(
                "window hidden at {:.1} ms: animation clock paused",
                self.process_start.elapsed().as_secs_f64() * 1000.0,
            ));
        }
        self.was_hidden = hidden;
        let now = Instant::now();
        let due_now = !hidden
            && self.playback.is_playing()
            && self.current_asset.as_ref().is_some_and(|a| a.is_animated())
            && self
                .playback
                .next_frame_at()
                .is_some_and(|deadline| deadline <= now);
        if due_now {
            // `WaitUntil` only wakes the loop; a redraw has to be requested
            // explicitly so the due frame is uploaded and painted.
            self.request_redraw();
        }
        let playback_deadline = if hidden {
            None
        } else {
            self.playback.next_frame_at().filter(|_| {
                self.playback.is_playing()
                    && self.current_asset.as_ref().is_some_and(|a| a.is_animated())
            })
        };
        // The HUD wakes the loop while it fades in/out and once when its idle
        // timeout elapses; after it is fully hidden it returns `None` and the
        // loop falls back to a pure `Wait` (zero wake-ups, ~0% CPU).
        let hud_hidden = hidden || self.camera.is_none();
        let hud_deadline = self.hud.next_deadline(now, hud_hidden);
        let toast_deadline = self.toast.next_deadline(now);
        let hud_due_now = hud_deadline.is_some_and(|deadline| deadline <= now)
            || toast_deadline.is_some_and(|deadline| deadline <= now);
        if hud_due_now {
            self.request_redraw();
        }
        // A deadline that already passed must not be handed back to the loop:
        // `WaitUntil(past)` would wake immediately and spin until the redraw is
        // serviced (or longer if the window is being throttled). The pending
        // redraw request drives the next frame instead.
        if due_now || hud_due_now {
            event_loop.set_control_flow(ControlFlow::Wait);
            if self.pending_asset.is_some() && self.window.is_some() {
                self.request_redraw();
            }
            return;
        }
        let deadline = [playback_deadline, hud_deadline, toast_deadline]
            .into_iter()
            .flatten()
            .min();
        match deadline {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }

        // Safety net in case a decode result arrived before the window existed.
        if self.pending_asset.is_some() && self.window.is_some() {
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

/// Writes `image` as a PNG into the per-user temp directory so Windows can use
/// it as a desktop wallpaper when the original file cannot be passed directly
/// (GIF/WebP source or a rotated/flipped view). The file is intentionally left
/// behind: Windows keeps the path as the current wallpaper source.
fn write_wallpaper_png(image: &crate::decoder::DecodedImage) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("WinPic");
    std::fs::create_dir_all(&dir)
        .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
    // Alternate between two file names: some Windows versions do not refresh
    // the desktop when `SetWallpaper` receives the same path as last time.
    // The first write in a process picks the older of the two files, so a
    // fresh process never overwrites the path the previous process just set.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!(
        "wallpaper-{}.png",
        (wallpaper_start_slot(&dir) + serial) % 2
    ));
    image::save_buffer_with_format(
        &path,
        &image.rgba,
        image.width,
        image.height,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    Ok(path)
}

/// Chooses which of the two wallpaper files the first write of this process
/// should target. When both exist it picks the older one; when only one exists
/// it picks the missing slot (the existing file may be the current wallpaper);
/// when neither exists it picks slot 0. The other process may have set the
/// newer file as the current wallpaper, and Windows caches the desktop image by
/// path, so overwriting that file could leave the old picture on screen.
fn wallpaper_start_slot(dir: &Path) -> u32 {
    let modified = |slot: u32| -> Option<std::time::SystemTime> {
        std::fs::metadata(dir.join(format!("wallpaper-{slot}.png")))
            .and_then(|meta| meta.modified())
            .ok()
    };
    match (modified(0), modified(1)) {
        // Both exist: the older one is safe to overwrite.
        (Some(first), Some(second)) if first > second => 1,
        (Some(_), Some(_)) => 0,
        // Only one exists: that one may be the current wallpaper, pick the other.
        (Some(_), None) => 1,
        (None, Some(_)) => 0,
        (None, None) => 0,
    }
}

/// Formats a byte count for the information panel.
fn format_file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KiB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.2} MiB", value / (KIB * KIB))
    } else {
        format!("{:.2} GiB", value / (KIB * KIB * KIB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = format!(
            "winpic-wallpaper-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn touch(path: &Path, modified: SystemTime) {
        let file = std::fs::File::create(path).expect("create file");
        file.set_modified(modified).expect("set mtime");
    }

    #[test]
    fn wallpaper_start_slot_prefers_the_older_file_or_slot_zero() {
        let dir = temp_dir("slot");
        // Neither file exists: slot 0.
        assert_eq!(wallpaper_start_slot(&dir), 0);
        let now = SystemTime::now();
        let older = now - Duration::from_secs(60);
        // Only slot 1 exists: pick the missing slot 0.
        touch(&dir.join("wallpaper-1.png"), older);
        assert_eq!(wallpaper_start_slot(&dir), 0);
        // Slot 0 is newer than slot 1: start at the older slot 1.
        touch(&dir.join("wallpaper-0.png"), now);
        assert_eq!(wallpaper_start_slot(&dir), 1);
        // Slot 0 is older: start at slot 0.
        touch(
            &dir.join("wallpaper-0.png"),
            older - Duration::from_secs(60),
        );
        assert_eq!(wallpaper_start_slot(&dir), 0);
        // Only slot 0 exists: that path may be the current wallpaper, so the
        // first write of the next process must target slot 1.
        std::fs::remove_file(dir.join("wallpaper-1.png")).expect("remove");
        assert_eq!(wallpaper_start_slot(&dir), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
