//! Overlay assembly helpers: HUD, filmstrip, information panel, toast and the
//! thumbnail/metadata background workers.

use super::*;

/// Horizontal inset of the edge-navigation buttons from the window edges
/// (logical points).
const EDGE_NAV_MARGIN: f32 = 10.0;
/// Edge-navigation button size (logical points): a tall pill at mid-height
/// on each side of the canvas.
const EDGE_NAV_WIDTH: f32 = 52.0;
const EDGE_NAV_HEIGHT: f32 = 168.0;
/// How far beyond the button rect the pointer may be for the button to
/// appear (the button itself is only hit-tested at its own rect).
const EDGE_NAV_HOVER_INFLATE: f32 = 16.0;

/// `(left, right)` edge-navigation button rects for a screen rect, in
/// logical points: vertically centred pills inset from both edges. On very
/// narrow windows the two rects can overlap; callers check left first.
fn edge_nav_zones(screen: egui::Rect) -> (egui::Rect, egui::Rect) {
    let height = EDGE_NAV_HEIGHT.min(screen.height());
    let top = screen.min.y + ((screen.height() - height) / 2.0).max(0.0);
    let left = egui::Rect::from_min_size(
        egui::pos2(screen.min.x + EDGE_NAV_MARGIN, top),
        egui::vec2(EDGE_NAV_WIDTH, height),
    );
    let right = egui::Rect::from_min_size(
        egui::pos2(screen.max.x - EDGE_NAV_MARGIN - EDGE_NAV_WIDTH, top),
        egui::vec2(EDGE_NAV_WIDTH, height),
    );
    (left, right)
}

impl WinPicApp {
    /// True when the pointer lies over the filmstrip card drawn last frame.
    /// Uses the last cursor event (physical pixels) and the card rectangle in
    /// logical points, like `pointer_over_hud`.
    pub(super) fn pointer_over_filmstrip(&self) -> bool {
        let (Some((x, y)), Some(window), Some(rect)) =
            (self.hud_cursor, self.window.as_ref(), self.filmstrip_rect)
        else {
            return false;
        };
        let scale = window.scale_factor();
        let pos = egui::pos2((x / scale) as f32, (y / scale) as f32);
        rect.contains(pos)
    }

