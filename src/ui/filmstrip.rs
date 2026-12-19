//! Horizontal thumbnail filmstrip overlay (M5a, toggled with `T`).
//!
//! A self-drawn card anchored to the bottom center of the window, above the
//! bottom HUD capsule. It shows one thumbnail per image in the mounted
//! directory, highlights the image currently on the canvas, scrolls with the
//! mouse wheel, and reports a click so the app can navigate to that image.
//!
//! The strip is a normal (interactive) `Area`: the app uses the returned
//! rectangle to keep wheel/click input from falling through to the canvas and
//! drives the scroll offset itself (see [`Filmstrip::scroll_by`]). Only the
//! items intersecting the scroll viewport are drawn and hit-tested, so a
//! directory with thousands of images stays cheap. Thumbnails are
//! `TextureId`s owned and loaded by the app; the strip only paints them.

use std::ops::Range;
use std::path::PathBuf;

use egui::scroll_area::{DragScroll, ScrollBarVisibility, ScrollSource};
use egui::{
    Align2, Area, Color32, Context, CornerRadius, FontId, Frame, Id, Margin, Order, Rect, Sense,
    Stroke, StrokeKind, TextureId, pos2, vec2,
};

/// Logical width of one thumbnail cell.
pub const ITEM_WIDTH: f32 = 96.0;
/// Logical height of one thumbnail cell.
pub const ITEM_HEIGHT: f32 = 64.0;
/// Horizontal gap between cells.
pub const ITEM_GAP: f32 = 6.0;
/// Vertical padding inside the card (top and bottom).
const CARD_PADDING_Y: f32 = 6.0;
/// Height of the whole card: the row plus the vertical padding.
pub const CARD_HEIGHT: f32 = ITEM_HEIGHT + 2.0 * CARD_PADDING_Y;
/// Distance between the filmstrip and the bottom window edge; clears the
/// bottom HUD capsule (which sits 12 pt from the edge and is ~40 pt tall).
pub const BOTTOM_OFFSET: f32 = 64.0;
/// Inner horizontal padding of the card.
const CARD_PADDING: i8 = 8;
/// Horizontal margin from the window edge.
const EDGE_MARGIN: f32 = 12.0;
/// Maximum card width; narrower windows shrink it.
const MAX_WIDTH: f32 = 980.0;

/// Thumbnail state of one cell, returned by the caller's lookup closure.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThumbLookup {
    /// Thumbnail texture, if it has been produced and uploaded yet.
    pub texture: Option<TextureId>,
    /// Pixel size of the thumbnail texture (width, height).
    pub size: Option<(u32, u32)>,
    /// True when the thumbnail could not be produced (negative cache hit).
    pub failed: bool,
}

/// Result of drawing the filmstrip for one frame.
#[derive(Debug, Clone, Default)]
pub struct FilmstripOutput {
    /// Index of the cell clicked this frame, if any.
    pub clicked: Option<usize>,
    /// The pointer is over the filmstrip card.
    pub pointer_over: bool,
    /// Logical rectangle of the card; `None` when the strip is hidden or empty.
    pub rect: Option<Rect>,
    /// Item indices intersecting the scroll viewport this frame.
    pub visible_range: Option<Range<usize>>,
}

/// Visibility state and scroll memory of the filmstrip.
#[derive(Debug, Clone, Default)]
pub struct Filmstrip {
    visible: bool,
    /// Horizontal scroll offset in logical points (0 = first item at the left).
    offset: f32,
    /// Largest valid offset from the last drawn frame (used to clamp scrolling).
    max_offset: f32,
    /// Current index the strip last scrolled to; `None` when it was hidden or
    /// the item list was empty.
    last_current: Option<usize>,
    /// Item count when `last_current` was recorded (detects list changes).
    last_len: usize,
}

impl Filmstrip {
    /// Creates a hidden filmstrip.
    pub fn new() -> Self {
        Self::default()
    }

    /// Shows the strip if hidden, hides it if visible.
    pub fn toggle(&mut self) {
        self.visible = !self.visible;
        if !self.visible {
            self.last_current = None;
            self.last_len = 0;
        }
    }

    /// True while the strip is toggled on.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Current horizontal scroll offset in logical points.
    #[allow(dead_code)]
    pub fn offset(&self) -> f32 {
        self.offset
    }

    /// Scrolls the strip by `points` (positive scrolls towards later items).
    ///
    /// The offset is clamped against the content width measured on the last
    /// drawn frame; the next [`show`](Self::show) clamps it again.
    pub fn scroll_by(&mut self, points: f32) {
        if !points.is_finite() {
            return;
        }
        self.offset = (self.offset + points).clamp(0.0, self.max_offset);
    }

