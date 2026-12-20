//! Floating, hover-revealed HUD drawn over the image canvas.
//!
//! Two independent capsules are anchored to the top and bottom edges of the
//! window:
//!
//! * the **top bar** shows the file name, image resolution, zoom percentage,
//!   position in the folder (`i/n`), the animation frame indicator and the
//!   active view transform;
//! * the **bottom bar** holds the 7 localized view / rotation / playback /
//!   fullscreen / filmstrip buttons.
//!
//! Both capsules follow the same hover-zone model as the side edge-navigation
//! chevron pills: they are hidden during normal viewing (center cursor), and
//! each appears independently only while the pointer is inside its own edge
//! reveal zone (or over the already-drawn capsule). When the pointer leaves
//! the zone or the window, the capsule hides immediately with zero timers and
//! zero idle CPU wake-ups in `ControlFlow::Wait`.
//!
//! Buttons are self-drawn `Sense::CLICK` widgets (never `FOCUSABLE`), so a HUD
//! click never steals keyboard focus and global shortcuts keep working.

use egui::{
    Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, Label, Margin, Order, Pos2,
    Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};

use crate::i18n::Strings;

/// Maximum capsule width (logical points); narrower windows shrink it.
const MAX_CAPSULE_WIDTH: f32 = 620.0;
/// Horizontal margin from the window edge.
const EDGE_MARGIN: f32 = 12.0;
/// Vertical offset from the window edge.
const TOP_OFFSET: f32 = 10.0;
const BOTTOM_OFFSET: f32 = 12.0;
/// Inner horizontal margin of both capsules.
const CAPSULE_PADDING_X: f32 = 12.0;
/// Height of the top reveal band (logical points). The top capsule occupies
/// `10..44 pt`, leaving a 16 pt buffer below it (matching edge-nav hover).
const TOP_REVEAL_HEIGHT: f32 = 60.0;
/// Height of the bottom reveal band (logical points). The bottom capsule
/// occupies `H-52..H-12 pt`; matching `filmstrip::BOTTOM_OFFSET` (64 pt) leaves
/// a 12 pt buffer above the capsule without overlapping the filmstrip card.
const BOTTOM_REVEAL_HEIGHT: f32 = 64.0;

/// A button action requested by the HUD. The app applies it after the egui
/// pass has finished (the HUD itself never mutates application state).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudAction {
    Fit,
    ActualSize,
    RotateClockwise,
    RotateCounterClockwise,
    TogglePlayback,
    ToggleFullscreen,
    ToggleFilmstrip,
}

/// Everything the HUD needs to render one frame. Borrows the file name and
/// the localized strings so the HUD never owns application state.
pub struct HudInfo<'a> {
    pub file_name: &'a str,
    /// Resolution of the source image (width, height).
    pub image_size: (u32, u32),
    /// Resolution after the view transform (width/height swapped for odd
    /// rotations).
    pub display_size: (u32, u32),
    pub zoom_percent: f64,
    /// Zero-based index of the displayed image in the folder listing.
    pub index: usize,
    /// Number of images in the folder listing.
    pub count: usize,
    /// `Some((frame_index, frame_count))` for an animated image.
    pub frame: Option<(usize, usize)>,
    pub playing: bool,
    pub animated: bool,
    /// Clockwise quarter turns (0..3).
    pub rotation: u8,
    pub flipped: bool,
    pub fullscreen: bool,
    /// True while the thumbnail filmstrip is toggled on (highlights the button).
    pub filmstrip: bool,
}

/// Which HUD capsules should be visible for the current pointer position.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HudHover {
    pub top: bool,
    pub bottom: bool,
}

/// Result of drawing the HUD for one frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct HudOutput {
    /// A button was clicked (at most one action per frame).
    pub action: Option<HudAction>,
    /// Logical rectangles of the top and bottom capsules drawn this frame.
    /// `None` when a capsule was not drawn. Used by the app to stop wheel /
    /// click input from falling through to the canvas.
    pub rects: [Option<Rect>; 2],
}

/// Top edge reveal zone in logical points.
pub fn top_reveal_zone(screen: Rect) -> Rect {
    let height = TOP_REVEAL_HEIGHT.min(screen.height());
    Rect::from_min_size(screen.min, vec2(screen.width(), height))
}

