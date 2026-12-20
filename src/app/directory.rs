//! Directory opening, scanning, rescans, navigation and prefetch.

use super::*;

impl WinPicApp {
    /// Opens a path from the command line or a drop: folders mount a directory
    /// listing, files open directly and mount their parent folder in the
    /// background.
    ///
    /// The UI thread never calls `std::fs::metadata` here: files with a known
    /// image extension are dispatched straight to the decode pool (the boot
    /// fast path), while everything else is classified by a background probe
    /// that reports back through [`AppEvent::PathProbed`]. A slow disk or SMB
    /// share therefore cannot stall the event loop.
    pub(super) fn open_target(&mut self, path: PathBuf) {
        // Make relative command-line paths comparable with the absolute paths
        // returned by the directory scan and the watcher.
        let path = std::path::absolute(&path).unwrap_or(path);
        if crate::fs::is_supported_image(&path) {
            self.open_file(path);
            return;
        }
        self.probe_seq = self.probe_seq.wrapping_add(1);
        let token = self.probe_seq;
        let proxy = self.proxy.clone();
        let probe_path = path.clone();
        let spawn_result = std::thread::Builder::new()
            .name("winpic-scan".to_owned())
            .spawn(move || {
                let is_dir = std::fs::metadata(&probe_path)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false);
                let _ = proxy.send_event(AppEvent::PathProbed {
                    token,
                    path: probe_path,
                    is_dir,
                });
            });
        if spawn_result.is_err() {
            // Without a probe thread, fall back to the file path (decode errors
            // are reported in the window) rather than silently doing nothing.
            self.open_file(path);
        }
    }

    /// Opens one file immediately and mounts its parent directory in the
    /// background so neighbour navigation becomes available right after.
    pub(super) fn open_file(&mut self, path: PathBuf) {
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.watcher = None;
        self.hud_rects = [None, None];
        self.directory = None;
        self.directory_dir = None;
        self.scan_target = None;
        self.scan_kind = ScanKind::Idle;
        self.rescan_pending = false;
        self.auto_skip_remaining = 0;
        self.last_nav_dispatch = None;
        self.deferred_nav_deadline = None;
        self.info_requested = None;
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        self.thumb_window.clear();
        self.thumbs.set_window(Vec::new());
        self.empty_directory = false;
        self.scanning = false;
        self.pool.cancel_all();
        self.pool.clear_failures();

        self.current_file = Some(path.clone());
        self.current_asset = None;
        self.displayed_path = None;
        self.displayed_index = 0;
        self.playback = Playback::default();
        self.pending_asset = None;
        self.pending_decode = true;
        self.loading_error = None;
        self.scan_error = false;
        self.camera = None;
        self.fit_mode = true;
        self.drag_last = None;
        self.last_click = None;
        if let Some(render_ctx) = &mut self.render_ctx {
            render_ctx.clear_image();
        }
        self.update_window_title();

        // Dispatch the target decode immediately so it overlaps with window/GPU
        // setup, before the parent folder scan returns.
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let single: Arc<[PathBuf]> = Arc::from([path.clone()]);
        self.pool.set_window(generation, single, 0, 0);
        self.load_started = Instant::now();

        if let Some(parent) = path.parent() {
            let parent = if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.to_path_buf()
            };
            self.directory_dir = Some(parent.clone());
            self.start_scan(parent, ScanKind::InitialFile, Some(path));
        }
        self.request_redraw();
    }

    /// Opens a folder: scans it in the background, mounts the natural-sorted
    /// listing and shows the first decodable image.
    pub(super) fn open_folder(&mut self, dir: PathBuf) {
        self.probe_seq = self.probe_seq.wrapping_add(1);
        self.watcher = None;
        self.hud_rects = [None, None];
        self.directory = None;
        self.directory_dir = Some(dir.clone());
        self.scan_target = None;
        self.scan_kind = ScanKind::Idle;
        self.rescan_pending = false;
        self.info_requested = None;
        self.thumb_textures.clear();
        self.thumb_lru.clear();
        self.thumb_window.clear();
        self.thumbs.set_window(Vec::new());
        self.current_file = None;
        self.current_asset = None;
        self.displayed_path = None;
        self.displayed_index = 0;
        self.playback = Playback::default();
        self.pending_asset = None;
        self.pending_decode = true;
        self.loading_error = None;
        self.scan_error = false;
        self.scanning = true;
        self.empty_directory = false;
        self.auto_skip_remaining = 0;
        self.last_nav_dispatch = None;
        self.deferred_nav_deadline = None;
        self.camera = None;
        self.fit_mode = true;
        self.drag_last = None;
        self.last_click = None;
        self.generation = self.generation.wrapping_add(1);
        self.pool.cancel_all();
        self.pool.clear_failures();
        if let Some(render_ctx) = &mut self.render_ctx {
            render_ctx.clear_image();
        }
        self.update_window_title();
        self.load_started = Instant::now();
        self.start_scan(dir, ScanKind::InitialFolder, None);
        self.request_redraw();
    }

    /// Starts a background directory scan. The initial scan of a folder also
    /// creates the directory watcher on the same thread, so neither the scan
    /// nor watcher setup ever blocks the UI thread.
    pub(super) fn start_scan(&mut self, dir: PathBuf, kind: ScanKind, target: Option<PathBuf>) {
        self.scan_seq = self.scan_seq.wrapping_add(1);
        let scan_id = self.scan_seq;
        self.scan_kind = kind;
        let target_for_probe = target.clone();
        self.scan_target = target;
        let proxy = self.proxy.clone();
        let thread_dir = dir.clone();
        let want_watcher = kind != ScanKind::Rescan;
        let spawn_result = std::thread::Builder::new()
            .name("winpic-scan".to_owned())
            .spawn(move || {
                let result = scan_directory(&thread_dir).map_err(|err| err.to_string());
                // Probe the explicitly opened file on this background thread so
                // the UI thread never blocks on metadata for a slow disk/share.
                let target_meta = target_for_probe
                    .as_deref()
                    .and_then(|target| std::fs::metadata(target).ok());
                let target_exists = target_meta.is_some();
                let target_is_dir = target_meta.is_some_and(|meta| meta.is_dir());
                let target = TargetProbe {
                    exists: target_exists,
                    is_dir: target_is_dir,
                };
                let mut watcher = None;
                let mut watch_error = None;
                if want_watcher && result.is_ok() {
                    let watch_proxy = proxy.clone();
                    match DirectoryWatcher::new(&thread_dir, move || {
                        let _ = watch_proxy.send_event(AppEvent::DirectoryChanged);
                    }) {
                        Ok(created) => watcher = Some(created),
                        Err(err) => watch_error = Some(err.to_string()),
                    }
                }
                let _ = proxy.send_event(AppEvent::DirectoryScanned {
                    scan_id,
                    dir: thread_dir,
                    result,
                    target,
                    watcher,
                    watch_error,
                });
            });
        if let Err(err) = spawn_result {
            self.scan_kind = ScanKind::Idle;
            self.scanning = false;
            self.pending_decode = false;
            self.scan_error = true;
            self.loading_error = Some(format!("{}: {err}", self.strings.scan_failed_prefix));
            trace::log(format!("failed to spawn directory scan: {err}"));
        }
    }

    /// Starts a rescan after the watcher reported a change, or remembers that
    /// another rescan is needed when one is already in flight.
    pub(super) fn start_rescan(&mut self) {
        // A changed directory may have replaced broken files: let the filmstrip
        // retry thumbnails that failed before.
        self.thumbs.clear_failures();
        let Some(dir) = self.directory_dir.clone() else {
            return;
        };
        if self.scan_kind != ScanKind::Idle {
            self.rescan_pending = true;
            return;
        }
        self.start_scan(dir, ScanKind::Rescan, None);
    }

    /// Handles a completed directory scan on the UI thread.
    pub(super) fn handle_directory_scanned(
        &mut self,
        scan_id: u64,
        dir: PathBuf,
        result: Result<Vec<PathBuf>, String>,
        probe: TargetProbe,
        watcher: Option<DirectoryWatcher>,
        watch_error: Option<String>,
    ) {
        if scan_id != self.scan_seq
            || !self
                .directory_dir
                .as_deref()
                .is_some_and(|current| paths_equal(current, &dir))
        {
            return;
        }
        let kind = std::mem::replace(&mut self.scan_kind, ScanKind::Idle);
        let target = self.scan_target.take();

        if let Some(watcher) = watcher {
            self.watcher = Some(watcher);
        }
        if let Some(err) = watch_error {
            trace::log(format!(
                "directory watcher unavailable for {}: {err}",
                dir.display()
            ));
        }

        match result {
            Ok(mut paths) => {
                self.scanning = false;
                match kind {
                    ScanKind::InitialFolder => {
                        if paths.is_empty() {
                            self.directory = Some(Arc::from(paths));
                            self.empty_directory = true;
                            self.pending_decode = false;
                            self.loading_error = None;
                            self.current_file = None;
                            self.current_asset = None;
                            self.displayed_path = None;
                            self.displayed_index = 0;
                            self.playback = Playback::default();
                            self.camera = None;
                            if let Some(render_ctx) = &mut self.render_ctx {
                                render_ctx.clear_image();
                            }
                            self.update_window_title();
                            trace::log(format!(
                                "folder {} mounted: 0 supported images",
                                dir.display()
                            ));
                            self.request_redraw();
                        } else {
                            self.directory = Some(Arc::from(paths));
                            self.empty_directory = false;
                            // Try leading entries in order until one decodes.
                            self.auto_skip_remaining =
                                self.directory.as_ref().map_or(0, |listing| listing.len());
                            trace::log(format!(
                                "folder {} scanned: {} images",
                                dir.display(),
                                self.directory.as_ref().map_or(0, |d| d.len()),
                            ));
                            self.navigate_to(0);
                        }
                    }
                    ScanKind::InitialFile => {
                        if probe.is_dir {
                            // A folder whose name ends in an image extension: the
                            // fast path dispatched it as a file, but the scan thread
                            // says it is a directory. Mount it as a folder instead.
                            if let Some(target) = target {
                                self.open_folder(target);
                            }
                            return;
                        }
                        if !probe.exists {
                            // The explicitly opened file does not exist: keep
                            // showing its error and do not mount a listing that
                            // cannot contain it.
                            self.directory = None;
                            self.directory_dir = None;
                            self.watcher = None;
                            self.scan_target = None;
                            self.request_redraw();
                            return;
                        }
                        // The explicitly opened file must be part of the
                        // listing even if its extension is not whitelisted.
                        if let Some(target) = &target
                            && !paths.iter().any(|p| paths_equal(p, target))
                        {
                            paths.push(target.clone());
                            crate::fs::sort_paths(&mut paths);
                        }
                        let position = target
                            .as_deref()
                            .or(self.current_file.as_deref())
                            .and_then(|target| paths.iter().position(|p| paths_equal(p, target)))
                            .unwrap_or(0);
                        self.directory = Some(Arc::from(paths));
                        self.empty_directory = false;
                        let showing_target = target.as_deref().is_some_and(|target| {
                            self.current_file
                                .as_deref()
                                .is_some_and(|current| paths_equal(current, target))
                        }) && self.current_asset.is_some();
                        if showing_target {
                            // The opened file is already on screen: just attach
                            // the listing and refresh prefetch/title without
                            // restarting its animation or re-uploading it.
                            self.index = position;
                            self.displayed_index = position;
                            self.generation = self.generation.wrapping_add(1);
                            let generation = self.generation;
                            if let Some(listing) = self.directory.clone() {
                                let asset_bytes = self.known_asset_bytes();
                                self.set_prefetch_window(
                                    generation,
                                    listing,
                                    position,
                                    asset_bytes,
                                );
                                self.deferred_nav_deadline = None;
                                self.last_nav_dispatch = Some(Instant::now());
                            }
                            self.update_window_title();
                            self.request_redraw();
                        } else {
                            self.navigate_to(position);
                        }
                    }
                    ScanKind::Rescan => {
                        self.apply_rescan(Arc::from(paths));
                    }
                    ScanKind::Idle => {}
                }
            }
            Err(err) => {
                self.scanning = false;
                if kind == ScanKind::Rescan {
                    // Keep showing the current image; the next change triggers
                    // another rescan.
                    trace::log(format!(
                        "rescan of {} failed (keeping current view): {err}",
                        dir.display()
                    ));
                    self.request_redraw();
                } else if kind == ScanKind::InitialFile {
                    // The file itself can still decode; only neighbour
                    // navigation is unavailable.
                    trace::log(format!(
                        "parent folder {} scan failed: {err}",
                        dir.display()
                    ));
                } else {
                    self.directory = None;
                    self.directory_dir = None;
                    self.current_file = None;
                    self.current_asset = None;
                    self.displayed_path = None;
                    self.displayed_index = 0;
                    self.playback = Playback::default();
                    self.pending_decode = false;
                    self.pending_asset = None;
                    self.camera = None;
                    self.empty_directory = false;
                    self.scan_error = true;
                    self.loading_error =
                        Some(format!("{}: {err}", self.strings.scan_failed_prefix));
                    if let Some(render_ctx) = &mut self.render_ctx {
                        render_ctx.clear_image();
                    }
                    self.update_window_title();
                    self.request_redraw();
                }
            }
        }

        if self.rescan_pending && self.scan_kind == ScanKind::Idle {
            self.rescan_pending = false;
            self.start_rescan();
        }
    }

    /// Reconciles the mounted listing after a watcher-triggered rescan, keeping
    /// the currently viewed file (and index N) stable.
    pub(super) fn apply_rescan(&mut self, new_listing: Arc<[PathBuf]>) {
        // Files may have been replaced; allow previously failed paths to retry.
        self.pool.clear_failures();
        let current = self.current_file.clone();
        match session::reconcile_directory(current.as_deref(), self.index, &new_listing) {
            DirectoryReconcile::Keep(position) => {
                self.directory = Some(new_listing.clone());
                self.index = position;
                self.displayed_index = position;
                self.empty_directory = false;
                // Make sure the displayed asset is in the cache before the
                // window is refreshed, otherwise the pool would decode it
                // again and restart the animation/camera on the next Ready.
                if let (Some(path), Some(asset)) =
                    (self.current_file.clone(), self.current_asset.clone())
                {
                    self.pool.insert(path, asset);
                }
                self.generation = self.generation.wrapping_add(1);
                let generation = self.generation;
                let asset_bytes = self.known_asset_bytes();
                self.set_prefetch_window(generation, new_listing, position, asset_bytes);
                self.deferred_nav_deadline = None;
                self.last_nav_dispatch = Some(Instant::now());
                self.update_window_title();
                if self.current_asset.is_none() && self.loading_error.is_some() {
                    // Retry a file that previously failed but is still listed.
                    self.navigate_to(position);
                } else {
                    self.request_redraw();
                }
            }
            DirectoryReconcile::Switch(position) => {
                self.directory = Some(new_listing);
                self.empty_directory = false;
                self.navigate_to(position);
            }
            DirectoryReconcile::Empty => {
                self.directory = Some(new_listing);
                self.index = 0;
                self.current_file = None;
                self.current_asset = None;
                self.displayed_path = None;
                self.displayed_index = 0;
                self.playback = Playback::default();
                self.pending_decode = false;
                self.pending_asset = None;
                self.loading_error = None;
                self.scan_error = false;
                self.camera = None;
                self.empty_directory = true;
                self.generation = self.generation.wrapping_add(1);
                self.pool.cancel_all();
                if let Some(render_ctx) = &mut self.render_ctx {
                    render_ctx.clear_image();
                }
                self.update_window_title();
                self.request_redraw();
            }
        }
    }

    /// Decoded RGBA8 size of the image currently on the canvas, or `0` when
    /// none is decoded yet. Used as the prefetch estimate when the target
    /// image itself is not cached yet (neighbouring files in a folder are
    /// almost always from the same series/camera).
    fn known_asset_bytes(&self) -> u64 {
        if let Some(asset) = self.current_asset.as_ref() {
            return asset.rgba_bytes();
        }
        // GPU-only oversized image (CPU copy released): the camera still
        // knows the source dimensions.
        self.camera.as_ref().map_or(0, |camera| {
            let (width, height) = camera.image_size();
            u64::from(width) * u64::from(height) * 4
        })
    }

    /// Streams the next chunk of a staged tile upload (preview already on
    /// screen) and, once complete, releases the CPU copy of an oversized
    /// static image whose pixels now live only on the GPU.
    pub(super) fn drive_staged_upload(&mut self) {
        let pending = self
            .render_ctx
            .as_ref()
            .is_some_and(|ctx| ctx.has_pending_upload());
        if !pending {
            return;
        }
        let Some(asset) = self.current_asset.clone() else {
            return;
        };
        let Some(frame) = session::frame_image(&asset, 0) else {
            return;
        };
        let viewport = self.viewport_size();
        let camera = self.camera.as_ref();
        let Some(render_ctx) = self.render_ctx.as_mut() else {
            return;
        };
        // ~6 ms of tile copy+upload per frame keeps the UI thread smooth
        // while the preview stays visible underneath.
        let complete =
            render_ctx.upload_pending_budget(frame, camera, viewport, Duration::from_millis(6));
        if complete {
            self.maybe_release_oversized_cpu_copy();
        }
    }

    /// After a staged (or full) GPU upload of a static image larger than
    /// 256 MiB RGBA-equivalent completed, drops the pool's cached copy and
    /// the app's `Arc`, so the pixels live only in GPU textures. Actions
    /// that need CPU pixels (copy image, wallpaper render, info histogram)
    /// re-decode from disk on demand. Animated assets are exempt (playback
    /// needs the frames).
    fn maybe_release_oversized_cpu_copy(&mut self) {
        let Some(asset) = self.current_asset.clone() else {
            return;
        };
        if asset.is_animated() || asset.rgba_bytes() <= 256 * 1024 * 1024 {
            return;
        }
        let Some(path) = self.displayed_path.clone() else {
            return;
        };
        self.pool.evict(&path);
        self.current_asset = None;
        trace::log(format!(
            "gpu-only: released CPU copy of {} ({:.1} MiB RGBA-equivalent) after GPU upload; pixels re-decoded on demand",
            path.display(),
            asset.rgba_bytes() as f64 / (1024.0 * 1024.0)
        ));
    }

    /// Refreshes the pool window around `center` with the size- and
    /// direction-aware extent for an image of `asset_bytes` decoded bytes:
    /// normal images keep the configured radius, large images narrow to ±1,
    /// and oversized images prefetch only `center + last_nav_dir`.
    fn set_prefetch_window(
        &self,
        generation: u64,
        listing: Arc<[PathBuf]>,
        center: usize,
        asset_bytes: u64,
    ) {
        let (backward, forward) = session::prefetch_extent(
            asset_bytes,
            self.config.effective_prefetch_radius(),
            self.last_nav_dir,
        );
        self.pool
            .set_window_extent(generation, listing, center, backward, forward, asset_bytes);
    }

    /// Navigates to an index in the mounted listing, refreshing the prefetch
    /// window and applying a cached asset immediately when available.
    pub(super) fn navigate_to(&mut self, index: usize) {
        let Some(listing) = self.directory.clone() else {
            return;
        };
        if listing.is_empty() {
            return;
        }
        let index = index.min(listing.len() - 1);
        if index > self.index {
            self.last_nav_dir = 1;
        } else if index < self.index {
            self.last_nav_dir = -1;
        }
        self.index = index;
        let path = listing[index].clone();
        self.current_file = Some(path.clone());
        self.info_requested = None;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.pending_decode = true;
        self.loading_error = None;
        self.scan_error = false;
        self.empty_directory = false;
        self.pending_asset = None;
        self.update_window_title();
        self.load_started = Instant::now();

        // A cache hit is applied without a worker round-trip or loading flash.
        if let Some(asset) = self.pool.get_cached(&listing[index]) {
            self.deferred_nav_deadline = None;
            self.last_nav_dispatch = Some(Instant::now());
            let asset_bytes = asset.rgba_bytes();
            let decode_time = self.pool.decode_time(&path).unwrap_or_default();
            self.set_prefetch_window(generation, listing, index, asset_bytes);
            self.pending_decode = false;
            self.apply_asset(asset, decode_time);
            self.request_redraw();
            return;
        }
        if let Some(err) = self.pool.get_failure(&listing[index]) {
            self.deferred_nav_deadline = None;
            self.last_nav_dispatch = Some(Instant::now());
            let asset_bytes = self.known_asset_bytes();
            self.set_prefetch_window(generation, listing.clone(), index, asset_bytes);
            self.pending_decode = false;
            // Opening a folder: a failure may already be cached from prefetch
            // before the UI got to it, so keep skipping until one opens.
            if self.auto_skip_remaining > 0 && index + 1 < listing.len() {
                self.auto_skip_remaining -= 1;
                self.navigate_to(index + 1);
                return;
            }
            self.show_load_error(&path, &err);
            self.request_redraw();
            return;
        }
        // Rapid stepping: coalesce uncached targets. The index/title already
        // moved above, but no decode is dispatched for intermediate images;
        // `about_to_wait` wakes us at the deadline (pushed out by every
        // further step) and `flush_deferred_navigation` dispatches only the
        // image the burst stopped on, plus its neighbours. Decodes already
        // running from the previous dispatch cannot be cancelled (the
        // decoder has no token), but queued intermediate work never starts.
        let now = Instant::now();
        let rapid = self.auto_skip_remaining == 0
            && self
                .last_nav_dispatch
                .is_some_and(|stamp| now.duration_since(stamp) < NAV_DISPATCH_THROTTLE);
        if rapid {
            self.deferred_nav_deadline = Some(now + NAV_DISPATCH_THROTTLE);
            trace::log("navigation: rapid step coalesced (decode deferred)");
            self.request_redraw();
            return;
        }
        self.deferred_nav_deadline = None;
        self.last_nav_dispatch = Some(now);
        let asset_bytes = self.known_asset_bytes();
        self.set_prefetch_window(generation, listing, index, asset_bytes);
        self.request_redraw();
    }

    /// Dispatches the pool window for the current index after a coalesced
    /// rapid-navigation burst stopped. Reuses `navigate_to`, which applies
    /// a meanwhile-cached asset or dispatches the final target's decode.
    pub(super) fn flush_deferred_navigation(&mut self) {
        self.deferred_nav_deadline = None;
        let index = self.index;
        self.navigate_to(index);
    }

    pub(super) fn navigate_relative(&mut self, delta: i32) {
        let Some(listing) = self.directory.as_ref() else {
            return;
        };
        let Some(target) = session::navigate_target(self.index, listing.len(), delta) else {
            return;
        };
        if target != self.index {
            // An explicit navigation ends the opening auto-skip: a failed image
            // the user asked for must show its error instead of silently skipping
            // while the first picture is still decoding.
            self.auto_skip_remaining = 0;
            self.navigate_to(target);
        }
    }

    /// Space: pause/resume the current animation.
    pub(super) fn toggle_playback(&mut self) {
        let Some(asset) = self.current_asset.clone() else {
            return;
        };
        let now = Instant::now();
        let was_playing = self.playback.is_playing();
        let was_finished = self.playback.is_finished(&asset);
        self.playback.toggle(&asset, now);
        if !was_playing && was_finished && self.playback.is_playing() {
            // A finished finite animation restarts at frame 0: show that frame
            // right away instead of leaving the last frame up for one delay.
            if let (Some(frame), Some(render_ctx)) =
                (session::frame_image(&asset, 0), self.render_ctx.as_mut())
                && let Err(err) = render_ctx.set_frame(frame)
            {
                trace::log(format!("animation restart frame upload failed: {err}"));
            }
        }
        trace::log(format!(
            "animation playback: playing={} frame={}/{}",
            self.playback.is_playing(),
            self.playback.frame() + 1,
            asset.frame_count(),
        ));
        self.request_redraw();
    }

    /// `.` / `,`: pause and step one frame forward/backward.
    pub(super) fn step_playback(&mut self, delta: i32) {
        let Some(asset) = self.current_asset.clone() else {
            return;
        };
        if !asset.is_animated() {
            return;
        }
        self.playback.step(&asset, delta);
        let frame_index = self.playback.frame();
        if let (Some(frame), Some(render_ctx)) = (
            session::frame_image(&asset, frame_index),
            self.render_ctx.as_mut(),
        ) {
            let upload_started = Instant::now();
            if let Err(err) = render_ctx.set_frame(frame) {
                trace::log(format!("animation frame upload failed: {err}"));
            } else {
                trace::log(format!(
                    "animation step: frame {}/{} uploaded in {:.2} ms",
                    frame_index + 1,
                    asset.frame_count(),
                    upload_started.elapsed().as_secs_f64() * 1000.0,
                ));
            }
        }
        self.request_redraw();
    }

    /// Clears the canvas and shows a load error for `path`.
    pub(super) fn show_load_error(&mut self, path: &Path, message: &str) {
        if let Some(render_ctx) = &mut self.render_ctx {
            render_ctx.clear_image();
        }
        self.camera = None;
        self.current_asset = None;
        self.displayed_path = None;
        self.displayed_index = 0;
        self.playback = Playback::default();
        self.pending_asset = None;
        self.pending_decode = false;
        self.empty_directory = false;
        self.scan_error = false;
        self.loading_error = Some(format!("{}: {message}", self.strings.decode_failed_prefix));
        self.drag_last = None;
        self.last_click = None;
        trace::log(format!("cannot display {}: {message}", path.display()));
    }

    /// Uploads the first frame of `asset` and starts its playback clock.
    pub(super) fn apply_asset(&mut self, asset: Arc<ImageAsset>, decode_time: Duration) {
        let Some(path) = self.current_file.clone() else {
            return;
        };
        let (width, height) = asset.dimensions();
        let asset_bytes = asset.rgba_bytes();
        let upload_started = Instant::now();
        let upload_result = {
            let Some(render_ctx) = self.render_ctx.as_mut() else {
                // GPU state is not ready yet; keep the asset for the first frame.
                self.pending_asset = Some(PendingAsset {
                    path,
                    asset,
                    decode_time,
                });
                return;
            };
            let first = session::frame_image(&asset, 0).expect("an asset always has a first frame");
            render_ctx.set_image(first)
        };
        match upload_result {
            Ok(()) => {
                let upload_time = upload_started.elapsed();
                let viewport = self.viewport_size();
                let mut camera = Camera2D::new((width, height), viewport);
                camera.fit_now();
                self.camera = Some(camera);
                self.fit_mode = true;
                self.pending_decode = false;
                self.loading_error = None;
                self.scan_error = false;
                self.empty_directory = false;
                self.drag_last = None;
                self.last_click = None;
                self.last_frame_time = Instant::now();
                self.playback = Playback::new(&asset, Instant::now());
                self.current_asset = Some(asset);
                self.displayed_path = Some(path.clone());
                self.displayed_index = self.index;
                // The information panel's EXIF/histogram follow the displayed file.
                self.info_requested = None;
                self.auto_skip_remaining = 0;
                // Show the HUD briefly for a newly displayed image.
                self.hud.notify_activity(Instant::now());

                // Now that the true decoded size is known, re-assert the
                // size-aware prefetch window under the same generation:
                // queued neighbours outside a narrowed window are cancelled
                // instead of decoding several oversized images in parallel.
                // (On a cache hit `navigate_to` just set the same window, so
                // this refresh is a no-op there.)
                if let Some(listing) = self.directory.clone() {
                    let generation = self.generation;
                    let center = self.displayed_index;
                    self.set_prefetch_window(generation, listing, center, asset_bytes);
                }

                let ready_ms = self.process_start.elapsed().as_secs_f64() * 1000.0;
                let decode_ms = decode_time.as_secs_f64() * 1000.0;
                let upload_ms = upload_time.as_secs_f64() * 1000.0;
                let request_to_ready_ms = self.load_started.elapsed().as_secs_f64() * 1000.0;
                let frames = self.current_asset.as_ref().map_or(1, |a| a.frame_count());
                trace::log(format!(
                    "displayed {} ({}x{}, {frames} frame(s)) decode {:.1} ms, upload {:.1} ms, request-to-image {:.1} ms, ready {:.1} ms after process start",
                    path.display(),
                    width,
                    height,
                    decode_ms,
                    upload_ms,
                    request_to_ready_ms,
                    ready_ms,
                ));
            }
            Err(err) => {
                self.show_load_error(&path, &err.to_string());
                trace::log(format!(
                    "texture upload rejected for {}: {err}",
                    path.display()
                ));
            }
        }
    }

    /// Uploads a decoded asset that arrived from the pool. Called at the start
    /// of a redraw so the same frame already displays the picture.
    pub(super) fn try_apply_pending_asset(&mut self) {
        let Some(pending) = self.pending_asset.take() else {
            return;
        };
        if !self
            .current_file
            .as_deref()
            .is_some_and(|current| paths_equal(current, &pending.path))
        {
            return;
        }
        self.apply_asset(pending.asset, pending.decode_time);
    }

    /// Handles a finished thumbnail from the filmstrip worker.
    ///
    /// The texture is uploaded on the next frame (when `sync_thumb_textures`
    /// runs) if the path is still part of the mounted listing; the worker's LRU
    /// already holds the thumbnail, so no result is dropped.
    pub(super) fn handle_thumbnail_ready(&mut self, event: ThumbEvent) {
        if event.result.is_err() {
            trace::log(format!(
                "thumbnail unavailable: {}: {}",
                event.path.display(),
                event
                    .result
                    .as_ref()
                    .err()
                    .map(String::as_str)
                    .unwrap_or_default()
            ));
        }
        // A fresh result invalidates nothing else; the next frame uploads it.
    }

    /// Handles a finished decode from the pool.
    pub(super) fn handle_asset_ready(&mut self, ready: ReadyAsset) {
        // Stale results from superseded navigation are dropped.
        if ready.generation != self.generation
            || !self
                .current_file
                .as_deref()
                .is_some_and(|current| paths_equal(current, &ready.path))
        {
            return;
        }
        match ready.result {
            Ok(asset) => {
                self.loading_error = None;
                self.scan_error = false;
                self.pending_decode = false;
                // A rescan may re-queue the displayed file (for example when
                // its asset is too large for the LRU and `insert` was refused).
                // If the same path is already on the canvas, keep its playback
                // clock, camera transform and animation state instead of
                // re-applying it: that would restart the animation and reset the
                // view. Only a different path replaces the displayed image.
                if self
                    .displayed_path
                    .as_deref()
                    .is_some_and(|displayed| paths_equal(displayed, &ready.path))
                    && self.camera.is_some()
                {
                    // GPU-only oversized image (CPU copy released): the
                    // re-decode that produced this result must not resurrect
                    // the CPU copy — drop the pool's freshly cached copy too.
                    if self.current_asset.is_none() {
                        self.pool.evict(&ready.path);
                    }
                    self.pending_asset = None;
                    return;
                }
                self.pending_asset = Some(PendingAsset {
                    path: ready.path,
                    asset,
                    decode_time: ready.decode_time,
                });
                self.request_redraw();
            }
            Err(err) => {
                // Opening a folder: skip leading files that fail to decode until
                // an image opens or the listing is exhausted.
                if self.auto_skip_remaining > 0 {
                    self.auto_skip_remaining -= 1;
                    let len = self.directory.as_ref().map_or(0, |listing| listing.len());
                    if self.index + 1 < len {
                        self.index += 1;
                        self.navigate_to(self.index);
                        return;
                    }
                }
                self.pending_decode = false;
                self.show_load_error(&ready.path, &err);
                trace::log(format!(
                    "decode failed for {} (generation {}): {err}",
                    ready.path.display(),
                    ready.generation
                ));
            }
        }
    }
}