    /// Screen rect in logical points (window size / scale factor), if a
    /// window exists yet.
    fn edge_nav_screen(&self) -> Option<egui::Rect> {
        let window = self.window.as_ref()?;
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;
        if scale <= 0.0 {
            return None;
        }
        Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(size.width as f32 / scale, size.height as f32 / scale),
        ))
    }

    /// `(can_previous, can_next)` for the edge-navigation buttons: only
    /// while an image is on the canvas (info panel closed, so its card does
    /// not sit under the right button).
    fn edge_nav_can_navigate(&self) -> (bool, bool) {
        if self.camera.is_none() || self.info_panel.is_visible() {
            return (false, false);
        }
        match self.directory.as_ref() {
            Some(listing) if !listing.is_empty() => {
                (self.index > 0, self.index + 1 < listing.len())
            }
            _ => (false, false),
        }
    }

    /// Navigation direction (`-1`/`+1`) when the live cursor (logical
    /// points) is inside a clickable edge-navigation button.
    fn edge_nav_direction_at(&self, pos: egui::Pos2) -> Option<i32> {
        let screen = self.edge_nav_screen()?;
        let (can_prev, can_next) = self.edge_nav_can_navigate();
        let (left, right) = edge_nav_zones(screen);
        if can_prev && left.contains(pos) {
            Some(-1)
        } else if can_next && right.contains(pos) {
            Some(1)
        } else {
            None
        }
    }

    /// True when the button(s) should be visible for pointer position `pos`
    /// (inside the hover-inflated zone of a side that can navigate).
    pub(super) fn edge_nav_hovered_at(&self, pos: egui::Pos2) -> bool {
        let Some(screen) = self.edge_nav_screen() else {
            return false;
        };
        let (can_prev, can_next) = self.edge_nav_can_navigate();
        if !can_prev && !can_next {
            return false;
        }
        let (left, right) = edge_nav_zones(screen);
        (can_prev && left.expand(EDGE_NAV_HOVER_INFLATE).contains(pos))
            || (can_next && right.expand(EDGE_NAV_HOVER_INFLATE).contains(pos))
    }

    /// Direction for a left-click at the live cursor, when it lands on an
    /// edge-navigation button. Uses the last cursor event (physical pixels)
    /// converted with the window scale, like `pointer_over_hud`.
    pub(super) fn edge_nav_direction_at_cursor(&self) -> Option<i32> {
        let (x, y) = self.hud_cursor?;
        let window = self.window.as_ref()?;
        let scale = window.scale_factor() as f32;
        if scale <= 0.0 {
            return None;
        }
        let pos = egui::pos2((x / f64::from(scale)) as f32, (y / f64::from(scale)) as f32);
        self.edge_nav_direction_at(pos)
    }

    /// Draws the hover-revealed left/right edge-navigation pills: hidden
    /// during normal viewing, shown (chevron on a translucent pill) only
    /// while the pointer is in the corresponding edge zone. Pure painter
    /// output — clicks are gated geometrically in the window-event handler
    /// (`edge_nav_direction_at_cursor`), so no egui widget takes focus.
    pub(super) fn draw_edge_nav(&self, ctx: &egui::Context) {
        let Some(pos) = ctx.input(|input| input.pointer.latest_pos()) else {
            return;
        };
        if self.camera.is_none() {
            return;
        }
        let Some(screen) = self.edge_nav_screen() else {
            return;
        };
        let (can_prev, can_next) = self.edge_nav_can_navigate();
        if !can_prev && !can_next {
            return;
        }
        let (left, right) = edge_nav_zones(screen);
        let painter = ctx.layer_painter(egui::LayerId::background());
        let paint = |rect: egui::Rect, previous: bool| {
            painter.rect_filled(
                rect,
                egui::CornerRadius::same(12),
                egui::Color32::from_black_alpha(120),
            );
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(12),
                egui::Stroke::new(1.0, egui::Color32::from_white_alpha(70)),
                egui::StrokeKind::Inside,
            );
            let mid = rect.center();
            let points = if previous {
                vec![
                    egui::pos2(mid.x + 7.0, mid.y - 15.0),
                    egui::pos2(mid.x - 7.0, mid.y),
                    egui::pos2(mid.x + 7.0, mid.y + 15.0),
                ]
            } else {
                vec![
                    egui::pos2(mid.x - 7.0, mid.y - 15.0),
                    egui::pos2(mid.x + 7.0, mid.y),
                    egui::pos2(mid.x - 7.0, mid.y + 15.0),
                ]
            };
            painter.add(egui::Shape::line(
                points,
                egui::Stroke::new(2.5, egui::Color32::from_white_alpha(210)),
            ));
        };
        if can_prev && left.expand(EDGE_NAV_HOVER_INFLATE).contains(pos) {
            paint(left, true);
        }
        if can_next && right.expand(EDGE_NAV_HOVER_INFLATE).contains(pos) {
            paint(right, false);
        }
    }

    /// Scrolls the filmstrip with the wheel. Vertical wheel motion is mapped to
    /// horizontal scrolling (up/left = earlier images).
    pub(super) fn handle_filmstrip_wheel(&mut self, delta: MouseScrollDelta) {
        let before = self.filmstrip.offset();
        match delta {
            MouseScrollDelta::LineDelta(x, y) => {
                self.filmstrip.scroll_by((x - y) * FILMSTRIP_WHEEL_STEP);
            }
            MouseScrollDelta::PixelDelta(pos) => {
                self.filmstrip.scroll_by(((pos.x - pos.y) * 0.5) as f32);
            }
        }
        if self.filmstrip.offset() != before {
            self.request_redraw();
        }
    }

    /// Replaces the thumbnail worker's queue when the wanted window changed.
    pub(super) fn set_thumb_window(&mut self, desired: Vec<PathBuf>) {
        let unchanged = desired.len() == self.thumb_window.len()
            && desired
                .iter()
                .zip(self.thumb_window.iter())
                .all(|(a, b)| paths_equal(a, b));
        if unchanged {
            return;
        }
        self.thumb_window = desired.clone();
        self.thumbs.set_window(desired);
    }

    /// Keeps the filmstrip textures aligned with the mounted listing, uploads
    /// cached thumbnails and asks the worker for the missing ones around the
    /// current image. Runs on the UI thread but never decodes.
    pub(super) fn sync_thumb_textures(&mut self) {
        let Some(listing) = self.directory.clone() else {
            self.thumb_textures.clear();
            self.thumb_lru.clear();
            self.thumb_window.clear();
            self.filmstrip_visible = None;
            self.set_thumb_window(Vec::new());
            return;
        };
        // Rebuild the texture vector when the listing changed (insert/delete/
        // rescan), reusing textures by normalized path so surviving items keep
        // their GPU texture.
        let aligned = self.thumb_textures.len() == listing.len()
            && self
                .thumb_textures
                .iter()
                .zip(listing.iter())
                .all(|(texture, path)| {
                    texture
                        .as_ref()
                        .is_none_or(|texture| paths_equal(&texture.path, path))
                });
        if !aligned {
            let old = std::mem::take(&mut self.thumb_textures);
            let mut by_path: HashMap<PathKey, ThumbTexture> = HashMap::new();
            for texture in old.into_iter().flatten() {
                by_path.insert(PathKey::new(&texture.path), texture);
            }
            self.thumb_textures = listing
                .iter()
                .map(|path| by_path.remove(&PathKey::new(path)))
                .collect();
            // The LRU list only tracks which indices are loaded; the relative
            // order of surviving textures is rebuilt here.
            self.thumb_lru = self
                .thumb_textures
                .iter()
                .enumerate()
                .filter_map(|(index, texture)| texture.as_ref().map(|_| index))
                .collect();
        }
        if !self.filmstrip.is_visible() || listing.is_empty() {
            self.filmstrip_visible = None;
            self.set_thumb_window(Vec::new());
            return;
        }
        let current = self.index.min(listing.len() - 1);
        // Priority order: the current image, then its neighbours, then every
        // cell the filmstrip actually drew last frame (scrolled into view).
        let mut wanted = vec![current];
        for distance in 1..=THUMB_PREFETCH_RADIUS {
            if current >= distance {
                wanted.push(current - distance);
            }
            if current + distance < listing.len() {
                wanted.push(current + distance);
            }
        }
        if let Some(range) = self.filmstrip_visible.clone() {
            for index in range {
                if index < listing.len() && !wanted.contains(&index) {
                    wanted.push(index);
                }
            }
        }
        let mut desired = Vec::new();
        for &index in &wanted {
            if self.thumb_textures[index].is_none()
                && let Some(thumbnail) = self.thumbs.cached(&listing[index])
            {
                let thumbnail_rgba = thumbnail.rgba_bytes();
                let handle = self.egui_ctx.load_texture(
                    format!("winpic_thumb_{index}"),
                    egui::ColorImage::from_rgba_unmultiplied(
                        [thumbnail.width as usize, thumbnail.height as usize],
                        &thumbnail_rgba,
                    ),
                    egui::TextureOptions::LINEAR,
                );
                self.thumb_textures[index] = Some(ThumbTexture {
                    path: listing[index].clone(),
                    handle,
                    size: (thumbnail.width, thumbnail.height),
                });
            }
            if self.thumb_textures[index].is_some() {
                self.thumb_touch(index);
            } else if self.thumbs.failure(&listing[index]).is_none() {
                desired.push(listing[index].clone());
            }
        }
        self.enforce_thumb_texture_cap(current);
        self.set_thumb_window(desired);
    }

    /// Marks `index` as the most recently used uploaded thumbnail.
    pub(super) fn thumb_touch(&mut self, index: usize) {
        if let Some(position) = self.thumb_lru.iter().position(|&entry| entry == index) {
            self.thumb_lru.remove(position);
        }
        self.thumb_lru.push(index);
    }

    /// Releases GPU thumbnails beyond [`MAX_GPU_THUMB_TEXTURES`], keeping the
    /// cells around the current image and the ones currently on screen.
    pub(super) fn enforce_thumb_texture_cap(&mut self, current: usize) {
        let evicted = evict_thumb_indices(
            &mut self.thumb_lru,
            MAX_GPU_THUMB_TEXTURES,
            current,
            THUMB_PREFETCH_RADIUS,
            self.filmstrip_visible.as_ref(),
        );
        for index in evicted {
            if let Some(slot) = self.thumb_textures.get_mut(index) {
                *slot = None;
            }
        }
    }

    /// Starts a background EXIF/histogram computation for the information
    /// panel when the displayed file or frame changed. The UI thread never
    /// reads the file or scans pixels here.
    pub(super) fn refresh_info_metadata(&mut self) {
        if !self.info_panel.is_visible() {
            return;
        }
        let Some(path) = self
            .displayed_path
            .clone()
            .or_else(|| self.current_file.clone())
        else {
            return;
        };
        let asset = self.current_asset.clone();
        let playing = asset
            .as_ref()
            .is_some_and(|asset| asset.is_animated() && self.playback.is_playing());
        let frame = if playing {
            // While an animation plays, keep the last histogram computed for
            // this path instead of recomputing on every frame.
            self.info_histogram
                .as_ref()
                .filter(|(cached_path, _, _)| paths_equal(cached_path, &path))
                .map_or(0, |(_, frame, _)| *frame)
        } else {
            self.playback.frame()
        };
        let wanted = (path.clone(), frame);
        if self
            .info_requested
            .as_ref()
            .is_some_and(|(p, f)| paths_equal(p, &path) && *f == frame)
        {
            return;
        }
        self.info_requested = Some(wanted);
        self.info_seq = self.info_seq.wrapping_add(1);
        let token = self.info_seq;
        let proxy = self.proxy.clone();
        let spawn = std::thread::Builder::new()
            .name("winpic-info".to_owned())
            .spawn(move || {
                let exif = ExifSummary::from_path(&path);
                // GPU-only oversized images have no CPU asset; decode the
                // file here on the worker thread for the histogram instead
                // of blocking the UI thread.
                let decoded;
                let asset_ref = match &asset {
                    Some(asset) => Some(asset),
                    None => {
                        decoded = crate::decoder::decode_asset_file(&path)
                            .ok()
                            .map(std::sync::Arc::new);
                        decoded.as_ref()
                    }
                };
                let histogram = asset_ref.and_then(|asset| {
                    session::frame_image(asset, frame)
                        .map(crate::histogram::Histogram::from_decoded)
                });
                let _ = proxy.send_event(AppEvent::InfoReady(Box::new(InfoReady {
                    token,
                    path,
                    frame,
                    exif,
                    histogram,
                })));
            });
        if spawn.is_err() {
            self.info_requested = None;
        }
    }

    /// Refreshes the cached file size when the info panel is open and the
    /// displayed path changed. Only runs while the panel is visible, so normal
    /// navigation never touches the disk on the UI thread.
    pub(super) fn refresh_info_file_size(&mut self) {
        if !self.info_panel.is_visible() {
            return;
        }
        let path = self
            .displayed_path
            .clone()
            .or_else(|| self.current_file.clone());
        let unchanged = match (&path, &self.info_file_size_path) {
            (Some(path), Some(cached)) => paths_equal(path, cached),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return;
        }
        self.info_file_size = path
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|meta| meta.len());
        self.info_file_size_path = path;
    }

    /// Builds the localized key/value rows shown in the information panel.
    pub(super) fn info_rows(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        let Some(path) = self.displayed_path.as_ref().or(self.current_file.as_ref()) else {
            return rows;
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        rows.push((self.strings.info_file_name.to_owned(), name));
        rows.push((
            self.strings.info_path.to_owned(),
            path.display().to_string(),
        ));
        let ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_uppercase())
            .unwrap_or_else(|| self.strings.info_unknown.to_owned());
        rows.push((self.strings.info_format.to_owned(), ext));
        let info_dims = self
            .current_asset
            .as_ref()
            .map(|asset| asset.dimensions())
            .or_else(|| self.camera.as_ref().map(|camera| camera.image_size()));
        if let Some((width, height)) = info_dims {
            rows.push((
                self.strings.info_size.to_owned(),
                format!("{width} × {height}"),
            ));
            let asset = self.current_asset.as_ref();
            rows.push((
                self.strings.info_playback.to_owned(),
                if !asset.is_some_and(|asset| asset.is_animated()) {
                    self.strings.info_static.to_owned()
                } else if self.playback.is_playing() {
                    format!(
                        "{} · {} ({} / {})",
                        self.strings.info_animated,
                        self.strings.info_playing,
                        self.playback.frame() + 1,
                        asset.map_or(1, |asset| asset.frame_count())
                    )
                } else {
                    format!(
                        "{} · {} ({} / {})",
                        self.strings.info_animated,
                        self.strings.info_paused,
                        self.playback.frame() + 1,
                        asset.map_or(1, |asset| asset.frame_count())
                    )
                },
            ));
        }
        if let Some(asset) = self.current_asset.as_ref()
            && asset.is_animated()
        {
            rows.push((
                self.strings.info_frame.to_owned(),
                format!("{} / {}", self.playback.frame() + 1, asset.frame_count()),
            ));
        }
        if let Some(camera) = self.camera.as_ref() {
            let (dw, dh) = camera.display_size();
            rows.push((
                self.strings.info_display_size.to_owned(),
                format!("{dw} × {dh}"),
            ));
            rows.push((
                self.strings.info_zoom.to_owned(),
                format!("{:.0}%", camera.zoom_percent()),
            ));
            let transform = camera.transform();
            let mut marks = Vec::new();
            match transform.rotation() {
                1 => marks.push("90°".to_owned()),
                2 => marks.push("180°".to_owned()),
                3 => marks.push("270°".to_owned()),
                _ => {}
            }
            if transform.flipped() {
                marks.push("H-Flip".to_owned());
            }
            rows.push((
                self.strings.info_transform.to_owned(),
                if marks.is_empty() {
                    self.strings.info_transform_none.to_owned()
                } else {
                    marks.join(" ")
                },
            ));
        }
        if let Some(listing) = self.directory.as_ref()
            && !listing.is_empty()
        {
            let index = self.displayed_index.min(listing.len() - 1);
            rows.push((
                self.strings.info_index.to_owned(),
                format!("{} / {}", index + 1, listing.len()),
            ));
        }
        if let Some((path, exif)) = self.info_exif.as_ref()
            && !exif.is_empty()
            && self
                .displayed_path
                .as_deref()
                .or(self.current_file.as_deref())
                .is_some_and(|current| paths_equal(current, path))
        {
            let mut push = |label: &str, value: Option<&str>| {
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    rows.push((label.to_owned(), value.to_owned()));
                }
            };
            push(self.strings.info_exif_camera, exif.camera.as_deref());
            push(self.strings.info_exif_lens, exif.lens.as_deref());
            push(self.strings.info_exif_exposure, exif.exposure.as_deref());
            push(self.strings.info_exif_aperture, exif.aperture.as_deref());
            push(self.strings.info_exif_iso, exif.iso.as_deref());
            push(self.strings.info_exif_focal, exif.focal_length.as_deref());
            push(self.strings.info_exif_taken, exif.taken.as_deref());
        }
        if let Some(size) = self.info_file_size {
            rows.push((
                self.strings.info_file_size.to_owned(),
                format_file_size(size),
            ));
        }
        rows.push((
            self.strings.info_cache.to_owned(),
            format!(
                "{} · {:.1} / {:.1} MiB",
                self.pool.cached_count(),
                self.pool.cached_bytes() as f64 / (1024.0 * 1024.0),
                self.pool.capacity_bytes() as f64 / (1024.0 * 1024.0),
            ),
        ));
        rows
    }

    /// True when the pointer lies over one of the HUD areas drawn last frame.
    /// Uses the HUD rectangles in logical points and the live cursor position.
    pub(super) fn pointer_over_hud(&self) -> bool {
        let Some((x, y)) = self.hud_cursor else {
            return false;
        };
        let Some(window) = &self.window else {
            return false;
        };
        let scale = window.scale_factor();
        let pos = egui::pos2((x / scale) as f32, (y / scale) as f32);
        self.hud_rects
            .iter()
            .flatten()
            .any(|rect| rect.contains(pos))
    }

    /// Computes independent top/bottom HUD hover visibility for a logical
    /// cursor position (returning both false when no image is on screen).
    pub(super) fn hud_hover_at(&self, pos: Option<egui::Pos2>) -> HudHover {
        if self.camera.is_none() {
            return HudHover::default();
        }
        let Some(screen) = self.edge_nav_screen() else {
            return HudHover::default();
        };
        crate::ui::hud::hover_state(screen, pos, self.hud_rects)
    }

    /// Hover visibility for the latest tracked cursor position.
    pub(super) fn current_hud_hover(&self) -> HudHover {
        let pos = self.hud_cursor.and_then(|(x, y)| {
            let scale = self.window.as_ref()?.scale_factor();
            (scale > 0.0).then(|| egui::pos2((x / scale) as f32, (y / scale) as f32))
        });
        self.hud_hover_at(pos)
    }

    /// Updates the tracked pointer position and requests a redraw only when
    /// the pointer crosses a top/bottom HUD or side edge-nav hover boundary.
    /// Runs even when egui consumed the event so moving off a visible capsule
    /// always hides it cleanly.
    pub(super) fn update_hover_state(&mut self, position: PhysicalPosition<f64>) {
        let current = (position.x, position.y);
        if self.hud_cursor == Some(current) {
            return;
        }
        let scale = self
            .window
            .as_ref()
            .map_or(1.0, |window| window.scale_factor());
        let to_logical = |(x, y): (f64, f64)| egui::pos2((x / scale) as f32, (y / scale) as f32);
        let old_pos = self.hud_cursor.map(to_logical);
        let new_pos = to_logical(current);
        let was_hud = self.hud_hover_at(old_pos);
        let was_edge = old_pos.is_some_and(|pos| self.edge_nav_hovered_at(pos));
        self.hud_cursor = Some(current);
        let now_hud = self.hud_hover_at(Some(new_pos));
        let now_edge = self.edge_nav_hovered_at(new_pos);
        if was_hud != now_hud || was_edge != now_edge {
            self.request_redraw();
        }
    }

    /// Builds the HUD snapshot for the image currently on the canvas. `None`
    /// while no image is displayed (placeholder / error pages draw no HUD).
    pub(super) fn hud_info(&self) -> Option<HudData> {
        let camera = self.camera.as_ref()?;
        // `current_asset` is `None` for GPU-only oversized images; the camera
        // still knows the dimensions and such images are static by
        // construction (only static images release their CPU copy).
        let asset = self.current_asset.as_ref();
        let file_name = self
            .displayed_path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let (image_w, image_h) = camera.image_size();
        let animated = asset.is_some_and(|asset| asset.is_animated());
        let frame_count = asset.map_or(1, |asset| asset.frame_count());
        let frame = animated.then(|| {
            let current = self.playback.frame().min(frame_count.saturating_sub(1));
            (current, frame_count)
        });
        let count = self.directory.as_ref().map_or(0, |listing| listing.len());
        let index = if count == 0 {
            0
        } else {
            self.displayed_index.min(count - 1)
        };
        Some(HudData {
            file_name,
            image_size: (image_w, image_h),
            display_size: camera.display_size(),
            zoom_percent: camera.zoom_percent(),
            index,
            count,
            frame,
            playing: self.playback.is_playing(),
            animated,
            rotation: camera.transform().rotation(),
            flipped: camera.transform().flipped(),
            fullscreen: self.fullscreen,
            filmstrip: self.filmstrip.is_visible(),
        })
    }

    /// Runs a HUD button action on the UI thread.
    pub(super) fn apply_hud_action(&mut self, action: HudAction) {
        match action {
            HudAction::Fit => {
                if let Some(camera) = self.camera.as_mut() {
                    camera.animate_to_fit();
                }
                self.fit_mode = true;
                self.last_frame_time = Instant::now();
                self.request_redraw();
            }
            HudAction::ActualSize => {
                let anchor = self.center_screen();
                if let Some(camera) = self.camera.as_mut() {
                    camera.animate_to_actual(anchor);
                }
                self.fit_mode = false;
                self.last_frame_time = Instant::now();
                self.request_redraw();
            }
            HudAction::RotateClockwise => self.apply_view_transform(ViewAction::RotateClockwise),
            HudAction::RotateCounterClockwise => {
                self.apply_view_transform(ViewAction::RotateCounterClockwise)
            }
            HudAction::TogglePlayback => self.toggle_playback(),
            HudAction::ToggleFullscreen => self.toggle_fullscreen(),
            HudAction::ToggleFilmstrip => self.toggle_filmstrip(),
        }
    }
}