/// Bottom edge reveal zone in logical points.
pub fn bottom_reveal_zone(screen: Rect) -> Rect {
    let height = BOTTOM_REVEAL_HEIGHT.min(screen.height());
    Rect::from_min_size(
        pos2(screen.min.x, screen.max.y - height),
        vec2(screen.width(), height),
    )
}

/// Computes independent top/bottom capsule visibility for logical pointer
/// position `pos`. Including the rectangles drawn on the previous frame keeps
/// a visible capsule open even if its painted height slightly exceeds the
/// nominal reveal band.
pub fn hover_state(screen: Rect, pos: Option<Pos2>, rects: [Option<Rect>; 2]) -> HudHover {
    let Some(pos) = pos else {
        return HudHover::default();
    };
    let top = top_reveal_zone(screen).contains(pos) || rects[0].is_some_and(|r| r.contains(pos));
    let bottom =
        bottom_reveal_zone(screen).contains(pos) || rects[1].is_some_and(|r| r.contains(pos));
    HudHover { top, bottom }
}

/// Draws whichever HUD capsules are currently hovered and returns the
/// requested action plus the rectangles of the capsules actually painted.
pub fn show(
    ctx: &Context,
    info: &HudInfo<'_>,
    strings: &Strings,
    dark_mode: bool,
    hover: HudHover,
) -> HudOutput {
    let mut output = HudOutput::default();
    if !hover.top && !hover.bottom {
        return output;
    }
    let palette = Palette::for_mode(dark_mode);
    let screen = ctx.content_rect();
    let available = screen.width();
    let capsule_width = (available - 2.0 * EDGE_MARGIN).clamp(0.0, MAX_CAPSULE_WIDTH);
    let max_inner_width = (capsule_width - 2.0 * CAPSULE_PADDING_X).max(0.0);

    if hover.top {
        let top = Area::new(Id::unique("winpic_hud_top"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_TOP, vec2(0.0, TOP_OFFSET))
            .constrain(true)
            .fade_in(false)
            .movable(false)
            .interactable(true)
            .sense(Sense::CLICK)
            .show(ctx, |ui| {
                ui.set_width(capsule_width);
                Frame::NONE
                    .fill(palette.bg)
                    .stroke(Stroke::new(1.0, palette.stroke))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(CAPSULE_PADDING_X as i8, 7))
                    .shadow(palette.shadow)
                    .show(ui, |ui| {
                        ui.set_width(max_inner_width);
                        ui.set_height(20.0);
                        paint_top_bar(ui, info, strings, &palette);
                    });
            });
        output.rects[0] = Some(top.response.rect);
    }

    if hover.bottom {
        let mut action = None;
        let bottom = Area::new(Id::unique("winpic_hud_bottom"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -BOTTOM_OFFSET))
            .constrain(true)
            .fade_in(false)
            .movable(false)
            .interactable(true)
            .sense(Sense::CLICK)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(palette.bg)
                    .stroke(Stroke::new(1.0, palette.stroke))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(CAPSULE_PADDING_X as i8, 7))
                    .shadow(palette.shadow)
                    .show(ui, |ui| {
                        ui.set_max_width(max_inner_width);
                        ui.set_height(26.0);
                        action = paint_bottom_bar(ui, info, strings, &palette, max_inner_width);
                    });
            });
        output.rects[1] = Some(bottom.response.rect);
        output.action = action;
    }

    output
}

/// Picks the metadata detail level and file-name width that fits `content_width`.
///
/// `measure` returns the total width of a metadata row (without the gap
/// before the file name). The three levels drop the optional parts in order:
/// full `source → display` resolution, then the frame-label prefix. If even
/// the leanest row does not leave room for a 40 pt file name, the name is
/// omitted (`0.0`) and the caller clips the row to the capsule.
fn fit_top_bar(
    info: &HudInfo<'_>,
    strings: &Strings,
    palette: &Palette,
    content_width: f32,
    measure: impl Fn(&[(String, Color32)]) -> f32,
) -> (Vec<(String, Color32)>, f32) {
    const SPACING: f32 = 8.0;
    const MIN_NAME_WIDTH: f32 = 40.0;
    const MAX_NAME_WIDTH: f32 = 320.0;
    for (full_resolution, frame_prefix) in [(true, true), (false, true), (false, false)] {
        let items = top_bar_items(info, strings, palette, full_resolution, frame_prefix);
        let name_room = content_width - measure(&items) - SPACING;
        if name_room >= MIN_NAME_WIDTH {
            return (items, name_room.min(MAX_NAME_WIDTH));
        }
    }
    let items = top_bar_items(info, strings, palette, false, false);
    (items, 0.0)
}

