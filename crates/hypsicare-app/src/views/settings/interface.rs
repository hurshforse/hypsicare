//! The Interface and Tests sections. Both change [`crate::state::Settings`] at once; the shell saves them.

use super::{SettingsView, card, note_line};
use crate::services::system_theme::DesktopTheme;
use crate::state::AppAction;
use crate::theme::{SCALE_STEPS, ThemePreference, Tokens, UiScale};
use crate::units::{UnitPrefs, format_bytes, format_value};
use crate::views::ViewCtx;
use crate::widgets::reading::describe_state;
use crate::widgets::{DataState, StateHints, WidthClass, caption, reading_label, section_heading, state_label};
use egui::{RichText, TextEdit, Ui};
use hypsicare_core::Unit;

/// Repaint caps offered (frames per second). The shell accepts 5 to 60.
pub(super) const REPAINT_PRESETS: [u32; 7] = [5, 10, 15, 20, 30, 45, 60];
/// Accepted range of the memory safety margin, percent (the same as [`crate::state::Settings::sanitized`]).
pub(super) const MARGIN_RANGE: std::ops::RangeInclusive<u8> = 5..=50;
/// Accepted range of the default worker count.
pub(super) const WORKERS_RANGE: std::ops::RangeInclusive<usize> = 1..=4096;

/// Validates the worker-count text.
pub(super) fn parse_workers(text: &str) -> Result<usize, String> {
    match text.trim().parse::<usize>() {
        Ok(v) if WORKERS_RANGE.contains(&v) => Ok(v),
        _ => Err(format!("Enter a whole number from {} to {}.", WORKERS_RANGE.start(), WORKERS_RANGE.end())),
    }
}

/// Validates the memory-margin text.
pub(super) fn parse_margin(text: &str) -> Result<u8, String> {
    match text.trim().parse::<u8>() {
        Ok(v) if MARGIN_RANGE.contains(&v) => Ok(v),
        _ => Err(format!("Enter a whole percent from {} to {}.", MARGIN_RANGE.start(), MARGIN_RANGE.end())),
    }
}

fn mark_dirty(ctx: &mut ViewCtx<'_>, key: &str) {
    ctx.state.settings.invalid_keys.remove(key);
    ctx.state.settings_dirty = true;
}