    /// Draws the strip when visible and non-empty.
    ///
    /// `paths` is the mounted directory listing (one cell per entry); `current`
    /// is the index of the image on the canvas (highlighted); `thumb` returns
    /// the uploaded thumbnail state for one index (called only for the cells
    /// that are actually drawn). `dark_mode` selects the palette. When the
    /// strip is hidden or `paths` is empty, no egui area is created and the
    /// default (empty) output is returned.
    pub fn show(
        &mut self,
        ctx: &Context,
        paths: &[PathBuf],
        current: usize,
        dark_mode: bool,
        thumb: &dyn Fn(usize) -> ThumbLookup,
    ) -> FilmstripOutput {
        let mut output = FilmstripOutput::default();
        if !self.visible || paths.is_empty() {
            self.last_current = None;
            self.last_len = 0;
            self.max_offset = 0.0;
            return output;
        }
        let count = paths.len();
        let current = current.min(count - 1);
        let palette = Palette::for_mode(dark_mode);
        let screen = ctx.content_rect();
        let width = (screen.width() - 2.0 * EDGE_MARGIN).clamp(0.0, MAX_WIDTH);
        let content_width = (width - 2.0 * f32::from(CARD_PADDING)).max(0.0);
        let step = ITEM_WIDTH + ITEM_GAP;
        let total_width = count as f32 * ITEM_WIDTH + (count - 1) as f32 * ITEM_GAP;
        let max_offset = (total_width - content_width).max(0.0);
        self.max_offset = max_offset;
        // Follow the current image whenever it changes or the list changes;
        // otherwise keep the user's manual scroll position.
        if self.last_len != count || self.last_current != Some(current) {
            let centered = current as f32 * step + ITEM_WIDTH * 0.5 - content_width * 0.5;
            self.offset = centered.clamp(0.0, max_offset);
        } else {
            self.offset = self.offset.clamp(0.0, max_offset);
        }
        let offset = self.offset;
        let mut clicked = None;
        let mut visible_range = None;

        let area = Area::new(Id::unique("winpic_filmstrip"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -BOTTOM_OFFSET))
            .constrain(true)
            .fade_in(false)
            .movable(false)
            .interactable(true)
            .sense(Sense::CLICK)
            .show(ctx, |ui| {
                ui.set_width(width);
                let frame = Frame::NONE
                    .fill(palette.bg)
                    .stroke(Stroke::new(1.0, palette.stroke))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(CARD_PADDING, CARD_PADDING_Y as i8))
                    .shadow(palette.shadow);
                frame.show(ui, |ui| {
                    ui.set_width(content_width);
                    // The strip manages its own offset and wheel input (the app
                    // forwards wheel events while the pointer is over the card).
                    let scroll = egui::ScrollArea::horizontal()
                        .id_salt("winpic_filmstrip_scroll")
                        .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
                        .scroll_source(ScrollSource {
                            scroll_bar: false,
                            drag: DragScroll::Never,
                            mouse_wheel: false,
                        })
                        .auto_shrink([false, false])
                        .max_height(ITEM_HEIGHT)
                        .horizontal_scroll_offset(offset);
                    scroll.show_viewport(ui, |ui, viewport| {
                        let origin = ui.max_rect().min;
                        ui.set_min_size(vec2(total_width, ITEM_HEIGHT));
                        let first = ((viewport.min.x / step).floor().max(0.0) as usize).min(count);
                        let last =
                            (((viewport.max.x / step).ceil().max(0.0) as usize) + 1).min(count);
                        if first < last {
                            visible_range = Some(first..last);
                        }
                        #[allow(clippy::needless_range_loop)]
                        for index in first..last {
                            let rect = Rect::from_min_size(
                                pos2(origin.x + index as f32 * step, origin.y),
                                vec2(ITEM_WIDTH, ITEM_HEIGHT),
                            );
                            let item = thumb(index);
                            let id = ui.scope_id().with(("filmstrip_item", index));
                            let response = ui.interact(rect, id, Sense::CLICK);
                            let is_current = index == current;
                            let hovered = response.hovered();
                            let fill = if is_current {
                                palette.item_current
                            } else if hovered {
                                palette.item_hover
                            } else {
                                palette.item
                            };
                            ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
                            if let (Some(texture), Some((tw, th))) = (item.texture, item.size)
                                && tw > 0
                                && th > 0
                            {
                                let inner = rect.shrink(2.0);
                                let scale = (inner.width() / tw as f32)
                                    .min(inner.height() / th as f32)
                                    .max(0.0);
                                let size = vec2(tw as f32 * scale, th as f32 * scale);
                                let image_rect = Rect::from_center_size(rect.center(), size);
                                ui.painter().image(
                                    texture,
                                    image_rect,
                                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            } else {
                                let glyph = if item.failed { "!" } else { "…" };
                                let color = if item.failed {
                                    palette.error
                                } else {
                                    palette.sub
                                };
                                ui.painter().text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    glyph,
                                    FontId::proportional(16.0),
                                    color,
                                );
                            }
                            if is_current {
                                ui.painter().rect_stroke(
                                    rect,
                                    CornerRadius::same(6),
                                    Stroke::new(2.0, palette.accent),
                                    StrokeKind::Inside,
                                );
                            }
                            if response.clicked() {
                                clicked = Some(index);
                            }
                            if response.hovered() {
                                let name = paths[index]
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                let _ = response.on_hover_text(name);
                            }
                        }
                    });
                });
            });
        output.clicked = clicked;
        output.pointer_over = area.response.container_contains_pointer();
        output.rect = Some(area.response.rect);
        output.visible_range = visible_range;
        self.last_current = Some(current);
        self.last_len = count;
        output
    }
}