/// Paints the top bar contents (file name + metadata) into `ui`.
///
/// The metadata is built from richest to leanest so the bar always fits the
/// capsule: at the minimum window width (420 pt) a rotated animated image can
/// show resolution, zoom, index, frame counter and transform marks at once,
/// so the optional parts are dropped in priority order and the file name
/// yields space first.
fn paint_top_bar(ui: &mut Ui, info: &HudInfo<'_>, strings: &Strings, palette: &Palette) {
    let meta_font = FontId::proportional(11.5);
    let spacing = 8.0;
    let content_width = ui.available_width();
    let painter = ui.painter().clone();
    let (items, name_width) = fit_top_bar(info, strings, palette, content_width, |items| {
        items
            .iter()
            .map(|(text, color)| {
                painter
                    .layout_no_wrap(text.clone(), meta_font.clone(), *color)
                    .size()
                    .x
            })
            .sum::<f32>()
            + spacing * items.len().saturating_sub(1) as f32
    });
    // Never paint outside the capsule even in the extreme fallback.
    let clip = ui.clip_rect();
    ui.set_clip_rect(clip);
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = spacing;
        if name_width >= 8.0 {
            ui.allocate_ui_with_layout(
                vec2(name_width, 18.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        Label::new(RichText::new(info.file_name).size(13.0).color(palette.text))
                            .truncate()
                            .selectable(false),
                    )
                    .on_hover_text(info.file_name);
                },
            );
        }
        for (text, color) in &items {
            ui.add(Label::new(RichText::new(text).size(11.5).color(*color)).selectable(false));
        }
    });
}

/// Builds the top-bar metadata items for the requested detail level.
fn top_bar_items(
    info: &HudInfo<'_>,
    strings: &Strings,
    palette: &Palette,
    full_resolution: bool,
    frame_prefix: bool,
) -> Vec<(String, Color32)> {
    let mut meta: Vec<(String, Color32)> = Vec::new();
    if full_resolution && info.display_size != info.image_size {
        meta.push((
            format!(
                "{}×{} → {}×{}",
                info.image_size.0, info.image_size.1, info.display_size.0, info.display_size.1
            ),
            palette.sub,
        ));
    } else {
        meta.push((
            format!("{}×{}", info.display_size.0, info.display_size.1),
            palette.sub,
        ));
    }
    meta.push((format!("{:.0}%", info.zoom_percent), palette.sub));
    if info.count > 0 {
        meta.push((format!("{} / {}", info.index + 1, info.count), palette.sub));
    }
    if let Some((frame, total)) = info.frame {
        let text = if frame_prefix {
            format!("{} {}/{}", strings.hud_frame_label, frame + 1, total)
        } else {
            format!("{}/{}", frame + 1, total)
        };
        meta.push((text, palette.accent));
    }
    let mut marks = String::new();
    match info.rotation {
        1 => marks.push_str("R90°"),
        2 => marks.push_str("R180°"),
        3 => marks.push_str("R270°"),
        _ => {}
    }
    if info.flipped {
        if !marks.is_empty() {
            marks.push(' ');
        }
        marks.push_str("H-Flip");
    }
    if !marks.is_empty() {
        meta.push((marks, palette.accent));
    }
    meta
}

