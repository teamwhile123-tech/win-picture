//! Shell actions: clipboard, recycle-bin delete, wallpaper, reveal, topmost,
//! context menu, file association, config file, info panel/filmstrip toggles.

use super::*;

impl WinPicApp {
    /// Raw HWND of the main window (0 when the window does not exist yet).
    pub(super) fn hwnd(&self) -> isize {
        self.window
            .as_ref()
            .and_then(|window| window.window_handle().ok())
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Current frame of the displayed image (for copy / wallpaper actions).
    ///
    /// For GPU-only oversized images (CPU copy released after upload) the
    /// file is re-decoded synchronously on demand; this blocks the UI thread
    /// for roughly one decode of that single image, which is acceptable for
    /// an explicit user action (Ctrl+C / wallpaper).
    pub(super) fn displayed_frame(&self) -> Option<Arc<crate::decoder::DecodedImage>> {
        if let Some(asset) = self.current_asset.as_ref() {
            let frame = self
                .playback
                .frame()
                .min(asset.frame_count().saturating_sub(1));
            return session::frame_image(asset, frame).map(|image| Arc::new(image.clone()));
        }
        let path = self.displayed_path.as_ref()?;
        trace::log(format!(
            "gpu-only: re-decoding {} on demand for pixel action",
            path.display()
        ));
        let asset = crate::decoder::decode_asset_file(path).ok()?;
        let frame = self
            .playback
            .frame()
            .min(asset.frame_count().saturating_sub(1));
        session::frame_image(&asset, frame).map(|image| Arc::new(image.clone()))
    }

    pub(super) fn show_toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.toast.push(kind, text, Instant::now());
        self.request_redraw();
    }

    /// Copies the picture exactly as currently displayed (view transform baked
    /// in, source resolution kept) to the clipboard as CF_DIBV5/CF_DIB.
    pub(super) fn copy_displayed_image(&mut self) {
        let Some(image) = self.displayed_frame() else {
            self.show_toast(ToastKind::Error, self.strings.toast_no_image);
            return;
        };
        let transform = self
            .camera
            .as_ref()
            .map(|camera| camera.transform())
            .unwrap_or_default();
        let transformed = crate::ops::transform_image(&image, transform);
        let transformed_rgba = transformed.rgba_bytes();
        match shell::copy_image_to_clipboard(
            self.hwnd(),
            transformed.width,
            transformed.height,
            &transformed_rgba,
        ) {
            Ok(()) => {
                trace::log(format!(
                    "copied image {}x{} (view transform baked in)",
                    transformed.width, transformed.height
                ));
                self.show_toast(ToastKind::Success, self.strings.toast_image_copied);
            }
            Err(err) => {
                trace::log(format!("copy image failed: {err}"));
                self.show_toast(
                    ToastKind::Error,
                    format!("{}: {err}", self.strings.toast_copy_failed),
                );
            }
        }
    }

    /// Copies the current file path (CF_HDROP) so Explorer can paste the file.
    pub(super) fn copy_current_path(&mut self) {
        let Some(path) = self.current_file.clone() else {
            self.show_toast(ToastKind::Error, self.strings.toast_no_image);
            return;
        };
        match shell::copy_file_path_to_clipboard(self.hwnd(), &path) {
            Ok(()) => {
                trace::log(format!("copied file path: {}", path.display()));
                self.show_toast(ToastKind::Success, self.strings.toast_path_copied);
            }
            Err(err) => {
                trace::log(format!("copy path failed: {err}"));
                self.show_toast(
                    ToastKind::Error,
                    format!("{}: {err}", self.strings.toast_copy_failed),
                );
            }
        }
    }

    /// Ctrl+O: native image file dialog, then open the chosen file.
    pub(super) fn open_file_dialog(&mut self) {
        let initial_dir = self.current_file.as_ref().and_then(|path| path.parent());
        match shell::pick_image_file(
            self.hwnd(),
            initial_dir,
            self.strings.dialog_open_title,
            self.strings.dialog_filter_images,
            self.strings.dialog_filter_all,
        ) {
            Ok(Some(path)) => self.open_target(path),
            Ok(None) => {}
            Err(err) => {
                trace::log(format!("open dialog failed: {err}"));
            }
        }
    }

