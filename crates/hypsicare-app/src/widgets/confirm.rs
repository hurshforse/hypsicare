//! The confirmation dialog for every action that changes the system (UI_DESIGN principle 5).
//!
//! The dialog shows what will happen and the exact command, says when a password prompt will follow, and
//! needs an explicit click. `Esc` and a click outside cancel. A view asks with
//! [`crate::views::ViewCtx::confirm`] and reads the answer with [`crate::views::ViewCtx::confirmed`];
//! nothing runs unless the answer is `true`.

use super::layout::primary_button;
use crate::theme::{self, Tokens};
use egui::{Atom, Button, Context, CornerRadius, Frame, Id, Margin, Modal, Response, RichText, Stroke, Ui, vec2};
use std::collections::HashMap;

/// Whether (and how) a password prompt follows the confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordPrompt {
    /// No privileged step.
    None,
    /// systemd's own polkit prompt appears.
    Polkit,
    /// The helper is started through `pkexec`, which shows a password prompt.
    Pkexec,
}

impl PasswordPrompt {
    /// The sentence shown in the dialog, if any.
    #[must_use]
    pub fn notice(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Polkit => Some("A system password prompt (polkit) will follow. Hypsicare never sees the password."),
            Self::Pkexec => Some("A system password prompt (pkexec) will follow. Hypsicare never sees the password."),
        }
    }
}

/// A request to confirm one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// Identifies the request; the answer is read back with this id.
    pub id: String,
    /// Dialog title.
    pub title: String,
    /// What will happen, in words.
    pub summary: String,
    /// The exact command, if the action runs one.
    pub command: Option<String>,
    /// Password prompt that follows.
    pub password: PasswordPrompt,
    /// Label of the confirm button.
    pub confirm_label: String,
    /// Fill the confirm button in the `crit` colour.
    pub destructive: bool,
}

/// Pending request and collected answers.
#[derive(Debug, Default)]
pub struct ConfirmState {
    pending: Option<ConfirmRequest>,
    answers: HashMap<String, bool>,
    /// Counts the requests: a new one starts at the top of its explanation, whatever its id.
    serial: u64,
}

impl ConfirmState {
    /// Opens a dialog (replacing one that is open: the replaced request is answered `false`).
    pub fn request(&mut self, req: ConfirmRequest) {
        if let Some(old) = self.pending.take() {
            self.answers.insert(old.id, false);
        }
        self.answers.remove(&req.id);
        self.pending = Some(req);
        self.serial += 1;
    }

    /// `true` while a dialog is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.pending.is_some()
    }

    /// The open request.
    #[must_use]
    pub fn pending(&self) -> Option<&ConfirmRequest> {
        self.pending.as_ref()
    }

    /// Removes and returns the answer to request `id` (`Some(true)` = confirmed).
    pub fn take_answer(&mut self, id: &str) -> Option<bool> {
        self.answers.remove(id)
    }

    /// Closes the dialog without confirming (`Esc`).
    pub fn cancel(&mut self) {
        if let Some(p) = self.pending.take() {
            self.answers.insert(p.id, false);
        }
    }

    /// Confirms the open request.
    pub fn confirm(&mut self) {
        if let Some(p) = self.pending.take() {
            self.answers.insert(p.id, true);
        }
    }
}

/// The frame of every dialog: more room around the text than a card has.
pub fn dialog_frame(t: &Tokens) -> Frame {
    Frame::new()
        .fill(t.bg_panel)
        .stroke(Stroke::new(1.0, t.line_control))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(4 * theme::SPACE as i8))
}

/// The width of a dialog's content: about 75 characters, less in a narrow window.
#[must_use]
pub fn dialog_width(ctx: &Context) -> f32 {
    (ctx.content_rect().width() - 56.0).min(460.0)
}

/// The button that does it: filled, in `crit` when the action destroys something.
fn action_button(ui: &mut Ui, t: &Tokens, destructive: bool, label: &str) -> Response {
    if !destructive {
        return primary_button(ui, t, label);
    }
    let text = RichText::new(label).color(t.on_fill(t.crit));
    let r = ui.add(
        Button::new((Atom::grow(), text, Atom::grow()))
            .fill(t.crit)
            .stroke(Stroke::new(1.0, t.crit))
            .min_size(vec2(88.0, theme::BUTTON_HEIGHT)),
    );
    // the fill is the same in every state, so the outline says where the pointer and the keyboard are
    if r.hovered() || r.has_focus() {
        ui.painter().rect_stroke(
            r.rect.expand(2.0),
            CornerRadius::same(theme::CARD_RADIUS + 2),
            Stroke::new(1.5, t.crit),
            egui::StrokeKind::Inside,
        );
    }
    r
}