struct Palette {
    bg: Color32,
    stroke: Color32,
    item: Color32,
    item_hover: Color32,
    item_current: Color32,
    accent: Color32,
    sub: Color32,
    error: Color32,
    shadow: egui::Shadow,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color32::from_rgba_unmultiplied(24, 24, 28, 232),
                stroke: Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                item: Color32::from_rgba_unmultiplied(255, 255, 255, 10),
                item_hover: Color32::from_rgba_unmultiplied(255, 255, 255, 40),
                item_current: Color32::from_rgba_unmultiplied(126, 184, 255, 36),
                accent: Color32::from_rgb(126, 184, 255),
                sub: Color32::from_rgb(176, 180, 190),
                error: Color32::from_rgb(248, 113, 113),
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
                item: Color32::from_rgba_unmultiplied(0, 0, 0, 8),
                item_hover: Color32::from_rgba_unmultiplied(0, 0, 0, 28),
                item_current: Color32::from_rgba_unmultiplied(22, 96, 200, 30),
                accent: Color32::from_rgb(22, 96, 200),
                sub: Color32::from_rgb(88, 92, 102),
                error: Color32::from_rgb(200, 40, 40),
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
    fn new_strip_is_hidden() {
        assert!(!Filmstrip::new().is_visible());
    }

    #[test]
    fn toggle_flips_visibility_and_resets_scroll_memory() {
        let mut strip = Filmstrip::new();
        strip.last_current = Some(3);
        strip.last_len = 10;
        strip.toggle();
        assert!(strip.is_visible());
        assert_eq!(strip.last_current, Some(3));
        strip.toggle();
        assert!(!strip.is_visible());
        assert_eq!(strip.last_current, None);
        assert_eq!(strip.last_len, 0);
    }

    #[test]
    fn scroll_by_clamps_to_the_measured_content_width() {
        let mut strip = Filmstrip::new();
        strip.toggle();
        strip.max_offset = 200.0;
        strip.scroll_by(120.0);
        assert_eq!(strip.offset(), 120.0);
        strip.scroll_by(500.0);
        assert_eq!(strip.offset(), 200.0);
        strip.scroll_by(-1000.0);
        assert_eq!(strip.offset(), 0.0);
        strip.scroll_by(f32::NAN);
        assert_eq!(strip.offset(), 0.0);
    }

    #[test]
    fn hidden_strip_does_not_touch_the_context() {
        let ctx = egui::Context::default();
        let mut strip = Filmstrip::new();
        let paths = [PathBuf::from("a.png")];
        let output = strip.show(&ctx, &paths, 0, true, &|_| ThumbLookup::default());
        assert_eq!(output.clicked, None);
        assert!(output.rect.is_none());
        assert!(!output.pointer_over);
        assert!(output.visible_range.is_none());
    }

    #[test]
    fn empty_strip_draws_nothing() {
        let ctx = egui::Context::default();
        let mut strip = Filmstrip::new();
        strip.toggle();
        let output = strip.show(&ctx, &[], 0, false, &|_| ThumbLookup::default());
        assert!(output.rect.is_none());
        assert_eq!(strip.last_len, 0);
    }
}