    /// Moves the current file to the Recycle Bin and advances the listing.
    pub(super) fn delete_current_file(&mut self) {
        let Some(path) = self.current_file.clone() else {
            self.show_toast(ToastKind::Error, self.strings.toast_no_image);
            return;
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        match shell::delete_to_recycle_bin(self.hwnd(), &path) {
            Ok(()) => {
                self.delete_retry_path = None;
                trace::log(format!("deleted to recycle bin: {}", path.display()));
                self.show_toast(
                    ToastKind::Success,
                    format!("{}{}", self.strings.toast_deleted_recycle, name),
                );
                self.after_delete(&path);
            }
            Err(err) => {
                trace::log(format!("delete failed for {}: {err}", path.display()));
                let (kind, text) = match &err {
                    shell::ShellError::ShareViolation => (
                        ToastKind::Error,
                        self.strings.toast_delete_shared.to_owned(),
                    ),
                    shell::ShellError::NotFound => (
                        ToastKind::Error,
                        self.strings.toast_delete_not_found.to_owned(),
                    ),
                    other => (
                        ToastKind::Error,
                        format!("{}: {other}", self.strings.toast_delete_failed),
                    ),
                };
                self.show_toast(kind, text);
                if matches!(err, shell::ShellError::ShareViolation) {
                    self.delete_retry_path = Some(path);
                }
            }
        }
    }

    /// Removes `deleted` from the mounted listing and shows the next image
    /// (or the previous one / the empty-folder page).
    pub(super) fn after_delete(&mut self, deleted: &Path) {
        let Some(listing) = self.directory.clone() else {
            // A single file opened directly: there is no listing to advance.
            if self
                .current_file
                .as_deref()
                .is_some_and(|current| paths_equal(current, deleted))
            {
                self.current_file = None;
                self.current_asset = None;
                self.displayed_path = None;
                self.displayed_index = 0;
                self.playback = Playback::default();
                self.pending_decode = false;
                self.pending_asset = None;
                self.loading_error = None;
                self.scan_error = false;
                self.empty_directory = true;
                self.camera = None;
                if let Some(render_ctx) = &mut self.render_ctx {
                    render_ctx.clear_image();
                }
                self.update_window_title();
                self.request_redraw();
            }
            return;
        };
        let old_index = self.index;
        let remaining: Vec<PathBuf> = listing
            .iter()
            .filter(|path| !paths_equal(path, deleted))
            .cloned()
            .collect();
        if remaining.is_empty() {
            // Mirror the empty-folder state used by rescans.
            self.apply_rescan(Arc::from(remaining));
            return;
        }
        let next_index = old_index.min(remaining.len() - 1);
        let new_listing: Arc<[PathBuf]> = Arc::from(remaining);
        self.directory = Some(new_listing);
        self.empty_directory = false;
        self.auto_skip_remaining = 0;
        self.navigate_to(next_index);
    }

    /// Sets the current picture as the desktop wallpaper. An unmodified
    /// BMP/JPEG/PNG is passed by path; transformed views and other formats are
    /// rendered to a temporary PNG first.
    pub(super) fn set_current_as_wallpaper(&mut self) {
        let Some(path) = self.current_file.clone() else {
            self.show_toast(ToastKind::Error, self.strings.toast_no_image);
            return;
        };
        let transform = self
            .camera
            .as_ref()
            .map(|camera| camera.transform())
            .unwrap_or_default();
        let mut wallpaper_source = path.clone();
        let result = if crate::ops::can_use_original_as_wallpaper(&path, transform) {
            shell::set_desktop_wallpaper(&path)
        } else {
            match self.displayed_frame() {
                Some(image) => {
                    let transformed = crate::ops::transform_image(&image, transform);
                    match write_wallpaper_png(&transformed) {
                        Ok(png_path) => {
                            wallpaper_source = png_path.clone();
                            shell::set_desktop_wallpaper(&png_path)
                        }
                        Err(err) => Err(shell::ShellError::Other(err)),
                    }
                }
                None => {
                    self.show_toast(ToastKind::Error, self.strings.toast_no_image);
                    return;
                }
            }
        };
        match result {
            Ok(()) => {
                trace::log(format!(
                    "wallpaper set from {} (source {})",
                    wallpaper_source.display(),
                    path.display()
                ));
                self.show_toast(ToastKind::Success, self.strings.toast_wallpaper_set);
            }
            Err(err) => {
                trace::log(format!("set wallpaper failed: {err}"));
                self.show_toast(
                    ToastKind::Error,
                    format!("{}: {err}", self.strings.toast_wallpaper_failed),
                );
            }
        }
    }

    pub(super) fn reveal_current_in_explorer(&mut self) {
        let Some(path) = self.current_file.clone() else {
            self.show_toast(ToastKind::Error, self.strings.toast_no_image);
            return;
        };
        if let Err(err) = shell::reveal_in_explorer(&path) {
            trace::log(format!("reveal failed: {err}"));
            self.show_toast(
                ToastKind::Error,
                format!("{}: {err}", self.strings.toast_reveal_failed),
            );
        } else {
            trace::log(format!("revealed in explorer: {}", path.display()));
        }
    }

    pub(super) fn toggle_topmost(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        self.topmost = !self.topmost;
        window.set_window_level(if self.topmost {
            WindowLevel::AlwaysOnTop
        } else {
            WindowLevel::Normal
        });
        trace::log(format!("always on top: {}", self.topmost));
        self.request_redraw();
    }

    pub(super) fn toggle_info_panel(&mut self) {
        self.info_panel.toggle();
        trace::log(format!(
            "info panel visible: {}",
            self.info_panel.is_visible()
        ));
        if self.info_panel.is_visible() {
            // Force a metadata refresh for the current file on the next frame.
            self.info_file_size_path = None;
            self.info_requested = None;
            self.info_exif = None;
            self.info_histogram = None;
        } else {
            self.info_requested = None;
        }
        self.request_redraw();
    }

    /// Toggles the thumbnail filmstrip (T key / HUD button / context menu).
    pub(super) fn toggle_filmstrip(&mut self) {
        self.filmstrip.toggle();
        let visible = self.filmstrip.is_visible();
        if !visible {
            // Release the GPU textures while the strip is hidden; the worker's
            // LRU keeps the thumbnails for an instant re-open.
            self.thumb_textures.clear();
            self.thumb_lru.clear();
            self.thumb_window.clear();
            self.thumbs.set_window(Vec::new());
        }
        trace::log(format!("filmstrip visible: {visible}"));
        self.request_redraw();
    }

    /// Native right-click context menu; runs the chosen action.
    pub(super) fn show_context_menu(&mut self) {
        let hwnd = self.hwnd();
        let has_image = self.current_asset.is_some() || self.camera.is_some();
        let has_path = self.current_file.is_some();
        let retry_delete = self.delete_retry_path.as_ref().is_some_and(|retry| {
            self.current_file
                .as_deref()
                .is_some_and(|current| paths_equal(current, retry))
        });
        let mut items: Vec<shell::ContextMenuItem> = Vec::new();
        let mut actions: Vec<MenuAction> = Vec::new();
        let mut add =
            |label: &str, action: MenuAction, enabled: bool, checked: bool, separator: bool| {
                items.push(
                    shell::ContextMenuItem::new(label)
                        .enabled(enabled)
                        .checked(checked)
                        .separator_before(separator),
                );
                actions.push(action);
            };
        add(
            self.strings.menu_open_file,
            MenuAction::OpenFile,
            true,
            false,
            false,
        );
        add(
            self.strings.menu_reveal,
            MenuAction::Reveal,
            has_path,
            false,
            false,
        );
        add(
            self.strings.menu_copy_image,
            MenuAction::CopyImage,
            has_image,
            false,
            false,
        );
        add(
            self.strings.menu_copy_path,
            MenuAction::CopyPath,
            has_path,
            false,
            false,
        );
        add(
            self.strings.menu_set_wallpaper,
            MenuAction::SetWallpaper,
            has_image,
            false,
            false,
        );
        add(
            if retry_delete {
                self.strings.menu_retry_delete
            } else {
                self.strings.menu_delete
            },
            MenuAction::Delete,
            has_path,
            false,
            true,
        );
        add(
            self.strings.menu_rotate_cw,
            MenuAction::RotateCw,
            has_image,
            false,
            true,
        );
        add(
            self.strings.menu_rotate_ccw,
            MenuAction::RotateCcw,
            has_image,
            false,
            false,
        );
        add(
            self.strings.menu_flip_h,
            MenuAction::FlipH,
            has_image,
            false,
            false,
        );
        add(
            self.strings.menu_flip_v,
            MenuAction::FlipV,
            has_image,
            false,
            false,
        );
        add(
            self.strings.menu_topmost,
            MenuAction::Topmost,
            true,
            self.topmost,
            true,
        );
        add(
            self.strings.menu_info,
            MenuAction::Info,
            has_image,
            self.info_panel.is_visible(),
            false,
        );
        add(
            self.strings.menu_filmstrip,
            MenuAction::Filmstrip,
            has_image,
            self.filmstrip.is_visible(),
            false,
        );
        add(
            self.strings.menu_register_assoc,
            MenuAction::RegisterAssoc,
            true,
            false,
            true,
        );
        add(
            self.strings.menu_unregister_assoc,
            MenuAction::UnregisterAssoc,
            true,
            false,
            false,
        );
        add(
            self.strings.menu_open_config,
            MenuAction::OpenConfig,
            true,
            false,
            false,
        );
        trace::log(format!("context menu opened with {} items", items.len()));
        let Some(selected) = shell::show_context_menu_at_cursor(hwnd, &items) else {
            trace::log("context menu dismissed");
            return;
        };
        trace::log(format!("context menu selected index {selected}"));
        match actions[selected] {
            MenuAction::OpenFile => self.open_file_dialog(),
            MenuAction::Reveal => self.reveal_current_in_explorer(),
            MenuAction::CopyImage => self.copy_displayed_image(),
            MenuAction::CopyPath => self.copy_current_path(),
            MenuAction::SetWallpaper => self.set_current_as_wallpaper(),
            MenuAction::Delete => self.delete_current_file(),
            MenuAction::RotateCw => self.apply_view_transform(ViewAction::RotateClockwise),
            MenuAction::RotateCcw => self.apply_view_transform(ViewAction::RotateCounterClockwise),
            MenuAction::FlipH => self.apply_view_transform(ViewAction::FlipHorizontal),
            MenuAction::FlipV => self.apply_view_transform(ViewAction::FlipVertical),
            MenuAction::Topmost => self.toggle_topmost(),
            MenuAction::Info => self.toggle_info_panel(),
            MenuAction::Filmstrip => self.toggle_filmstrip(),
            MenuAction::RegisterAssoc => self.register_file_association(),
            MenuAction::UnregisterAssoc => self.unregister_file_association(),
            MenuAction::OpenConfig => self.open_config_file(),
        }
        self.request_redraw();
    }

    pub(super) fn register_file_association(&mut self) {
        match crate::platform::assoc::register_and_open_settings() {
            Ok(()) => self.show_toast(ToastKind::Success, self.strings.toast_assoc_registered),
            Err(err) if err.registration_applied() => {
                // The registry entries are in place; only opening the Windows
                // Default apps page failed. Do not claim registration failed.
                trace::log(format!(
                    "file association registered, but opening Settings failed: {err}"
                ));
                self.show_toast(ToastKind::Success, self.strings.toast_assoc_registered);
            }
            Err(err) => {
                trace::log(format!("register file association failed: {err}"));
                self.show_toast(
                    ToastKind::Error,
                    format!("{}: {err}", self.strings.toast_assoc_failed),
                );
            }
        }
    }

    pub(super) fn unregister_file_association(&mut self) {
        match crate::platform::assoc::unregister() {
            Ok(()) => self.show_toast(ToastKind::Info, self.strings.toast_assoc_removed),
            Err(err) => {
                trace::log(format!("remove file association failed: {err}"));
                self.show_toast(
                    ToastKind::Error,
                    format!("{}: {err}", self.strings.toast_assoc_remove_failed),
                );
            }
        }
    }

    pub(super) fn open_config_file(&mut self) {
        let Some(path) = Config::config_path() else {
            self.show_toast(ToastKind::Error, self.strings.toast_open_config_failed);
            return;
        };
        if !path.exists() {
            let _ = self.config.save();
        }
        let target = path.display().to_string();
        match shell::open_with_default_app(self.hwnd(), &target) {
            Ok(()) => {}
            Err(err) => {
                trace::log(format!("open config failed: {err}"));
                self.show_toast(
                    ToastKind::Error,
                    format!("{}: {err}", self.strings.toast_open_config_failed),
                );
            }
        }
    }
}