/// Builds the 7 localized bottom-bar buttons: `(label, action, enabled, tooltip)`.
fn bottom_buttons<'a>(
    info: &HudInfo<'_>,
    strings: &'a Strings,
) -> [(&'a str, HudAction, bool, &'a str); 7] {
    let play_label = if info.playing && info.animated {
        strings.hud_label_pause
    } else {
        strings.hud_label_play
    };
    let play_tip = if info.animated {
        if info.playing {
            strings.hud_pause
        } else {
            strings.hud_play
        }
    } else {
        strings.hud_static
    };
    let (fullscreen_label, fullscreen_tip) = if info.fullscreen {
        (
            strings.hud_label_exit_fullscreen,
            strings.hud_exit_fullscreen,
        )
    } else {
        (strings.hud_label_fullscreen, strings.hud_fullscreen)
    };
    [
        (strings.hud_label_fit, HudAction::Fit, true, strings.hud_fit),
        (
            strings.hud_label_actual,
            HudAction::ActualSize,
            true,
            strings.hud_actual,
        ),
        (
            strings.hud_label_rotate_cw,
            HudAction::RotateClockwise,
            true,
            strings.hud_rotate_cw,
        ),
        (
            strings.hud_label_rotate_ccw,
            HudAction::RotateCounterClockwise,
            true,
            strings.hud_rotate_ccw,
        ),
        (
            play_label,
            HudAction::TogglePlayback,
            info.animated,
            play_tip,
        ),
        (
            fullscreen_label,
            HudAction::ToggleFullscreen,
            true,
            fullscreen_tip,
        ),
        (
            strings.hud_label_filmstrip,
            HudAction::ToggleFilmstrip,
            true,
            strings.hud_filmstrip,
        ),
    ]
}

/// Picks the largest `(padding, spacing)` that lets a row of buttons with
/// `text_widths` fit inside `available`, returning `(padding, spacing, total_width)`.
fn fit_bottom_bar(text_widths: &[f32], available: f32) -> (f32, f32, f32) {
    let row_width = |padding: f32, spacing: f32| {
        text_widths
            .iter()
            .map(|width| width.max(18.0) + padding)
            .sum::<f32>()
            + spacing * text_widths.len().saturating_sub(1) as f32
    };
    for (padding, spacing) in [(16.0, 4.0), (12.0, 3.0), (8.0, 2.0), (4.0, 1.0)] {
        let total = row_width(padding, spacing);
        if total <= available {
            return (padding, spacing, total);
        }
    }
    let (padding, spacing) = (4.0, 1.0);
    (padding, spacing, row_width(padding, spacing).min(available))
}

/// Paints the 7 localized bottom bar buttons into `ui` and returns the clicked
/// action.
fn paint_bottom_bar(
    ui: &mut Ui,
    info: &HudInfo<'_>,
    strings: &Strings,
    palette: &Palette,
    max_width: f32,
) -> Option<HudAction> {
    let mut clicked = None;
    let buttons = bottom_buttons(info, strings);
    // Choose padding and spacing so the row fits the narrowest supported
    // window (420 pt) without spilling out of the capsule.
    let font = FontId::proportional(13.0);
    let text_widths: Vec<f32> = buttons
        .iter()
        .map(|(label, _, _, _)| {
            ui.painter()
                .layout_no_wrap((*label).to_owned(), font.clone(), palette.text)
                .size()
                .x
        })
        .collect();
    let (padding, spacing, total_width) = fit_bottom_bar(&text_widths, max_width);
    ui.set_width(total_width);
    // Never paint horizontally outside the capsule even in the extreme fallback.
    let row_min_x = ui.cursor().min.x;
    let mut clip = ui.clip_rect();
    clip.min.x = clip.min.x.max(row_min_x);
    clip.max.x = clip.max.x.min(row_min_x + total_width);
    ui.set_clip_rect(clip);
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = spacing;
        for ((label, action, enabled, tooltip), text_width) in
            buttons.into_iter().zip(text_widths.iter().copied())
        {
            if let Some(clicked_action) = paint_button(
                ui,
                label,
                ButtonSpec {
                    text_width,
                    action,
                    enabled,
                    padding,
                    active: action == HudAction::ToggleFilmstrip && info.filmstrip,
                },
                palette,
                tooltip,
            ) {
                clicked = Some(clicked_action);
            }
        }
    });
    clicked
}

