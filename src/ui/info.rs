//! Toggleable image information panel (I key / context menu).
//!
//! A small self-drawn card anchored to the top-right corner, below the top HUD
//! capsule. It lists localized `(label, value)` rows supplied by the app. The
//! panel never takes keyboard focus and never intercepts pointer input, so the
//! canvas, HUD buttons and global shortcuts keep working while it is open.

use egui::{
    Align2, Area, Color32, Context, CornerRadius, Frame, Id, Label, Margin, Order, Painter, Rect,
    RichText, Stroke, Ui, pos2, vec2,
};

use crate::histogram::{BINS, Histogram};

/// Horizontal offset from the window edge.
const EDGE_MARGIN: f32 = 12.0;
/// Vertical offset below the top edge; clears the top HUD capsule.
const TOP_OFFSET: f32 = 56.0;
/// Maximum card width; narrower windows shrink it.
const MAX_WIDTH: f32 = 360.0;
/// Inner padding of the card.
const PADDING: i8 = 12;
/// Height of the histogram canvas in logical points.
const HISTOGRAM_HEIGHT: f32 = 74.0;
/// Space between the last row and the histogram section.
const HISTOGRAM_GAP: f32 = 10.0;

/// Visibility state of the information panel.
#[derive(Debug, Clone, Copy, Default)]
pub struct InfoPanel {
    visible: bool,
}

impl InfoPanel {
    /// Creates a hidden panel.
    pub fn new() -> Self {
        Self { visible: false }
    }

    /// Shows the panel if hidden, hides it if visible.
    pub fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    /// Hides the panel.
    pub fn close(&mut self) {
        self.visible = false;
    }

    /// True while the panel is on screen.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Draws the panel when visible. `rows` are already localized; `histogram`
    /// is the RGB/luminance histogram of the image on the canvas, if computed.
    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ctx: &Context,
        title: &str,
        rows: &[(String, String)],
        histogram: Option<&Histogram>,
        histogram_label: &str,
        dark_mode: bool,
    ) {
        if !self.visible {
            return;
        }
        let palette = Palette::for_mode(dark_mode);
        let screen = ctx.content_rect();
        let width = (screen.width() - 2.0 * EDGE_MARGIN).clamp(0.0, MAX_WIDTH);
        let content_width = (width - 2.0 * f32::from(PADDING)).max(0.0);
        // A plain growing card: `Area::constrain` keeps it on screen. A vertical
        // scroll area cannot be used here because the Area takes its next size
        // from the content it measured, and a scroll area reports the height it
        // was given — the card would never grow past its first (short) frame.
        Area::new(Id::unique("winpic_info_panel"))
            .order(Order::Foreground)
            .anchor(Align2::RIGHT_TOP, vec2(-EDGE_MARGIN, TOP_OFFSET))
            .constrain(true)
            .fade_in(false)
            .movable(false)
            .interactable(false)
            .show(ctx, |ui| {
                ui.set_width(width);
                Frame::NONE
                    .fill(palette.bg)
                    .stroke(Stroke::new(1.0, palette.stroke))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(PADDING, 10))
                    .shadow(palette.shadow)
                    .show(ui, |ui| {
                        ui.set_width(content_width);
                        ui.label(RichText::new(title).size(13.0).strong().color(palette.text));
                        ui.add_space(6.0);
                        for (label, value) in rows {
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.add_sized(
                                    [92.0, 16.0],
                                    Label::new(RichText::new(label).size(11.5).color(palette.sub))
                                        .selectable(false),
                                );
                                ui.add(
                                    Label::new(RichText::new(value).size(11.5).color(palette.text))
                                        .wrap()
                                        .selectable(false),
                                );
                            });
                        }
                        if let Some(histogram) = histogram {
                            ui.add_space(HISTOGRAM_GAP);
                            ui.label(
                                RichText::new(histogram_label)
                                    .size(11.5)
                                    .strong()
                                    .color(palette.sub),
                            );
                            ui.add_space(4.0);
                            paint_histogram(ui, histogram, content_width, &palette);
                        }
                    });
            });
    }
}
/// Paints the RGB + luminance histogram into a `width` x `HISTOGRAM_HEIGHT`
/// canvas. All four channels share one scale (the peak count across channels),
/// so their relative heights are meaningful.
fn paint_histogram(ui: &mut Ui, histogram: &Histogram, width: f32, palette: &Palette) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, HISTOGRAM_HEIGHT), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let canvas = Rect::from_min_max(rect.min + vec2(1.0, 1.0), rect.max - vec2(1.0, 1.0));
    painter.rect_filled(canvas, CornerRadius::same(4), palette.histogram_bg);
    if histogram.is_empty() {
        painter.text(
            canvas.center(),
            Align2::CENTER_CENTER,
            "—",
            egui::FontId::proportional(12.0),
            palette.sub,
        );
        return;
    }
    // Quarter grid lines.
    let grid = Stroke::new(1.0, palette.histogram_grid);
    for quarter in 1..4 {
        let y = canvas.top() + canvas.height() * quarter as f32 / 4.0;
        painter.line_segment([pos2(canvas.left(), y), pos2(canvas.right(), y)], grid);
    }
    let peak = histogram.peak();
    let channels: [(&[u32; BINS], Color32); 4] = [
        (&histogram.luma, palette.histogram_luma),
        (&histogram.red, palette.histogram_red),
        (&histogram.green, palette.histogram_green),
        (&histogram.blue, palette.histogram_blue),
    ];
    for (channel, color) in channels {
        let normalized = Histogram::normalized(channel, peak);
        paint_channel(&painter, canvas, &normalized, color);
    }
    painter.rect_stroke(
        canvas,
        CornerRadius::same(4),
        Stroke::new(1.0, palette.stroke),
        egui::StrokeKind::Inside,
    );
}

