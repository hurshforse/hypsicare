//! The Paths and storage section: where files live, and how much disk the retained recordings use.

use super::provider::SessionDisk;
use super::{SettingsView, card, form_row};
use crate::theme::Tokens;
use crate::units::{format_bytes, format_utc_datetime};
use crate::views::ViewCtx;
use crate::widgets::reading::describe_state;
use crate::widgets::{DataState, StateHints, caption, describe_missing, reading_label, section_heading, state_label};
use egui::{Button, ProgressBar, RichText, Ui};
use std::path::{Path, PathBuf};

/// How many sessions the list shows before it says "and N more".
const SESSION_ROWS: usize = 12;

impl SettingsView {
    pub(super) fn paths_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        if self.open_job.poll()
            && let Some(e) = self.open_job.error()
        {
            self.open_note = Some(e.to_string());
            ctx.toast_error(format!("Could not open the folder: {e}"));
        }
        let p = ctx.state.paths.clone();
        let can_open = self.provider.as_ref().is_some_and(|pr| pr.can_open_folders());
        let rows: [(&str, PathBuf, bool); 9] = [
            ("Data", p.data_dir().to_path_buf(), true),
            ("Recordings (sessions)", p.sessions_dir(), true),
            ("Hardware snapshots", p.snapshots_dir(), true),
            ("Saved test results", p.results_dir(), true),
            ("Configuration", p.config_dir().to_path_buf(), true),
            ("Settings file", p.config_file(), false),
            ("State and logs", p.state_dir().to_path_buf(), true),
            ("Runtime", p.runtime_dir().to_path_buf(), true),
            ("Recorder socket", p.recorder_socket(), false),
        ];
        card(ui, t, |ui| {
            section_heading(ui, "Where things are");
            for (label, path, folder) in &rows {
                form_row(ui, t, label, |ui, _| {
                    let shown = path.display().to_string();
                    // the buttons stand beside the path where both fit on one line
                    let buttons = if *folder { 190.0 } else { 90.0 };
                    let beside = crate::widgets::text_width(ui, &shown, &egui::TextStyle::Monospace) + buttons
                        <= ui.available_width();
                    let mut actions = |ui: &mut Ui| {
                        let copy = ui.button("Copy path");
                        copy.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Copy path: {label}"))
                        });
                        if copy.clicked() {
                            ui.ctx().copy_text(shown.clone());
                            ctx.toast_ok("Path copied");
                        }
                        if *folder {
                            let b = ui.add_enabled(can_open, Button::new("Open folder"));
                            let b = if can_open {
                                b.on_hover_text(format!("Opens {shown} in your file manager (xdg-open)."))
                            } else {
                                b.on_disabled_hover_text("Opening folders is disabled in demo mode.")
                            };
                            if b.clicked() {
                                self.open_folder(ctx, path);
                            }
                        }
                    };
                    let text = egui::Label::new(RichText::new(&shown).monospace()).selectable(true);
                    if beside {
                        ui.horizontal(|ui| {
                            ui.add(text.extend());
                            actions(ui);
                        });
                    } else {
                        ui.add(text.wrap());
                        ui.horizontal_wrapped(actions);
                    }
                });
                ui.add_space(crate::theme::SPACE);
            }
            if let Some(n) = &self.open_note {
                ui.add(egui::Label::new(RichText::new(n).color(t.crit)).wrap());
            }
            caption(ui, "Set HYPSICARE_HOME (or start with --home) to keep everything under one folder.");
        });
        ui.add_space(8.0);
        self.disk_card(ui, ctx, t);
    }

    fn open_folder(&mut self, ctx: &mut ViewCtx<'_>, path: &Path) {
        let provider = self.provider(ctx);
        let path = path.to_path_buf();
        self.open_note = None;
        self.open_job.start(&ctx.services.jobs, "settings-open-folder", move |_| provider.open_folder(&path));
    }

    fn disk_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        let cap = self.saved.recorder.max_total_bytes;
        let mut refresh = false;
        card(ui, t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Disk used by retained recordings");
                ui.add_space(crate::theme::SPACE);
                if ui.add_enabled(!self.disk.is_loading(), Button::new("Refresh")).clicked() {
                    refresh = true;
                }
            });
            match (self.disk.value(), self.disk.error()) {
                (Some(d), _) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format_bytes(d.sessions_bytes as f64)).monospace().size(18.0));
                        let n = crate::widgets::count(d.sessions.len(), "recording", "recordings");
                        ui.label(format!("in {n}"));
                        if d.truncated {
                            caption(ui, "(counting stopped early: at least this much)");
                        }
                    });
                    if let Some(cap) = cap {
                        let f = (d.sessions_bytes as f64 / cap as f64).clamp(0.0, 1.0) as f32;
                        ui.add(
                            ProgressBar::new(f)
                                .fill(t.progress_fill(t.accent))
                                .desired_width(ui.available_width().min(360.0))
                                .desired_height(8.0),
                        );
                        caption(
                            ui,
                            format!(
                                "{} of the {} limit for all recordings",
                                format_bytes(d.sessions_bytes as f64),
                                format_bytes(cap as f64)
                            ),
                        );
                    }
                    // a grid, so that a number never leaves its label or its unit
                    egui::Grid::new("settings-disk-totals").num_columns(2).spacing([16.0, 3.0]).show(ui, |ui| {
                        ui.label(RichText::new("Snapshots").color(t.text_dim));
                        ui.label(RichText::new(format_bytes(d.snapshots_bytes as f64)).monospace());
                        ui.end_row();
                        ui.label(RichText::new("Test results").color(t.text_dim));
                        ui.label(RichText::new(format_bytes(d.results_bytes as f64)).monospace());
                        ui.end_row();
                        ui.label(RichText::new("Free on this disk").color(t.text_dim));
                        reading_label(
                            ui,
                            &d.free,
                            &StateHints { thing: Some("free disk space"), tool: Some("df"), ..StateHints::default() },
                            |b| format_bytes(*b as f64),
                        );
                        ui.end_row();
                    });
                    ui.add_space(4.0);
                    if d.sessions.is_empty() {
                        caption(ui, "No recordings are retained yet. Start recording to create one.");
                    } else {
                        let name = |s: &SessionDisk| crate::widgets::sanitize_inline(&s.name, 48);
                        let written =
                            |s: &SessionDisk| s.modified_ms.map_or_else(|| "unknown".to_string(), format_utc_datetime);
                        let head =
                            |text: &str| RichText::new(text).color(t.text_faint).size(crate::theme::SIZE_CAPTION);
                        if ui.available_width() < 680.0 {
                            ui.label(head("Recording, last written (UTC), size"));
                            for s in d.sessions.iter().take(SESSION_ROWS) {
                                ui.add(egui::Label::new(RichText::new(name(s)).monospace()).wrap());
                                caption(ui, format!("{} \u{b7} {}", written(s), format_bytes(s.bytes as f64)));
                                ui.add_space(2.0);
                            }
                        } else {
                            egui::Grid::new("settings-sessions")
                                .num_columns(3)
                                .spacing([16.0, 3.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    for h in ["Recording", "Last written (UTC)", "Size"] {
                                        ui.label(head(h));
                                    }
                                    ui.end_row();
                                    for s in d.sessions.iter().take(SESSION_ROWS) {
                                        ui.label(RichText::new(name(s)).monospace());
                                        ui.label(RichText::new(written(s)).monospace());
                                        ui.label(RichText::new(format_bytes(s.bytes as f64)).monospace());
                                        ui.end_row();
                                    }
                                });
                        }
                        if d.sessions.len() > SESSION_ROWS {
                            caption(ui, format!("and {} more", d.sessions.len() - SESSION_ROWS));
                        }
                    }
                }
                (None, Some(e)) => {
                    state_label(ui, &describe_missing(e, &StateHints::thing("the recordings folder")));
                }
                (None, None) => {
                    state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::thing("disk usage")));
                }
            }
            caption(
                ui,
                "Recordings older than the retention period, or beyond the size limit, are removed by the recorder (oldest first).",
            );
        });
        if refresh {
            self.reload_disk(ctx);
        }
    }
}