/// Decides which loaded thumbnail indices must lose their GPU texture so the
/// cache stays within `cap` (M5b P2-2).
///
/// `lru` lists loaded indices oldest-first and is updated in place: protected
/// entries (within `prefetch_radius` of `current`, or inside `visible`) are
/// rotated to the back so the eviction scan continues past them. Returns the
/// evicted indices in eviction order. Pure so the policy can be tested without
/// a GPU or an egui context.
pub(super) fn evict_thumb_indices(
    lru: &mut Vec<usize>,
    cap: usize,
    current: usize,
    prefetch_radius: usize,
    visible: Option<&std::ops::Range<usize>>,
) -> Vec<usize> {
    let protected = |index: usize| {
        index.abs_diff(current) <= prefetch_radius
            || visible.is_some_and(|range| range.contains(&index))
    };
    let mut evicted = Vec::new();
    while lru.len() > cap {
        let Some(index) = lru.first().copied() else {
            break;
        };
        if protected(index) {
            // Move protected entries to the back so eviction keeps scanning.
            lru.remove(0);
            lru.push(index);
            if lru.iter().all(|&entry| protected(entry)) {
                break;
            }
            continue;
        }
        lru.remove(0);
        evicted.push(index);
    }
    evicted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_nav_zones_are_centred_pills_inset_from_both_edges() {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1400.0, 900.0));
        let (left, right) = edge_nav_zones(screen);
        assert_eq!(left.min.x, EDGE_NAV_MARGIN);
        assert_eq!(right.max.x, 1400.0 - EDGE_NAV_MARGIN);
        assert_eq!(left.width(), EDGE_NAV_WIDTH);
        assert_eq!(left.height(), EDGE_NAV_HEIGHT);
        // Vertically centred on both sides.
        assert!((left.center().y - 450.0).abs() < 1e-4);
        assert!((right.center().y - 450.0).abs() < 1e-4);
        assert!(left.contains(egui::pos2(30.0, 450.0)));
        assert!(right.contains(egui::pos2(1370.0, 450.0)));
        assert!(!left.contains(egui::pos2(700.0, 450.0)));
        // Tiny heights clamp the pill to the screen instead of overflowing.
        let tiny = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(300.0, 100.0));
        let (left, _right) = edge_nav_zones(tiny);
        assert_eq!(left.height(), 100.0);
        assert_eq!(left.min.y, 0.0);
    }

    #[test]
    fn eviction_drops_the_oldest_unprotected_thumbnails_first() {
        // 5 loaded, cap 3, nothing protected: evict the two oldest.
        let mut lru = vec![0, 1, 2, 3, 4];
        let evicted = evict_thumb_indices(&mut lru, 3, 100, 1, None);
        assert_eq!(evicted, vec![0, 1]);
        assert_eq!(lru, vec![2, 3, 4]);
    }

    #[test]
    fn eviction_keeps_the_current_window_and_visible_cells() {
        // Current is 4, radius 1 -> 3,4,5 protected. Visible range 0..=1 is
        // also protected. Loaded 0..=7, cap 5: evict 2 then 6 then 7 (oldest
        // unprotected first), keeping 0,1,3,4,5.
        let mut lru = vec![0, 1, 2, 3, 4, 5, 6, 7];
        let evicted = evict_thumb_indices(&mut lru, 5, 4, 1, Some(&(0..2)));
        assert_eq!(evicted, vec![2, 6, 7]);
        assert_eq!(lru.len(), 5);
        for keep in [0, 1, 3, 4, 5] {
            assert!(lru.contains(&keep), "{keep} must stay");
        }
    }

    #[test]
    fn eviction_stops_when_every_loaded_thumbnail_is_protected() {
        // 4 loaded, all within radius 2 of current 2, cap 2: nothing can go.
        let mut lru = vec![0, 1, 2, 3];
        let evicted = evict_thumb_indices(&mut lru, 2, 2, 2, None);
        assert!(evicted.is_empty());
        assert_eq!(lru.len(), 4);
        // Under the cap nothing is touched at all.
        let mut lru = vec![9, 10];
        assert!(evict_thumb_indices(&mut lru, 5, 0, 0, None).is_empty());
        assert_eq!(lru, vec![9, 10]);
    }
}