/// Paints one normalized channel as a polyline over `canvas`.
fn paint_channel(painter: &Painter, canvas: Rect, normalized: &[f32; BINS], color: Color32) {
    let points: Vec<egui::Pos2> = normalized
        .iter()
        .enumerate()
        .map(|(bin, value)| {
            let x = canvas.left() + canvas.width() * bin as f32 / (BINS - 1) as f32;
            let y = canvas.bottom() - canvas.height() * value.clamp(0.0, 1.0);
            pos2(x, y)
        })
        .collect();
    painter.add(egui::Shape::line(points, Stroke::new(1.2, color)));
}

struct Palette {
    bg: Color32,
    stroke: Color32,
    text: Color32,
    sub: Color32,
    histogram_bg: Color32,
    histogram_grid: Color32,
    histogram_red: Color32,
    histogram_green: Color32,
    histogram_blue: Color32,
    histogram_luma: Color32,
    shadow: egui::Shadow,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color32::from_rgba_unmultiplied(24, 24, 28, 232),
                stroke: Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                text: Color32::from_rgb(240, 240, 244),
                sub: Color32::from_rgb(176, 180, 190),
                histogram_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 8),
                histogram_grid: Color32::from_rgba_unmultiplied(255, 255, 255, 20),
                histogram_red: Color32::from_rgb(248, 113, 113),
                histogram_green: Color32::from_rgb(74, 222, 128),
                histogram_blue: Color32::from_rgb(96, 165, 250),
                histogram_luma: Color32::from_rgb(226, 228, 236),
                shadow: egui::Shadow {
                    offset: [0, 2],
                    blur: 10,
                    spread: 0,
                    color: Color32::from_black_alpha(70),
                },
            }
        } else {
            Self {
                bg: Color32::from_rgba_unmultiplied(250, 250, 252, 238),
                stroke: Color32::from_rgba_unmultiplied(0, 0, 0, 28),
                text: Color32::from_rgb(24, 24, 28),
                sub: Color32::from_rgb(88, 92, 102),
                histogram_bg: Color32::from_rgba_unmultiplied(0, 0, 0, 8),
                histogram_grid: Color32::from_rgba_unmultiplied(0, 0, 0, 22),
                histogram_red: Color32::from_rgb(200, 40, 40),
                histogram_green: Color32::from_rgb(22, 140, 70),
                histogram_blue: Color32::from_rgb(30, 90, 200),
                histogram_luma: Color32::from_rgb(70, 72, 82),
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
    fn new_panel_is_hidden() {
        assert!(!InfoPanel::new().is_visible());
    }

    #[test]
    fn toggle_flips_visibility() {
        let mut panel = InfoPanel::new();
        panel.toggle();
        assert!(panel.is_visible());
        panel.toggle();
        assert!(!panel.is_visible());
    }

    #[test]
    fn close_hides_a_visible_panel() {
        let mut panel = InfoPanel::new();
        panel.toggle();
        panel.close();
        assert!(!panel.is_visible());
        panel.close();
        assert!(!panel.is_visible());
    }

    #[test]
    fn default_is_hidden() {
        assert!(!InfoPanel::default().is_visible());
    }

    #[test]
    fn hidden_panel_does_not_touch_the_context() {
        // An uninitialised context has no fonts or panels: `show` must return
        // before touching it while hidden.
        let ctx = egui::Context::default();
        let mut panel = InfoPanel::new();
        panel.show(
            &ctx,
            "title",
            &[("k".into(), "v".into())],
            None,
            "histogram",
            true,
        );
        assert!(!panel.is_visible());
    }
}
