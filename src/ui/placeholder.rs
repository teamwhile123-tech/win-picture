//! Placeholder pages drawn when no image is on screen (initial drop hint,
//! scanning, empty folder, load error).
//!
//! M5b review fix: this page must NOT be a `CentralPanel`. `CentralPanel::show`
//! advances the root `Ui` cursor over the whole window, so
//! `Context::is_pointer_over_egui()` reports `true` everywhere (the root
//! `Order::Background` layer no longer contains the pointer inside
//! `root_ui_available_rect`). `egui_winit` then marks every mouse button as
//! consumed and WinPic never sees right-click (context menu) or the Back /
//! Forward side buttons on placeholder and error pages.
//!
//! Instead the page is painted in an `egui::Area` on `Order::Background` with
//! `interactable(false)`; the root `Ui` keeps its full available rect, so
//! `is_pointer_over_egui()` stays `false` and pointer events pass through to
//! the window handler.

use std::path::Path;

use egui::{Color32, CornerRadius, Id, Order, RichText};

use crate::i18n::Strings;

/// Everything the placeholder page needs to render one frame.
pub struct PlaceholderState<'a> {
    pub dark_mode: bool,
    pub hovered_file: bool,
    pub loading_error: Option<&'a str>,
    pub scan_error: bool,
    pub pending_decode: bool,
    pub scanning: bool,
    pub empty_directory: bool,
    pub current_file: Option<&'a Path>,
    pub directory_dir: Option<&'a Path>,
    pub startup_elapsed_ms: Option<f64>,
    pub strings: &'a Strings,
}

/// Draws the placeholder page for the whole window without consuming pointer
/// input.
pub fn show(ctx: &egui::Context, state: &PlaceholderState<'_>) {
    let panel_fill = if state.dark_mode {
        Color32::from_rgb(18, 18, 20)
    } else {
        Color32::from_rgb(243, 243, 245)
    };
    // The window area in logical points. `content_rect` is what egui uses for
    // constraining areas (same rect `CentralPanel` used to fill).
    let rect = ctx.content_rect();
    egui::Area::new(Id::unique("winpic_placeholder"))
        .order(Order::Background)
        .interactable(false)
        .fixed_pos(rect.min)
        .constrain_to(rect)
        .show(ctx, |ui| {
            // Fill the whole window and keep the same content layout the old
            // CentralPanel produced (centered horizontally, content starting
            // at 34% of the height). `set_max_size` first so the Area can
            // shrink when the window shrinks: the Area remembers its previous
            // size, and `set_min_size` alone can only grow it.
            ui.set_max_size(rect.size());
            ui.set_min_size(rect.size());
            ui.painter()
                .rect_filled(ui.max_rect(), CornerRadius::ZERO, panel_fill);
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() * 0.34);
                    content(ui, state);
                });
            });
        });
}