/// Shows the dialog if a request is open.
pub fn confirm_dialog(ctx: &Context, state: &mut ConfirmState) {
    let Some(req) = state.pending.clone() else { return };
    let t = theme::current(ctx).tokens;
    let serial = state.serial;
    let mut decision: Option<bool> = None;
    let modal = Modal::new(Id::unique("hypsicare-confirm")).frame(dialog_frame(&t)).show(ctx, |ui| {
        let screen = ui.ctx().content_rect().size();
        ui.set_width(dialog_width(ui.ctx()));
        ui.label(RichText::new(&req.title).text_style(theme::section_style()).strong());
        ui.add_space(theme::SPACE);
        // long explanations scroll, so the buttons stay on a short window: title, buttons and margins take 102
        egui::ScrollArea::vertical().id_salt(serial).max_height((screen.y - 136.0).max(80.0)).show(ui, |ui| {
            ui.label(&req.summary);
            if let Some(cmd) = &req.command {
                ui.add_space(theme::SPACE);
                ui.label(RichText::new("This will run:").color(t.text_dim));
                Frame::new().fill(t.bg_raised).inner_margin(Margin::same(8)).corner_radius(4).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(RichText::new(cmd).monospace()).wrap());
                });
            }
            if let Some(n) = req.password.notice() {
                ui.add_space(theme::SPACE);
                ui.label(RichText::new(n).color(t.warn));
            }
        });
        ui.add_space(2.0 * theme::SPACE);
        ui.horizontal(|ui| {
            if action_button(ui, &t, req.destructive, &req.confirm_label).clicked() {
                decision = Some(true);
            }
            if ui.button("Cancel").clicked() {
                decision = Some(false);
            }
        });
    });
    if decision.is_none() && modal.should_close() {
        decision = Some(false);
    }
    match decision {
        Some(true) => state.confirm(),
        Some(false) => state.cancel(),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;

    fn req(id: &str) -> ConfirmRequest {
        ConfirmRequest {
            id: id.into(),
            title: "Restart unit".into(),
            summary: "Restarts foo.service.".into(),
            command: Some("systemctl --user restart foo.service".into()),
            password: PasswordPrompt::Polkit,
            confirm_label: "Restart".into(),
            destructive: false,
        }
    }

    #[test]
    fn answers_are_delivered_once() {
        let mut s = ConfirmState::default();
        s.request(req("a"));
        assert!(s.is_open());
        assert_eq!(s.take_answer("a"), None);
        s.confirm();
        assert_eq!(s.take_answer("a"), Some(true));
        assert_eq!(s.take_answer("a"), None);
        s.request(req("b"));
        s.cancel();
        assert_eq!(s.take_answer("b"), Some(false));
    }

    #[test]
    fn a_second_request_cancels_the_first() {
        let mut s = ConfirmState::default();
        s.request(req("a"));
        s.request(req("b"));
        assert_eq!(s.take_answer("a"), Some(false));
        assert_eq!(s.pending().map(|p| p.id.as_str()), Some("b"));
    }

    #[test]
    fn a_new_request_starts_at_the_top_even_with_the_same_id() {
        let mut long = req("same");
        long.summary = format!("FIRST LINE\n{}", "more explanation\n".repeat(40));
        long.command = None;
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(320.0, 320.0)).build_ui_state(
            |ui, st: &mut ConfirmState| {
                crate::theme::Theme::dark().apply(ui.ctx());
                confirm_dialog(ui.ctx(), st);
            },
            ConfirmState::default(),
        );
        h.state_mut().request(long.clone());
        h.run_steps(4);
        let top = |h: &egui_kittest::Harness<'_, ConfirmState>| h.get_by_label_contains("FIRST LINE").rect().min.y;
        let first = top(&h);
        h.hover_at(egui::pos2(160.0, 150.0));
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -200.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(30);
        assert!(top(&h) < first - 50.0, "it scrolled: {first} then {}", top(&h));
        h.state_mut().cancel();
        h.run_steps(3);
        h.state_mut().request(long);
        h.run_steps(4);
        assert!((top(&h) - first).abs() < 1.0, "reopened at {} instead of {first}", top(&h));
    }

    #[test]
    fn the_dialog_shows_the_command_and_the_password_notice() {
        let mut st = ConfirmState::default();
        st.request(req("x"));
        let mut h = egui_kittest::Harness::builder().with_size(egui::vec2(800.0, 500.0)).build_ui(|ui| {
            crate::theme::Theme::dark().apply(ui.ctx());
            confirm_dialog(ui.ctx(), &mut st);
        });
        h.run_steps(3);
        h.get_by_label("systemctl --user restart foo.service");
        h.get_by_label_contains("polkit");
        h.get_by_label("Restart");
        h.get_by_label("Cancel").click();
        h.run_steps(2);
        drop(h);
        assert_eq!(st.take_answer("x"), Some(false));
    }
}
