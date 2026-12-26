//! The notification area: short messages that expire or are dismissed with a click.

use super::glyph::{Glyph, paint_glyph};
use crate::theme::{self, Theme, composite};
use egui::{
    Align2, Area, Color32, Context, CornerRadius, Frame, Id, Margin, Order, RichText, Sense, Shape, Stroke, StrokeKind,
    Ui, Vec2, vec2,
};
use std::collections::VecDeque;

/// Severity of a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    /// Neutral information.
    Info,
    /// Something finished without errors detected.
    Ok,
    /// Needs attention.
    Warn,
    /// Something failed.
    Error,
}

impl ToastLevel {
    fn color(self, t: &Theme) -> Color32 {
        match self {
            Self::Info => t.tokens.info,
            Self::Ok => t.tokens.ok,
            Self::Warn => t.tokens.warn,
            Self::Error => t.tokens.crit,
        }
    }

    /// Draws the sign before the text, so that the level is not told by colour alone: `i`, a check mark, a
    /// warning triangle or `!`.
    fn sign(self, ui: &mut Ui, color: Color32) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(SIGN), Sense::hover());
        let (p, c) = (ui.painter(), rect.center());
        let stroke = Stroke::new(1.8, color);
        match self {
            Self::Info => {
                p.circle_filled(c - vec2(0.0, 4.2), 1.2, color);
                p.line_segment([c - vec2(0.0, 1.6), c + vec2(0.0, 5.0)], stroke);
            }
            Self::Ok => {
                let points = vec![c + vec2(-4.5, 0.2), c + vec2(-1.4, 3.4), c + vec2(4.6, -3.6)];
                p.add(Shape::line(points, stroke));
            }
            Self::Warn => paint_glyph(p, rect, Glyph::Warning, color),
            Self::Error => paint_glyph(p, rect, Glyph::Bang, color),
        }
    }

    fn ttl_secs(self) -> f64 {
        match self {
            Self::Error => 12.0,
            Self::Warn => 8.0,
            Self::Info | Self::Ok => 5.0,
        }
    }
}

/// One notification.
#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    /// Unique id.
    pub id: u64,
    /// Level.
    pub level: ToastLevel,
    /// Text (already sanitised).
    pub text: String,
    /// Egui time when first shown.
    shown_at: Option<f64>,
}

/// The queue of notifications.
#[derive(Debug, Default)]
pub struct Toasts {
    queue: VecDeque<Toast>,
    next_id: u64,
}

/// Side of the sign's square, points.
const SIGN: f32 = 14.0;
/// Alpha (of 255) of the level's colour over the panel ground, at rest and under the pointer.
const TINT: [u8; 2] = [24, 48];
const MAX_QUEUED: usize = 50;
const MAX_VISIBLE: usize = 5;

fn clear_id() -> Id {
    Id::unique("hypsicare-toasts-keep-clear")
}

fn clear_below_id() -> Id {
    Id::unique("hypsicare-toasts-keep-clear-below")
}

/// Asks the messages of this frame to stay above a strip `height` high at the window's bottom edge, for a view
/// that fills the window and has its controls down there. Called every frame, like [`keep_right_clear`].
pub fn keep_bottom_clear(ctx: &Context, height: f32) {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(clear_below_id(), (pass, height)));
}

/// Asks the messages of this frame to stay left of a strip `width` wide at the window's right edge: a view
/// whose controls are down there calls this every frame it draws them.
pub fn keep_right_clear(ctx: &Context, width: f32) {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(clear_id(), (pass, width)));
}

impl Toasts {
    /// Adds a toast. Control characters are removed and the text is limited to 300 characters.
    pub fn push(&mut self, level: ToastLevel, text: impl AsRef<str>) {
        let text = super::chips::sanitize_inline(text.as_ref(), 300);
        if self.queue.back().is_some_and(|t| t.text == text && t.level == level) {
            return;
        }
        self.next_id += 1;
        self.queue.push_back(Toast { id: self.next_id, level, text, shown_at: None });
        while self.queue.len() > MAX_QUEUED {
            self.queue.pop_front();
        }
    }

    /// Information toast.
    pub fn info(&mut self, text: impl AsRef<str>) {
        self.push(ToastLevel::Info, text);
    }

    /// Success toast.
    pub fn ok(&mut self, text: impl AsRef<str>) {
        self.push(ToastLevel::Ok, text);
    }

