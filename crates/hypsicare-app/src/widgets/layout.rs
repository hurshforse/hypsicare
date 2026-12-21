//! Layout helpers the views share: the raised card, the dim caption line and the right-hand side panel that
//! works inside any `Ui`.

use crate::theme::{self, Tokens};
use egui::{CornerRadius, Frame, Margin, RichText, Stroke, Ui, UiBuilder, pos2, vec2};

/// A raised card with the standard padding, radius and border, as wide as the space left. Returns what `add`
/// returns.
pub fn card<R>(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(t.bg_raised)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(theme::CARD_PADDING as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A caption-sized line in the dim text colour.
pub fn dim(ui: &mut Ui, t: &Tokens, text: impl Into<String>) {
    ui.label(RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_dim));
}

/// Splits the remaining space into a main area on the left and a framed side panel of `panel_w` on the
/// right. The panels of `egui::Panel` only work at the root of a layout; this works inside any `Ui`.
pub fn split_right(ui: &mut Ui, t: &Tokens, panel_w: f32, main: impl FnOnce(&mut Ui), side: impl FnOnce(&mut Ui)) {
    let avail = ui.available_rect_before_wrap();
    let w = panel_w.min(avail.width() * 0.45).max(120.0);
    let gap = 8.0;
    let left = egui::Rect::from_min_max(avail.min, pos2((avail.max.x - w - gap).max(avail.min.x), avail.max.y));
    let right = egui::Rect::from_min_max(pos2(avail.max.x - w, avail.min.y), avail.max);
    ui.scope_builder(UiBuilder::new().max_rect(left), |ui| {
        ui.shrink_clip_rect(left);
        main(ui);
    });
    ui.scope_builder(UiBuilder::new().max_rect(right), |ui| {
        ui.shrink_clip_rect(right);
        let margin = 10.0;
        Frame::new()
            .fill(t.bg_panel)
            .stroke(Stroke::new(1.0, t.line))
            .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(Margin::same(margin as i8))
            .show(ui, |ui| {
                ui.set_min_size(vec2(
                    right.width() - 2.0 * margin - 2.0,
                    (right.height() - 2.0 * margin - 2.0).max(0.0),
                ));
                ui.set_max_size(ui.min_size());
                side(ui);
            });
    });
}
