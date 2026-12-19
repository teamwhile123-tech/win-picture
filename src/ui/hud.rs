//! Floating, auto-hiding HUD drawn over the image canvas.
//!
//! Two capsules are anchored to the top and bottom edges of the window:
//!
//! * the **top bar** shows the file name, image resolution, zoom percentage,
//!   position in the folder (`i/n`), the animation frame indicator and the
//!   active view transform;
//! * the **bottom bar** holds the navigation / view / playback / fullscreen
//!   buttons.
//!
//! The HUD is pure state plus a small painter: it only uses egui primitives
//! (`Area`, `Frame`, `Painter`) and never touches the GPU pipeline. It fades in
//! on pointer activity or hover and fades out 1.5 s after the last activity;
//! once fully hidden the caller can park the event loop in a pure `Wait`.
//!
//! Buttons are self-drawn `Sense::CLICK` widgets (never `FOCUSABLE`), so a HUD
//! click never steals keyboard focus and global shortcuts keep working.

use std::time::{Duration, Instant};

use egui::{
    Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, Label, Margin, Order, Rect,
    RichText, Sense, Stroke, StrokeKind, Ui, vec2,
};

use crate::i18n::Strings;

/// Time without pointer activity before the HUD starts fading out.
pub const IDLE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Duration of one full fade (0 -> 1 or 1 -> 0).
pub const FADE_DURATION: Duration = Duration::from_millis(220);
/// Repaint cadence while a fade is in progress.
const FADE_FRAME: Duration = Duration::from_millis(16);
/// Upper bound for one fade step, so a long stall cannot jump the alpha.
const MAX_FADE_STEP: Duration = Duration::from_millis(250);
/// Maximum capsule width (logical points); narrower windows shrink it.
const MAX_CAPSULE_WIDTH: f32 = 620.0;
/// Horizontal margin from the window edge.
const EDGE_MARGIN: f32 = 12.0;
/// Vertical offset from the window edge.
const TOP_OFFSET: f32 = 10.0;
const BOTTOM_OFFSET: f32 = 12.0;
/// Inner horizontal margin of both capsules.
const CAPSULE_PADDING_X: f32 = 12.0;

/// A button action requested by the HUD. The app applies it after the egui
/// pass has finished (the HUD itself never mutates application state).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HudAction {
    Previous,
    Next,
    Fit,
    ActualSize,
    ZoomIn,
    ZoomOut,
    RotateClockwise,
    RotateCounterClockwise,
    FlipHorizontal,
    FlipVertical,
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
    pub can_previous: bool,
    pub can_next: bool,
    pub fullscreen: bool,
    /// True while the thumbnail filmstrip is toggled on (highlights the T button).
    pub filmstrip: bool,
}

/// Result of drawing the HUD for one frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct HudOutput {
    /// A button was clicked (at most one action per frame).
    pub action: Option<HudAction>,
    /// The pointer is over the HUD (keeps it awake).
    pub pointer_over: bool,
    /// Logical rectangles of the top and bottom capsules drawn this frame.
    /// `None` when the HUD is hidden or a capsule was not drawn. Used by the
    /// app to stop wheel / click input from falling through to the canvas.
    pub rects: [Option<Rect>; 2],
}

/// HUD fade state machine.
#[derive(Debug, Clone, Copy)]
pub struct Hud {
    alpha: f32,
    /// Last time the pointer moved / hovered or a shortcut fired.
    last_activity: Instant,
    /// Last tick time used for delta-time integration.
    last_tick: Instant,
    /// True while a fade animation is running.
    animating: bool,
    /// True when the pointer was over a capsule on the last drawn frame.
    /// Hovering keeps the HUD visible without needing pointer motion.
    pointer_over: bool,
}

impl Default for Hud {
    fn default() -> Self {
        Self::new()
    }
}

