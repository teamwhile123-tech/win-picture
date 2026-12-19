//! Lightweight, auto-dismissing operation feedback ("toast") overlay.
//!
//! Toasts report the outcome of M4 actions (image copied, file moved to the
//! Recycle Bin, wallpaper set, sharing violations, ...). They are queued in a
//! small ring (newest last, at most [`MAX_TOASTS`] visible at once), shown as a
//! self-drawn card above the bottom HUD capsule, and disappear after
//! [`TOAST_DURATION`] with a short fade-out.
//!
//! The card is an `interactable(false)` egui `Area`: it never takes keyboard
//! focus and never intercepts clicks or wheel input meant for the canvas.
//! Localized text is supplied by the caller (see `Strings`).

use std::time::{Duration, Instant};

use egui::{
    Align2, Area, Color32, Context, CornerRadius, Frame, Id, Margin, Order, RichText, Stroke, vec2,
};

/// How long a toast stays fully visible before it starts fading out.
pub const TOAST_DURATION: Duration = Duration::from_millis(2400);
/// Duration of the fade-out at the end of a toast's life.
pub const FADE_DURATION: Duration = Duration::from_millis(220);
/// Repaint interval while a fade is running.
const FADE_FRAME: Duration = Duration::from_millis(16);
/// Maximum number of toasts kept at once (oldest is dropped first).
pub const MAX_TOASTS: usize = 3;
/// Default vertical offset above the bottom edge; keeps toasts clear of the HUD
/// bar when no filmstrip is shown.
pub const BOTTOM_OFFSET: f32 = 64.0;

/// Semantic tone of a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone)]
struct ToastEntry {
    kind: ToastKind,
    text: String,
    created: Instant,
}

/// Queue and fade state for the toast overlay.
#[derive(Debug, Default)]
pub struct ToastQueue {
    entries: Vec<ToastEntry>,
}

impl ToastQueue {
    /// Creates an empty queue.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Shows `text` with the given tone; the oldest toast is dropped when the
    /// queue is full.
    pub fn push(&mut self, kind: ToastKind, text: impl Into<String>, now: Instant) {
        if self.entries.len() >= MAX_TOASTS {
            let excess = self.entries.len() + 1 - MAX_TOASTS;
            self.entries.drain(..excess);
        }
        self.entries.push(ToastEntry {
            kind,
            text: text.into(),
            created: now,
        });
    }

    /// Drops entries whose fade-out has finished.
    pub fn tick(&mut self, now: Instant) {
        let total = TOAST_DURATION + FADE_DURATION;
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.created) < total);
    }

    /// True while at least one toast is still on screen.
    pub fn is_visible(&self) -> bool {
        !self.entries.is_empty()
    }

    /// Earliest instant at which the queue needs another frame, or `None` when
    /// it is empty and the event loop can park in a pure `Wait`.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let oldest = self.entries.first()?;
        let fade_start = oldest.created + TOAST_DURATION;
        let gone = fade_start + FADE_DURATION;
        if now < fade_start {
            // Wait for the fade to begin (or for the next fade frame if a
            // previous entry is already fading).
            let fading = self.entries.iter().any(|entry| {
                let start = entry.created + TOAST_DURATION;
                now >= start && now < start + FADE_DURATION
            });
            if fading {
                Some(now + FADE_FRAME)
            } else {
                Some(fade_start)
            }
        } else if now < gone {
            Some((now + FADE_FRAME).min(gone))
        } else {
            // tick() has not run yet; ask for a frame to remove the entry.
            Some(now)
        }
    }

    /// Draws every live toast stacked above the bottom edge at `bottom_offset`
    /// logical points (the app raises it above the filmstrip when that is
    /// visible). Does nothing when the queue is empty (no egui area is created,
    /// so input is never blocked).
    pub fn show(&mut self, ctx: &Context, dark_mode: bool, now: Instant, bottom_offset: f32) {
        if self.entries.is_empty() {
            return;
        }
        let palette = Palette::for_mode(dark_mode);
        Area::new(Id::unique("winpic_toasts"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -bottom_offset))
            .constrain(true)
            .fade_in(false)
            .movable(false)
            .interactable(false)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                for entry in &self.entries {
                    let age = now.saturating_duration_since(entry.created);
                    let fade_start = TOAST_DURATION;
                    let alpha = if age <= fade_start {
                        1.0
                    } else {
                        let t = age.saturating_sub(fade_start).as_secs_f32()
                            / FADE_DURATION.as_secs_f32();
                        (1.0 - t).clamp(0.0, 1.0)
                    };
                    if alpha <= 0.0 {
                        continue;
                    }
                    let (accent, icon) = match entry.kind {
                        ToastKind::Info => (palette.info, "i"),
                        ToastKind::Success => (palette.success, "OK"),
                        ToastKind::Error => (palette.error, "!"),
                    };
                    let frame = Frame::NONE
                        .fill(palette.bg.gamma_multiply(alpha))
                        .stroke(Stroke::new(1.0, accent.gamma_multiply(alpha)))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 8))
                        .shadow(palette.shadow);
                    frame.show(ui, |ui| {
                        ui.multiply_opacity(alpha);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(RichText::new(icon).size(13.0).strong().color(accent));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.text).size(13.0).color(palette.text),
                                )
                                .wrap(),
                            );
                        });
                    });
                }
            });
    }
}