fn content(ui: &mut egui::Ui, state: &PlaceholderState<'_>) {
    let title_color = if state.hovered_file {
        Color32::from_rgb(96, 165, 250)
    } else if state.dark_mode {
        Color32::from_rgb(240, 240, 244)
    } else {
        Color32::from_rgb(28, 28, 32)
    };
    let sub_color = if state.dark_mode {
        Color32::from_rgb(156, 163, 175)
    } else {
        Color32::from_rgb(90, 96, 108)
    };
    let strings = state.strings;

    if let Some(error) = state.loading_error {
        ui.label(
            RichText::new(if state.scan_error {
                strings.scan_error_title
            } else {
                strings.error_title
            })
            .size(22.0)
            .color(Color32::from_rgb(248, 113, 113)),
        );
        ui.add_space(8.0);
        // Long paths/OS messages must wrap on narrow windows.
        ui.add(egui::Label::new(RichText::new(error).size(13.0).color(sub_color)).wrap());
        if let Some(path) = state.current_file {
            ui.add_space(10.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}{}", strings.current_file_label, path.display()))
                        .size(12.0)
                        .color(sub_color),
                )
                .wrap(),
            );
        }
        ui.add_space(18.0);
        ui.label(
            RichText::new(strings.drop_hint_sub)
                .size(12.0)
                .color(sub_color),
        );
    } else if state.pending_decode {
        ui.label(
            RichText::new(if state.scanning {
                strings.scanning_label
            } else {
                strings.loading_label
            })
            .size(21.0)
            .color(title_color),
        );
        ui.add_space(10.0);
        if let Some(path) = state.current_file {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}{}", strings.current_file_label, path.display()))
                        .size(13.0)
                        .color(Color32::from_rgb(96, 165, 250)),
                )
                .wrap(),
            );
        }
    } else if state.empty_directory {
        ui.label(
            RichText::new(strings.empty_directory_title)
                .size(22.0)
                .color(title_color),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(strings.empty_directory_sub)
                .size(13.0)
                .color(sub_color),
        );
        if let Some(dir) = state.directory_dir {
            ui.add_space(14.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}{}", strings.current_file_label, dir.display()))
                        .size(12.0)
                        .color(sub_color),
                )
                .wrap(),
            );
        }
    } else {
        ui.label(
            RichText::new(strings.drop_hint_title)
                .size(22.0)
                .color(title_color),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(strings.drop_hint_sub)
                .size(13.0)
                .color(sub_color),
        );
        if let Some(path) = state.current_file {
            ui.add_space(18.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("{}{}", strings.current_file_label, path.display()))
                        .size(13.0)
                        .color(Color32::from_rgb(96, 165, 250)),
                )
                .wrap(),
            );
        }
        ui.add_space(14.0);
        let status_text = match state.startup_elapsed_ms {
            Some(ms) => format!("{} · {:.1} ms", strings.ready_status, ms),
            None => strings.ready_status.to_owned(),
        };
        ui.label(RichText::new(status_text).size(11.5).color(sub_color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Lang, Strings};
    use egui::Vec2;

    const SIZE: Vec2 = Vec2::new(800.0, 600.0);

    fn drop_hint_state(strings: &Strings) -> PlaceholderState<'_> {
        PlaceholderState {
            dark_mode: true,
            hovered_file: false,
            loading_error: None,
            scan_error: false,
            pending_decode: false,
            scanning: false,
            empty_directory: false,
            current_file: None,
            directory_dir: None,
            startup_elapsed_ms: Some(123.4),
            strings,
        }
    }

    fn run_frame(ctx: &egui::Context, state: &PlaceholderState<'_>, pointer: egui::Pos2) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
            events: vec![egui::Event::PointerMoved(pointer)],
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| show(ui.ctx(), state));
        // No GPU in a unit test: discard the font-atlas deltas explicitly (the
        // epaint guard panics when a TexturesDelta is dropped unapplied).
        output.textures_delta.clear();
    }

    #[test]
    fn placeholder_does_not_swallow_pointer_input() {
        // M5b review regression: with the old `CentralPanel` the root Ui's
        // available rect was consumed, `is_pointer_over_egui()` returned true
        // everywhere, and egui-winit marked right-click / side buttons as
        // consumed. The Background Area must keep them free.
        let ctx = egui::Context::default();
        let strings = Strings::for_lang(Lang::EnUs);
        let state = drop_hint_state(&strings);
        let center = egui::pos2(SIZE.x * 0.5, SIZE.y * 0.5);
        let corner = egui::pos2(5.0, 5.0);
        // The first pass is the Area's sizing pass; run a few frames so the
        // Area reaches its full-window size.
        for _ in 0..3 {
            run_frame(&ctx, &state, center);
        }
        for pointer in [center, corner] {
            run_frame(&ctx, &state, pointer);
            assert!(
                !ctx.is_pointer_over_egui(),
                "placeholder must not claim pointer at {pointer:?}"
            );
            assert!(!ctx.egui_wants_pointer_input(), "pointer must pass through");
            assert_eq!(
                ctx.layer_id_at(pointer).map(|layer| layer.order),
                Some(Order::Background),
                "top layer at {pointer:?} must be the non-interactive background"
            );
        }
    }

    #[test]
    fn error_and_empty_pages_also_pass_pointer_events_through() {
        let ctx = egui::Context::default();
        let strings = Strings::for_lang(Lang::EnUs);
        let pointer = egui::pos2(SIZE.x * 0.5, SIZE.y * 0.5);
        let mut state = drop_hint_state(&strings);
        state.loading_error = Some("cannot decode: broken file");
        for _ in 0..3 {
            run_frame(&ctx, &state, pointer);
        }
        assert!(!ctx.is_pointer_over_egui());
        state.loading_error = None;
        state.empty_directory = true;
        for _ in 0..2 {
            run_frame(&ctx, &state, pointer);
        }
        assert!(!ctx.is_pointer_over_egui());
    }

    #[test]
    fn a_central_panel_would_have_consumed_the_whole_window() {
        // Documents the root cause this module avoids: a CentralPanel inside
        // `run_ui` eats the root Ui's available rect, so egui reports the
        // pointer as over-egui everywhere.
        let ctx = egui::Context::default();
        let pointer = egui::pos2(SIZE.x * 0.5, SIZE.y * 0.5);
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SIZE)),
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.label("placeholder");
                });
            });
            output.textures_delta.clear();
        }
        assert!(ctx.is_pointer_over_egui());
        assert!(ctx.egui_wants_pointer_input());
    }
}
