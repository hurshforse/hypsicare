//! Small drawing helpers shared by the four System views (Devices, Services, Events, OS stability).
//!
//! They only compose the shared widgets: cards, toggle chips, a copyable command block and a key/value
//! line. Colours always come from the theme tokens.

use crate::theme::{self, Theme, Tokens};
use crate::widgets::{chip, sanitize_inline};
use egui::{Color32, CornerRadius, Frame, Margin, Response, RichText, Stroke, Ui};
use hypsicare_core::Severity;

pub(in crate::views) use crate::widgets::{card, split_right};

/// A card with an outline colour and a faint tint of it (notices and warnings).
pub(in crate::views) fn notice<R>(ui: &mut Ui, color: Color32, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new()
        .fill(Theme::alpha(color, 18))
        .stroke(Stroke::new(1.0, Theme::alpha(color, 110)))
        .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
        .inner_margin(Margin::same(theme::CARD_PADDING as i8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// A filter chip that toggles. `count` is shown in brackets when present. Check `clicked()` on the result.
pub(in crate::views) fn toggle_chip(ui: &mut Ui, t: &Tokens, label: &str, on: bool, count: Option<usize>) -> Response {
    let text = match count {
        Some(n) => format!("{label} ({n})"),
        None => label.to_string(),
    };
    let color = if on { t.accent } else { t.text_dim };
    let fill = if on { Theme::alpha(t.accent, 36) } else { Color32::TRANSPARENT };
    let stroke = Stroke::new(1.0, if on { t.accent } else { t.line });
    ui.add(
        egui::Button::new(RichText::new(text).color(color).size(theme::SIZE_CAPTION + 0.5))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(10))
            .min_size(egui::vec2(0.0, 22.0)),
    )
}

/// The exact command in a monospace block with a Copy button. Nothing here runs anything.
pub(in crate::views) fn command_block(ui: &mut Ui, t: &Tokens, command: &str) {
    Frame::new()
        .fill(t.bg_window)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(4)
        .inner_margin(Margin::same(6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(command).monospace().color(t.text)).wrap().selectable(true));
            if ui.small_button("Copy").on_hover_text("Copies the command; nothing is run").clicked() {
                ui.ctx().copy_text(command.to_string());
            }
        });
}

/// One `key  value` line; `value` draws the right-hand side.
pub(in crate::views) fn kv(ui: &mut Ui, t: &Tokens, key: &str, value: impl FnOnce(&mut Ui)) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(key).color(t.text_faint).size(theme::SIZE_CAPTION));
        value(ui);
    });
}

/// `key  text` with a plain text value (sanitised, bounded).
pub(in crate::views) fn kv_text(ui: &mut Ui, t: &Tokens, key: &str, text: &str, max: usize) {
    kv(ui, t, key, |ui| {
        ui.add(egui::Label::new(RichText::new(sanitize_inline(text, max)).color(t.text)).wrap());
    });
}

/// A small coloured chip with a tooltip.
pub(in crate::views) fn tag(ui: &mut Ui, text: &str, color: Color32, tip: &str) {
    chip(ui, text, color, false).on_hover_text(tip);
}

/// The colour a severity uses.
pub(in crate::views) fn severity_color(s: Severity, t: &Tokens) -> Color32 {
    match s {
        Severity::Emergency | Severity::Alert | Severity::Critical | Severity::Error => t.crit,
        Severity::Warning => t.warn,
        Severity::Notice => t.info,
        Severity::Info => t.text_dim,
        Severity::Debug => t.text_faint,
    }
}

/// Plural helper: `1 unit`, `3 units`.
pub(in crate::views) fn count_word(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A single-view harness for the unit tests of the System views: demo services, a temporary home, the
/// confirmation dialog and the job pump, without the shell.
#[cfg(test)]
pub(in crate::views) mod testkit {
    use crate::services::demo::ManualClock;
    use crate::services::{ServiceParts, Services};
    use crate::state::{AppState, LoadedSettings, Settings};
    use crate::theme::Theme;
    use crate::views::{View, ViewCtx};
    use crate::widgets::confirm_dialog;
    use egui_kittest::Harness;
    use hypsicare_core::Paths;
    use std::time::{Duration, Instant};

    /// 2026-12-20 03:00:00 UTC, the demo clock of every test.
    pub(crate) const NOW_MS: i64 = 1_797_735_600_000;

    /// What a view is lent in the tests.
    pub(crate) struct Env {
        pub(crate) state: AppState,
        pub(crate) services: Services,
        shown: bool,
        _dir: tempfile::TempDir,
    }

    impl Env {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let paths = Paths::under(dir.path());
            let loaded = LoadedSettings { settings: Settings::default(), first_run: false, warning: None };
            let mut state = AppState::new(paths, loaded);
            state.synthetic = true;
            let clock = ManualClock::new(NOW_MS);
            let services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
            Self { state, services, shown: false, _dir: dir }
        }
    }

    pub(crate) type H<V> = Harness<'static, (V, Env)>;

    /// A harness around `view` at `size`.
    pub(crate) fn harness<V: View + 'static>(view: V, size: (f32, f32)) -> H<V> {
        Harness::builder().with_size(egui::vec2(size.0, size.1)).build_ui_state(
            |ui, st: &mut (V, Env)| {
                let (view, env) = st;
                Theme::dark().apply(ui.ctx());
                // the style of this frame's root Ui was taken before the theme was installed
                ui.set_style(ui.ctx().global_style());
                env.services.pump();
                if !env.shown {
                    env.shown = true;
                    let mut c = ViewCtx::new(&mut env.state, &mut env.services);
                    view.on_show(&mut c);
                }
                let mut c = ViewCtx::new(&mut env.state, &mut env.services);
                view.ui(ui, &mut c);
                confirm_dialog(ui.ctx(), &mut env.state.confirm);
            },
            (view, Env::new()),
        )
    }

    /// Steps until `done` holds (at most five seconds); panics with `what` otherwise.
    pub(crate) fn wait<V: View + 'static>(h: &mut H<V>, what: &str, done: impl Fn(&V, &Env) -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            h.step();
            let (v, e) = h.state();
            if done(v, e) {
                break;
            }
            assert!(Instant::now() < end, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
        for _ in 0..3 {
            h.step();
        }
    }

    /// Every accessible label and value in the tree.
    pub(crate) fn texts<V: View + 'static>(h: &H<V>) -> Vec<String> {
        use egui_kittest::kittest::{By, NodeT, Queryable};
        let mut out = Vec::new();
        for n in h.query_all(By::new()) {
            let a = n.accesskit_node();
            if let Some(l) = a.label() {
                out.push(l.to_string());
            }
            if let Some(v) = a.value() {
                out.push(v.to_string());
            }
        }
        out
    }
}