impl SettingsView {
    pub(super) fn interface_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        card(ui, t, |ui| {
            section_heading(ui, "Theme");
            let chosen = ctx.state.theme_preference();
            ui.horizontal_wrapped(|ui| {
                for p in ThemePreference::ALL {
                    let label = match p {
                        ThemePreference::System => "System \u{2014} follow the desktop",
                        ThemePreference::Light => "Light \u{2014} Eggshell",
                        ThemePreference::Dark => "Dark \u{2014} Night plumage",
                        ThemePreference::Black => "Black \u{2014} Deep night",
                    };
                    if crate::widgets::selectable_label(ui, chosen == p, label).clicked() {
                        ctx.request(AppAction::SetTheme(p));
                    }
                }
            });
            if chosen == ThemePreference::System {
                let said = ctx.state.desktop_theme.explanation();
                let line = ui.add(egui::Label::new(RichText::new(said).color(t.text)).wrap());
                if let DesktopTheme::Unreadable(why) = &ctx.state.desktop_theme {
                    line.on_hover_text(why.clone());
                }
            }
            caption(ui, "Light and dark are complete themes, not inversions of each other. Black is darker than dark.");
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Size");
            let asked = ctx.state.ui_scale();
            let percent = ctx.state.ui_percent;
            // above the choices: a window that limits the size is a small one, where the rest may need scrolling
            if let Some(from) = ctx.state.ui_limited_from {
                let text = crate::frame::limit_text(from, percent);
                ui.add(egui::Label::new(RichText::new(text).color(t.warn)).wrap());
            }
            ui.horizontal_wrapped(|ui| {
                if crate::widgets::selectable_label(ui, asked == UiScale::Auto, "Automatic").clicked() {
                    ctx.request(AppAction::SetUiScale(UiScale::Auto));
                }
                for s in SCALE_STEPS {
                    if crate::widgets::selectable_label(ui, asked == UiScale::Percent(s), format!("{s} %")).clicked() {
                        ctx.request(AppAction::SetUiScale(UiScale::Percent(s)));
                    }
                }
            });
            let now = if asked == UiScale::Auto { "Automatic" } else { "Fixed" };
            ui.label(format!("{now}: the interface is drawn at {percent} %."));
            caption(
                ui,
                "Automatic uses 100 %, 125 % for windows from 2200 x 1200 and 150 % from 3400 x 1900, never less than 100 %. A small window limits an enlargement so that at least 320 points stay. The - and + buttons in the status bar (in a small window: at the foot of the menu), Ctrl+ and Ctrl- change the size; Ctrl+0 returns to Automatic.",
            );
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Repaint cap");
            let cap = ctx.state.settings.repaint_cap_hz;
            ui.horizontal_wrapped(|ui| {
                for p in REPAINT_PRESETS {
                    if crate::widgets::selectable_label(ui, cap == p, format!("{p} fps")).clicked() && cap != p {
                        ctx.state.settings.repaint_cap_hz = p;
                        mark_dirty(ctx, "repaint_cap_hz");
                    }
                }
            });
            if !REPAINT_PRESETS.contains(&cap) {
                caption(ui, format!("The saved value is {cap} fps; pick a preset to change it."));
            }
            caption(
                ui,
                "The window repaints at most this often while you work with it. It drops to 10 fps when unfocused and to 4 fps during CPU and RAM tests unless you are interacting.",
            );
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Units");
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Temperature").color(t.text_dim));
                for (fahrenheit, label) in [(false, "\u{b0}C"), (true, "\u{b0}F")] {
                    if crate::widgets::selectable_label(ui, ctx.state.settings.fahrenheit == fahrenheit, label)
                        .clicked()
                        && ctx.state.settings.fahrenheit != fahrenheit
                    {
                        ctx.state.settings.fahrenheit = fahrenheit;
                        mark_dirty(ctx, "fahrenheit");
                    }
                }
                caption(
                    ui,
                    format!(
                        "Example: {}",
                        format_value(Unit::Celsius, 72.0, UnitPrefs { fahrenheit: ctx.state.settings.fahrenheit })
                    ),
                );
            });
            caption(ui, "Recorded data is always stored in \u{b0}C; this only changes how it is shown.");
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Keyboard shortcuts");
            // keys in one column and the text wrapping beside it; stacked when there is no room for both
            let stacked = WidthClass::of_ui(ui).is_compact();
            for (keys, what) in crate::wording::SHORTCUTS {
                let keys = RichText::new(keys).monospace();
                if stacked {
                    ui.label(keys);
                    ui.add(egui::Label::new(RichText::new(what).color(t.text_dim)).wrap());
                    ui.add_space(3.0);
                } else {
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui(egui::vec2(150.0, 0.0), |ui| {
                            ui.set_min_width(150.0);
                            ui.label(keys);
                        });
                        ui.add(egui::Label::new(what).wrap());
                    });
                }
            }
        });
    }

    pub(super) fn tests_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        let cpus = ctx.services.histories.ids_matching("cpu.core.", ".util").len();
        card(ui, t, |ui| {
            section_heading(ui, "Worker threads");
            ui.horizontal_wrapped(|ui| {
                if ui.radio(self.workers_auto, "Automatic").clicked() {
                    self.workers_auto = true;
                }
                if cpus > 0 {
                    caption(ui, format!("uses the {cpus} logical CPUs this machine reports"));
                } else {
                    state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::thing("the CPU count")));
                }
            });
            let mut err = None;
            ui.horizontal_wrapped(|ui| {
                let fixed = ui.radio(!self.workers_auto, "Fixed number");
                if fixed.clicked() {
                    self.workers_auto = false;
                }
                let r = ui
                    .add_enabled(
                        !self.workers_auto,
                        TextEdit::singleline(&mut self.workers_text).desired_width(70.0).id_salt("settings-workers"),
                    )
                    .labelled_by(fixed.id);
                if r.changed() {
                    self.workers_auto = false;
                }
                if !self.workers_auto {
                    err = parse_workers(&self.workers_text).err();
                }
                caption(ui, format!("1 to {}", WORKERS_RANGE.end()));
            });
            if let Some(e) = &err {
                note_line(ui, t, false, &format!("! {e}"));
            }
            let wanted = if self.workers_auto { Some(None) } else { parse_workers(&self.workers_text).ok().map(Some) };
            if let Some(w) = wanted
                && ctx.state.settings.test_default_workers != w
            {
                ctx.state.settings.test_default_workers = w;
                mark_dirty(ctx, "test_default_workers");
            }
            caption(ui, "A test never uses more threads than its own safety budget allows.");
        });
        ui.add_space(8.0);
        card(ui, t, |ui| {
            section_heading(ui, "Memory safety margin");
            let mut err = None;
            ui.horizontal_wrapped(|ui| {
                let l = ui.label(RichText::new("Keep free").color(t.text_dim));
                ui.add(TextEdit::singleline(&mut self.margin_text).desired_width(60.0).id_salt("settings-margin"))
                    .labelled_by(l.id);
                ui.label("% of RAM");
                caption(ui, format!("{} to {}", MARGIN_RANGE.start(), MARGIN_RANGE.end()));
            });
            match parse_margin(&self.margin_text) {
                Ok(m) => {
                    if ctx.state.settings.test_memory_margin_percent != m {
                        ctx.state.settings.test_memory_margin_percent = m;
                        mark_dirty(ctx, "test_memory_margin_percent");
                    }
                }
                Err(e) => err = Some(e),
            }
            if let Some(e) = &err {
                note_line(ui, t, false, &format!("! {e}"));
            }
            let total = ctx.services.histories.latest("mem.total");
            let pct = f64::from(ctx.state.settings.test_memory_margin_percent);
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("A RAM test leaves at least {pct:.0} % of memory free:"));
                reading_label(ui, &total, &StateHints::thing("installed memory"), |v| {
                    format!("about {} of {}", format_bytes(v * pct / 100.0), format_bytes(*v))
                });
            });
            caption(ui, "The test also never touches memory the system reports as in use by other programs.");
        });
    }
}