    /// Warning toast.
    pub fn warn(&mut self, text: impl AsRef<str>) {
        self.push(ToastLevel::Warn, text);
    }

    /// Error toast.
    pub fn error(&mut self, text: impl AsRef<str>) {
        self.push(ToastLevel::Error, text);
    }

    /// Number of queued toasts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// `true` when nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// The queued toasts, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &Toast> {
        self.queue.iter()
    }

    /// Removes expired toasts (`now` is egui time in seconds) and starts the clock of newly shown ones.
    /// Returns the seconds until the next expiry, to schedule a repaint.
    pub fn tick(&mut self, now: f64) -> Option<f64> {
        let mut next: Option<f64> = None;
        for t in self.queue.iter_mut().take(MAX_VISIBLE) {
            let start = *t.shown_at.get_or_insert(now);
            let left = start + t.level.ttl_secs() - now;
            next = Some(next.map_or(left, |n| n.min(left)));
        }
        self.queue.retain(|t| t.shown_at.is_none_or(|s| s + t.level.ttl_secs() > now));
        next.map(|n| n.max(0.05))
    }

    /// Dismisses one toast.
    pub fn dismiss(&mut self, id: u64) {
        self.queue.retain(|t| t.id != id);
    }

    /// Draws the visible toasts at the bottom right of the screen, above `bottom_margin` points (or above what
    /// [`keep_bottom_clear`] asked for).
    pub fn show(&mut self, ctx: &Context, bottom_margin: f32) {
        let now = ctx.input(|i| i.time);
        if let Some(next) = self.tick(now) {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(next));
        }
        if self.queue.is_empty() {
            return;
        }
        let th = theme::current(ctx);
        let kept = |id| {
            let asked: Option<(u64, f32)> = ctx.data(|d| d.get_temp(id));
            asked.filter(|(pass, _)| *pass == ctx.cumulative_pass_nr()).map(|(_, points)| points)
        };
        let right = kept(clear_id()).unwrap_or(0.0);
        let bottom_margin = kept(clear_below_id()).unwrap_or(bottom_margin);
        let mut dismissed = None;
        Area::new(Id::unique("hypsicare-toasts"))
            .order(Order::Tooltip)
            .anchor(Align2::RIGHT_BOTTOM, vec2(-12.0 - right, -(bottom_margin + 12.0)))
            .show(ctx, |ui| {
                ui.set_max_width((ui.ctx().content_rect().width() - right - 40.0).min(380.0));
                for t in self.queue.iter().take(MAX_VISIBLE) {
                    let c = t.level.color(&th);
                    let ground = ui.painter().add(Shape::Noop);
                    let r = Frame::new()
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.horizontal_top(|ui| {
                                t.level.sign(ui, c);
                                let text = RichText::new(&t.text).color(th.tokens.text);
                                ui.add(egui::Label::new(text).selectable(false).wrap());
                            });
                        })
                        .response;
                    let r = ui
                        .interact(r.rect, Id::unique(("toast", t.id)), Sense::click())
                        .on_hover_text("Click to dismiss")
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    // opaque: it lies over the page
                    let fill = composite(c, TINT[usize::from(r.hovered())], th.tokens.bg_panel);
                    let radius = CornerRadius::same(theme::CARD_RADIUS);
                    ui.painter().set(
                        ground,
                        Shape::Rect(egui::epaint::RectShape::new(
                            r.rect,
                            radius,
                            fill,
                            Stroke::new(1.0, c),
                            StrokeKind::Inside,
                        )),
                    );
                    if r.clicked() {
                        dismissed = Some(t.id);
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(id) = dismissed {
            self.dismiss(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toasts_expire_after_their_ttl_and_error_lives_longer() {
        let mut t = Toasts::default();
        t.info("hello");
        t.error("boom");
        assert!(t.tick(100.0).is_some());
        t.tick(106.0);
        assert_eq!(t.len(), 1);
        t.tick(113.0);
        assert!(t.is_empty());
    }

    #[test]
    fn text_is_sanitised_and_duplicates_collapse() {
        let mut t = Toasts::default();
        t.warn("a\u{1b}[0m\nb");
        t.warn("a\u{1b}[0m\nb");
        assert_eq!(t.len(), 1);
        assert!(!t.iter().next().expect("one").text.chars().any(char::is_control));
        for i in 0..100 {
            t.info(format!("m{i}"));
        }
        assert!(t.len() <= 50);
    }
}