impl Hud {
    /// Starts fully hidden, with the idle clock already expired.
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            alpha: 0.0,
            last_activity: now - IDLE_TIMEOUT - FADE_DURATION,
            last_tick: now,
            animating: false,
            pointer_over: false,
        }
    }

    /// Current opacity in `[0, 1]`.
    #[allow(dead_code)] // Public state-machine surface; used by tests.
    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// Registers pointer motion, a hover over the HUD or a shortcut: the HUD
    /// becomes (or stays) fully visible and its idle timer restarts.
    pub fn notify_activity(&mut self, now: Instant) {
        self.last_activity = now;
        if self.alpha <= 0.0 {
            // Start the fade-in clock now: the previous tick may be long ago
            // because a parked HUD renders no frames.
            self.last_tick = now;
        }
        if self.alpha < 1.0 {
            self.animating = true;
        }
    }

    /// Advances the fade by the elapsed time. Returns true while the fade is
    /// still running. `hidden` snaps the HUD to invisible (window minimized,
    /// occluded, or no image on screen).
    pub fn tick(&mut self, now: Instant, hidden: bool) -> bool {
        if hidden {
            self.alpha = 0.0;
            self.animating = false;
            self.pointer_over = false;
            self.last_tick = now;
            self.last_activity = now - IDLE_TIMEOUT - FADE_DURATION;
            return false;
        }
        let elapsed = now.saturating_duration_since(self.last_tick);
        // Hovering a capsule counts as activity: refresh the idle clock so the
        // HUD does not flicker out while the pointer rests on a button.
        if self.pointer_over {
            self.last_activity = now;
        }
        // While fading, clamp the step so a suspended process resumes smoothly;
        // while fully visible only the idle timer matters.
        let dt = if self.animating {
            elapsed.min(MAX_FADE_STEP)
        } else {
            elapsed.min(Duration::from_millis(16))
        };
        self.last_tick = now;
        let idle = now.saturating_duration_since(self.last_activity) >= IDLE_TIMEOUT;
        let target = if idle { 0.0 } else { 1.0 };
        let step = dt.as_secs_f32() / FADE_DURATION.as_secs_f32();
        if self.alpha < target {
            self.alpha = (self.alpha + step).min(target);
        } else if self.alpha > target {
            self.alpha = (self.alpha - step).max(target);
        }
        let still = self.alpha != target;
        self.animating = still;
        still
    }

    /// Earliest instant at which `tick`/`show` must run again, or `None` when
    /// the HUD is fully hidden and parked.
    pub fn next_deadline(&self, now: Instant, hidden: bool) -> Option<Instant> {
        if hidden {
            return None;
        }
        if self.animating {
            return Some(self.last_tick + FADE_FRAME);
        }
        if self.alpha > 0.0 {
            let idle_at = self.last_activity + IDLE_TIMEOUT;
            if now < idle_at {
                return Some(idle_at);
            }
            // Idle timeout elapsed but the fade-out has not started yet.
            return Some(now);
        }
        None
    }

    /// Draws the HUD and returns the requested action, hover state and the
    /// rectangles of the capsules that were actually painted.
    pub fn show(
        &mut self,
        ctx: &Context,
        info: &HudInfo<'_>,
        strings: &Strings,
        dark_mode: bool,
        now: Instant,
    ) -> HudOutput {
        let mut output = HudOutput::default();
        if self.alpha <= 0.0 {
            self.pointer_over = false;
            return output;
        }
        let palette = Palette::for_mode(dark_mode);
        let screen = ctx.content_rect();
        let available = screen.width();
        let capsule_width = (available - 2.0 * EDGE_MARGIN).clamp(0.0, MAX_CAPSULE_WIDTH);
        let mut pointer_over = false;

        // --- Top bar ---------------------------------------------------
        let top = Area::new(Id::unique("winpic_hud_top"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_TOP, vec2(0.0, TOP_OFFSET))
            .constrain(true)
            .fade_in(false)
            .movable(false)
            .interactable(true)
            .sense(Sense::CLICK)
            .show(ctx, |ui| {
                ui.multiply_opacity(self.alpha);
                ui.set_width(capsule_width);
                Frame::NONE
                    .fill(palette.bg)
                    .stroke(Stroke::new(1.0, palette.stroke))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(CAPSULE_PADDING_X as i8, 7))
                    .shadow(palette.shadow)
                    .show(ui, |ui| {
                        ui.set_width((capsule_width - 2.0 * CAPSULE_PADDING_X).max(0.0));
                        ui.set_height(20.0);
                        paint_top_bar(ui, info, strings, &palette);
                    });
            });
        if top.response.container_contains_pointer() {
            pointer_over = true;
        }
        output.rects[0] = Some(top.response.rect);

        // --- Bottom bar ------------------------------------------------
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
                ui.multiply_opacity(self.alpha);
                ui.set_width(capsule_width);
                Frame::NONE
                    .fill(palette.bg)
                    .stroke(Stroke::new(1.0, palette.stroke))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(CAPSULE_PADDING_X as i8, 7))
                    .shadow(palette.shadow)
                    .show(ui, |ui| {
                        ui.set_width((capsule_width - 2.0 * CAPSULE_PADDING_X).max(0.0));
                        ui.set_height(26.0);
                        action = paint_bottom_bar(ui, info, strings, &palette);
                    });
            });
        if bottom.response.container_contains_pointer() {
            pointer_over = true;
        }
        output.rects[1] = Some(bottom.response.rect);
        output.action = action;
        output.pointer_over = pointer_over;
        self.pointer_over = pointer_over;
        if pointer_over {
            self.notify_activity(now);
        }
        output
    }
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
                egui::vec2(name_width, 18.0),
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