struct Palette {
    bg: Color32,
    text: Color32,
    info: Color32,
    success: Color32,
    error: Color32,
    shadow: egui::Shadow,
}

impl Palette {
    fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                bg: Color32::from_rgba_unmultiplied(28, 28, 32, 240),
                text: Color32::from_rgb(240, 240, 244),
                info: Color32::from_rgb(126, 184, 255),
                success: Color32::from_rgb(110, 220, 160),
                error: Color32::from_rgb(255, 130, 130),
                shadow: egui::Shadow {
                    offset: [0, 2],
                    blur: 10,
                    spread: 0,
                    color: Color32::from_black_alpha(70),
                },
            }
        } else {
            Self {
                bg: Color32::from_rgba_unmultiplied(252, 252, 254, 244),
                text: Color32::from_rgb(24, 24, 28),
                info: Color32::from_rgb(22, 96, 200),
                success: Color32::from_rgb(14, 128, 78),
                error: Color32::from_rgb(190, 40, 40),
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
    fn new_queue_is_empty_and_parked() {
        let queue = ToastQueue::new();
        assert!(!queue.is_visible());
        assert_eq!(queue.next_deadline(Instant::now()), None);
    }

    #[test]
    fn push_shows_a_toast_until_the_fade_finishes() {
        let mut queue = ToastQueue::new();
        let start = t0();
        queue.push(ToastKind::Success, "copied", start);
        assert!(queue.is_visible());
        assert_eq!(queue.next_deadline(start), Some(start + TOAST_DURATION));
        // Fade start: the queue must keep repainting at the fade cadence.
        let fade_start = start + TOAST_DURATION;
        assert_eq!(
            queue.next_deadline(fade_start),
            Some(fade_start + FADE_FRAME)
        );
        // Still alive just before the fade ends.
        let almost = fade_start + FADE_DURATION - Duration::from_millis(1);
        queue.tick(almost);
        assert!(queue.is_visible());
        // After the full fade the next tick removes it.
        let gone = fade_start + FADE_DURATION;
        queue.tick(gone);
        assert!(!queue.is_visible());
        assert_eq!(queue.next_deadline(gone), None);
    }

    #[test]
    fn next_deadline_requests_a_frame_when_expired_but_not_ticked() {
        let mut queue = ToastQueue::new();
        let start = t0();
        queue.push(ToastKind::Info, "x", start);
        let later = start + TOAST_DURATION + FADE_DURATION + Duration::from_millis(5);
        // Not ticked yet: the queue must ask for a redraw to drop the entry.
        assert_eq!(queue.next_deadline(later), Some(later));
        queue.tick(later);
        assert_eq!(queue.next_deadline(later), None);
    }

    #[test]
    fn at_most_max_toasts_are_kept_and_the_oldest_is_dropped() {
        let mut queue = ToastQueue::new();
        let start = t0();
        for index in 0..(MAX_TOASTS + 2) {
            queue.push(ToastKind::Info, format!("toast {index}"), start);
        }
        assert_eq!(queue.entries.len(), MAX_TOASTS);
        assert_eq!(queue.entries[0].text, format!("toast {}", 2));
        assert_eq!(
            queue.entries[MAX_TOASTS - 1].text,
            format!("toast {}", MAX_TOASTS + 1)
        );
    }

    #[test]
    fn tick_keeps_unexpired_entries_and_drops_only_old_ones() {
        let mut queue = ToastQueue::new();
        let start = t0();
        queue.push(ToastKind::Error, "old", start);
        queue.push(ToastKind::Info, "new", start + Duration::from_millis(2000));
        queue.tick(start + TOAST_DURATION + FADE_DURATION + Duration::from_millis(1));
        assert_eq!(queue.entries.len(), 1);
        assert_eq!(queue.entries[0].text, "new");
    }

    #[test]
    fn next_deadline_keeps_animating_while_any_entry_is_fading() {
        let mut queue = ToastQueue::new();
        let start = t0();
        queue.push(ToastKind::Info, "first", start);
        queue.push(
            ToastKind::Info,
            "second",
            start + Duration::from_millis(500),
        );
        // At the first entry's fade start the second is still fully visible;
        // the queue keeps the 16 ms cadence for the fading entry.
        let fade_start = start + TOAST_DURATION;
        let deadline = queue.next_deadline(fade_start);
        assert_eq!(deadline, Some(fade_start + FADE_FRAME));
    }
}