/// Paints one self-drawn HUD button. Uses a plain `Sense::CLICK` widget (no
/// `FOCUSABLE` flag), so clicking it never steals keyboard focus from the
/// global shortcuts.
struct ButtonSpec {
    text_width: f32,
    action: HudAction,
    enabled: bool,
    padding: f32,
    /// Toggled-on state (highlighted background), used by the filmstrip button.
    active: bool,
}

fn paint_button(
    ui: &mut Ui,
    label: &str,
    spec: ButtonSpec,
    palette: &Palette,
    tooltip: &str,
) -> Option<HudAction> {
    let ButtonSpec {
        text_width,
        action,
        enabled,
        padding,
        active,
    } = spec;
    let text_color = if enabled { palette.text } else { palette.sub };
    let text =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(13.0), text_color);
    let desired = vec2(text_width.max(18.0) + padding, 26.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::CLICK);
    let hovered = enabled && response.hovered();
    let fill = if !enabled {
        palette.button_disabled
    } else if hovered {
        palette.button_hover
    } else if active {
        palette.button_active
    } else {
        palette.button
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::NONE,
        StrokeKind::Inside,
    );
    let pos = rect.center() - text.size() * 0.5;
    ui.painter().galley(pos, text, text_color);
    let response = response.on_hover_text(tooltip);
    if enabled && response.clicked() {
        Some(action)
    } else {
        None
    }
}