/// Paints the bottom bar buttons into `ui` and returns the clicked action.
fn paint_bottom_bar(
    ui: &mut Ui,
    info: &HudInfo<'_>,
    strings: &Strings,
    palette: &Palette,
) -> Option<HudAction> {
    let mut clicked = None;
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
    let buttons: [(&str, HudAction, bool, &str); 13] = [
        (
            "‹",
            HudAction::Previous,
            info.can_previous,
            strings.hud_previous,
        ),
        ("›", HudAction::Next, info.can_next, strings.hud_next),
        ("Fit", HudAction::Fit, true, strings.hud_fit),
        ("1:1", HudAction::ActualSize, true, strings.hud_actual),
        ("-", HudAction::ZoomOut, true, strings.hud_zoom_out),
        ("+", HudAction::ZoomIn, true, strings.hud_zoom_in),
        ("R", HudAction::RotateClockwise, true, strings.hud_rotate_cw),
        (
            "L",
            HudAction::RotateCounterClockwise,
            true,
            strings.hud_rotate_ccw,
        ),
        ("H", HudAction::FlipHorizontal, true, strings.hud_flip_h),
        ("V", HudAction::FlipVertical, true, strings.hud_flip_v),
        (
            play_label,
            HudAction::TogglePlayback,
            info.animated,
            play_tip,
        ),
        (
            if info.fullscreen {
                strings.hud_label_exit_fullscreen
            } else {
                strings.hud_label_fullscreen
            },
            HudAction::ToggleFullscreen,
            true,
            if info.fullscreen {
                strings.hud_exit_fullscreen
            } else {
                strings.hud_fullscreen
            },
        ),
        ("T", HudAction::ToggleFilmstrip, true, strings.hud_filmstrip),
    ];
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
    let available = ui.available_width();
    let (padding, spacing) = [(16.0, 4.0), (10.0, 3.0), (6.0, 2.0), (4.0, 1.0)]
        .into_iter()
        .find(|(padding, spacing)| {
            let total: f32 = text_widths
                .iter()
                .map(|width| width.max(18.0) + padding)
                .sum::<f32>()
                + spacing * (buttons.len() - 1) as f32;
            total <= available
        })
        .unwrap_or((4.0, 1.0));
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
    /// Toggled-on state (highlighted background), used by the T button.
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

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn starts_hidden_and_parked() {
        let hud = Hud::new();
        assert_eq!(hud.alpha(), 0.0);
        assert_eq!(hud.next_deadline(Instant::now(), false), None);
    }

    #[test]
    fn default_output_has_no_action_or_rects() {
        let output = HudOutput::default();
        assert!(output.action.is_none());
        assert!(!output.pointer_over);
        assert_eq!(output.rects, [None, None]);
    }

    #[test]
    fn activity_fades_in_and_stays_visible_until_idle() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        assert!(hud.tick(start, false));
        assert_eq!(hud.alpha(), 0.0);
        // 110 ms later: halfway through the 220 ms fade.
        let mid = start + Duration::from_millis(110);
        assert!(hud.tick(mid, false));
        assert!((hud.alpha() - 0.5).abs() < 0.01);
        let done = start + Duration::from_millis(230);
        assert!(!hud.tick(done, false));
        assert_eq!(hud.alpha(), 1.0);
        // Fully visible: the next deadline is the idle timeout.
        assert_eq!(hud.next_deadline(done, false), Some(start + IDLE_TIMEOUT));
    }

    #[test]
    fn idle_timeout_fades_out_then_parks() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        let visible = start + Duration::from_millis(300);
        hud.tick(visible, false);
        assert_eq!(hud.alpha(), 1.0);
        // No activity: at the idle deadline the fade-out starts.
        let idle = start + IDLE_TIMEOUT;
        assert_eq!(hud.next_deadline(idle, false), Some(idle));
        hud.tick(idle, false);
        assert!(hud.alpha() < 1.0);
        assert!(hud.next_deadline(idle, false).is_some());
        // After a full fade the HUD is parked (no deadline).
        let later = idle + FADE_DURATION + Duration::from_millis(50);
        assert!(!hud.tick(later, false));
        assert_eq!(hud.alpha(), 0.0);
        assert_eq!(hud.next_deadline(later, false), None);
    }

    #[test]
    fn hover_activity_keeps_the_hud_awake() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        hud.tick(start + Duration::from_millis(300), false);
        // Pointer moves at 1400 ms: the idle deadline is pushed out.
        let move_at = start + Duration::from_millis(1400);
        hud.notify_activity(move_at);
        hud.tick(move_at, false);
        assert_eq!(hud.alpha(), 1.0);
        assert_eq!(
            hud.next_deadline(move_at, false),
            Some(move_at + IDLE_TIMEOUT)
        );
    }

    #[test]
    fn hidden_snaps_invisible_and_parks() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        hud.tick(start + Duration::from_millis(300), false);
        assert_eq!(hud.alpha(), 1.0);
        assert!(!hud.tick(start + Duration::from_millis(400), true));
        assert_eq!(hud.alpha(), 0.0);
        assert_eq!(
            hud.next_deadline(start + Duration::from_millis(400), true),
            None
        );
        // Not hidden anymore, but no activity: it stays hidden.
        assert_eq!(
            hud.next_deadline(start + Duration::from_millis(500), false),
            None
        );
    }

    #[test]
    fn hovering_keeps_the_hud_awake() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        hud.tick(start + Duration::from_millis(300), false);
        assert_eq!(hud.alpha(), 1.0);
        // Simulate `show` having seen the pointer over a capsule.
        hud.pointer_over = true;
        // Well past the idle timeout, still hovering: the idle clock is
        // refreshed on every tick, so the HUD stays fully visible.
        let hover_at = start + Duration::from_secs(5);
        assert!(!hud.tick(hover_at, false));
        assert_eq!(hud.alpha(), 1.0);
        assert_eq!(
            hud.next_deadline(hover_at, false),
            Some(hover_at + IDLE_TIMEOUT)
        );
        // Leaving the capsule lets it fade out again.
        hud.pointer_over = false;
        let leave_at = hover_at + Duration::from_millis(16);
        hud.tick(leave_at, false);
        let idle_at = hover_at + IDLE_TIMEOUT;
        assert_eq!(hud.next_deadline(idle_at, false), Some(idle_at));
        hud.tick(idle_at, false);
        assert!(hud.alpha() < 1.0);
    }

    #[test]
    fn long_stall_does_not_jump_alpha() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        hud.tick(start, false);
        // Simulate a 5 s stall in the middle of the fade-in.
        let resumed = start + Duration::from_secs(5);
        hud.tick(resumed, false);
        assert!(hud.alpha() <= 0.26, "alpha jumped to {}", hud.alpha());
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
            can_previous: true,
            can_next: true,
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

    #[test]
    fn fade_in_after_parked_starts_from_zero() {
        let mut hud = Hud::new();
        let start = t0();
        hud.notify_activity(start);
        hud.tick(start, false);
        assert_eq!(hud.alpha(), 0.0);
        hud.tick(start + Duration::from_millis(55), false);
        assert!((hud.alpha() - 0.25).abs() < 0.02);
    }
}
