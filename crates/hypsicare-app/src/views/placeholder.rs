//! The shared "not implemented yet" panel used by the views that are still stubs.

use super::ViewCtx;
use crate::nav::ViewId;
use crate::theme;
use crate::widgets::{caption, page_title, section_heading};
use egui::{CornerRadius, Frame, Margin, RichText, Stroke, Ui};

/// Draws the page title and a panel saying the view is not implemented yet, with what it will show.
pub fn not_implemented(ui: &mut Ui, ctx: &mut ViewCtx<'_>, id: ViewId) {
    let t = ctx.tokens();
    page_title(ui, id.title());
    ui.add_space(2.0 * theme::SPACE);
    Frame::new()
        .fill(t.bg_raised)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(theme::CARD_PADDING as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "Not implemented yet");
            ui.add_space(theme::SPACE);
            ui.label(RichText::new(id.summary()).color(t.text_dim));
            ui.add_space(theme::SPACE);
            caption(ui, format!("This screen is a stub registered in the navigation (src/views/{}.rs).", id.slug()));
        });
}