/// Colours for dark / light system themes. The capsules use a slightly
/// translucent fill so the image stays visible underneath.
struct Palette {
    bg: Color32,
    stroke: Color32,
    text: Color32,
    sub: Color32,
    accent: Color32,
    button: Color32,
    button_hover: Color32,
    button_active: Color32,
    button_disabled: Color32,
    shadow: egui::Shadow,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color32::from_rgba_unmultiplied(24, 24, 28, 224),
                stroke: Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                text: Color32::from_rgb(240, 240, 244),
                sub: Color32::from_rgb(176, 180, 190),
                accent: Color32::from_rgb(126, 184, 255),
                button: Color32::from_rgba_unmultiplied(255, 255, 255, 18),
                button_hover: Color32::from_rgba_unmultiplied(255, 255, 255, 48),
                button_active: Color32::from_rgba_unmultiplied(126, 184, 255, 70),
                button_disabled: Color32::from_rgba_unmultiplied(255, 255, 255, 6),
                shadow: egui::Shadow {
                    offset: [0, 2],
                    blur: 10,
                    spread: 0,
                    color: Color32::from_black_alpha(70),
                },
            }
        } else {
            Self {
                bg: Color32::from_rgba_unmultiplied(250, 250, 252, 232),
                stroke: Color32::from_rgba_unmultiplied(0, 0, 0, 28),
                text: Color32::from_rgb(24, 24, 28),
                sub: Color32::from_rgb(88, 92, 102),
                accent: Color32::from_rgb(22, 96, 200),
                button: Color32::from_rgba_unmultiplied(0, 0, 0, 10),
                button_hover: Color32::from_rgba_unmultiplied(0, 0, 0, 32),
                button_active: Color32::from_rgba_unmultiplied(22, 96, 200, 60),
                button_disabled: Color32::from_rgba_unmultiplied(0, 0, 0, 4),
                shadow: egui::Shadow {
                    offset: [0, 2],
                    blur: 10,
                    spread: 0,
                    color: Color32::from_black_alpha(36),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_output_has_no_action_or_rects() {
        let output = HudOutput::default();
        assert!(output.action.is_none());
        assert_eq!(output.rects, [None, None]);
    }

    #[test]
    fn reveal_zones_are_independent_edge_bands() {
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(1120.0, 720.0));
        let top = top_reveal_zone(screen);
        let bottom = bottom_reveal_zone(screen);
        assert_eq!(top.min, pos2(0.0, 0.0));
        assert_eq!(top.max, pos2(1120.0, TOP_REVEAL_HEIGHT));
        assert_eq!(bottom.min, pos2(0.0, 720.0 - BOTTOM_REVEAL_HEIGHT));
        assert_eq!(bottom.max, pos2(1120.0, 720.0));
        assert!(!top.intersects(bottom));

        // Tiny heights clamp instead of overflowing.
        let tiny = Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 40.0));
        assert_eq!(top_reveal_zone(tiny).height(), 40.0);
        assert_eq!(bottom_reveal_zone(tiny).height(), 40.0);
    }

    #[test]
    fn hover_state_reveals_each_capsule_independently() {
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(1120.0, 720.0));
        // No cursor (e.g. CursorLeft / initial launch): both hidden.
        assert_eq!(
            hover_state(screen, None, [None, None]),
            HudHover {
                top: false,
                bottom: false,
            }
        );
        // Center of the image: both hidden.
        assert_eq!(
            hover_state(screen, Some(pos2(560.0, 360.0)), [None, None]),
            HudHover {
                top: false,
                bottom: false,
            }
        );
        // Top edge: only top capsule.
        assert_eq!(
            hover_state(screen, Some(pos2(560.0, 12.0)), [None, None]),
            HudHover {
                top: true,
                bottom: false,
            }
        );
        // Bottom edge: only bottom capsule.
        assert_eq!(
            hover_state(screen, Some(pos2(560.0, 700.0)), [None, None]),
            HudHover {
                top: false,
                bottom: true,
            }
        );
        // Filmstrip band (just above bottom reveal zone) does not trigger bottom HUD.
        assert_eq!(
            hover_state(screen, Some(pos2(560.0, 640.0)), [None, None]),
            HudHover {
                top: false,
                bottom: false,
            }
        );
        // Already-drawn capsule rect keeps the capsule open even slightly past the band.
        let top_rect = Rect::from_min_size(pos2(300.0, 10.0), vec2(520.0, 60.0));
        assert_eq!(
            hover_state(screen, Some(pos2(560.0, 65.0)), [Some(top_rect), None]),
            HudHover {
                top: true,
                bottom: false,
            }
        );
        // Outside both the band and the drawn rect: hides cleanly.
        assert_eq!(
            hover_state(screen, Some(pos2(560.0, 120.0)), [Some(top_rect), None]),
            HudHover {
                top: false,
                bottom: false,
            }
        );
    }

    #[test]
    fn bottom_buttons_are_the_seven_localized_actions() {
        let info = narrow_info();
        let zh = Strings::for_lang(crate::i18n::Lang::ZhCn);
        let zh_buttons = bottom_buttons(&info, &zh);
        assert_eq!(zh_buttons.len(), 7);
        let zh_labels: Vec<&str> = zh_buttons.iter().map(|(label, _, _, _)| *label).collect();
        assert_eq!(
            zh_labels,
            vec!["适应", "1:1", "顺时针", "逆时针", "暂停", "退出", "缩略图"]
        );

        let en = Strings::for_lang(crate::i18n::Lang::EnUs);
        let mut static_info = narrow_info();
        static_info.animated = false;
        static_info.playing = false;
        static_info.fullscreen = false;
        let en_buttons = bottom_buttons(&static_info, &en);
        assert_eq!(en_buttons.len(), 7);
        let en_labels: Vec<&str> = en_buttons.iter().map(|(label, _, _, _)| *label).collect();
        assert_eq!(
            en_labels,
            vec!["Fit", "1:1", "CW", "CCW", "Play", "Fullscreen", "Strip"]
        );
        // Play button stays disabled on static images.
        assert!(!en_buttons[4].2);
        // Tooltips preserve keyboard shortcut hints.
        assert!(zh_buttons[2].3.contains("(R)"));
        assert!(en_buttons[2].3.contains("(R)"));
    }

    #[test]
    fn fit_bottom_bar_adapts_padding_for_narrow_windows() {
        // Approximate widths for the 7 Chinese buttons at 13 pt.
        let zh_widths = [26.0, 18.0, 39.0, 39.0, 26.0, 26.0, 39.0];
        let (padding, spacing, total) = fit_bottom_bar(&zh_widths, 372.0);
        assert_eq!((padding, spacing), (16.0, 4.0));
        assert!(total <= 372.0, "total={total}");

        // Tighter available width drops padding/spacing so nothing overflows.
        let (padding, spacing, total) = fit_bottom_bar(&zh_widths, 280.0);
        assert!(padding < 16.0);
        assert!(spacing < 4.0);
        assert!(total <= 280.0, "total={total}");
    }

    fn narrow_info() -> HudInfo<'static> {
        HudInfo {
            file_name: "a_really_long_animated_file_name.webp",
            image_size: (4000, 3000),
            display_size: (3000, 4000),
            zoom_percent: 100.0,
            index: 9,
            count: 120,
            frame: Some((299, 600)),
            playing: true,
            animated: true,
            rotation: 3,
            flipped: true,
            fullscreen: true,
            filmstrip: true,
        }
    }

    #[test]
    fn top_bar_drops_optional_detail_at_the_minimum_width() {
        let info = narrow_info();
        let strings = Strings::for_lang(crate::i18n::Lang::ZhCn);
        let palette = Palette::for_mode(true);
        // 420 pt window: capsule is 396 pt, content 372 pt. Measure each
        // metadata item at a fixed width to model the font metrics.
        // Extra width models the longer `source → display` and prefixed
        // frame labels.
        let measure = |items: &[(String, Color32)]| {
            items
                .iter()
                .map(|(text, _)| {
                    60.0 + if text.contains('→') { 20.0 } else { 0.0 }
                        + if text.starts_with("帧") { 30.0 } else { 0.0 }
                })
                .sum::<f32>()
        };
        let (items, name_width) = fit_top_bar(&info, &strings, &palette, 372.0, measure);
        // Full detail: 350 + 8 -> 14 pt for the name (too narrow); without
        // the arrow 330 + 8 -> 34 pt (still too narrow); the leanest row
        // 300 + 8 -> 64 pt fits.
        assert!((40.0..=320.0).contains(&name_width), "{name_width}");
        // Full `source → display` and the frame prefix were dropped.
        assert!(!items.iter().any(|(text, _)| text.contains('→')));
        assert!(items.iter().any(|(text, _)| text == "3000×4000"));
        assert!(items.iter().any(|(text, _)| text == "300/600"));
        assert!(items.iter().any(|(text, _)| text.contains("R270°")));
        assert!(items.iter().any(|(text, _)| text.contains("H-Flip")));
    }

    #[test]
    fn top_bar_keeps_full_detail_on_wide_windows() {
        let info = narrow_info();
        let strings = Strings::for_lang(crate::i18n::Lang::EnUs);
        let palette = Palette::for_mode(false);
        let measure = |items: &[(String, Color32)]| {
            items
                .iter()
                .map(|(text, _)| {
                    60.0 + if text.contains('→') { 20.0 } else { 0.0 }
                        + if text.starts_with("Frame") { 30.0 } else { 0.0 }
                })
                .sum::<f32>()
        };
        let (items, name_width) = fit_top_bar(&info, &strings, &palette, 600.0, measure);
        // 600 - 350 - 8 = 242 pt for the name; every detail level is kept.
        assert!((name_width - 242.0).abs() < 0.01, "{name_width}");
        assert!(items.iter().any(|(text, _)| text.contains('→')));
        assert!(items.iter().any(|(text, _)| text.starts_with("Frame")));
    }

    #[test]
    fn top_bar_never_overflows_when_metadata_alone_is_too_wide() {
        let info = narrow_info();
        let strings = Strings::for_lang(crate::i18n::Lang::ZhCn);
        let palette = Palette::for_mode(true);
        let measure = |items: &[(String, Color32)]| items.len() as f32 * 200.0;
        let (items, name_width) = fit_top_bar(&info, &strings, &palette, 372.0, measure);
        // No room for the name; the caller clips the metadata row.
        assert_eq!(name_width, 0.0);
        assert!(items.iter().any(|(text, _)| text.contains("R270°")));
    }

    #[test]
    fn top_bar_wide_detail_keeps_identity_resolution_without_arrow() {
        let mut info = narrow_info();
        info.display_size = info.image_size;
        info.rotation = 0;
        info.flipped = false;
        let strings = Strings::for_lang(crate::i18n::Lang::EnUs);
        let palette = Palette::for_mode(true);
        let items = top_bar_items(&info, &strings, &palette, true, true);
        assert!(items.iter().any(|(text, _)| text == "4000×3000"));
        assert!(!items.iter().any(|(text, _)| text.contains('→')));
    }
}
