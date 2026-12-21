//! The Paths and storage section: where files live, and how much disk the retained recordings use.

use super::{SettingsView, card};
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
            egui::Grid::new("settings-paths").num_columns(3).spacing([16.0, 5.0]).show(ui, |ui| {
                for (label, path, folder) in &rows {
                    ui.label(RichText::new(*label).color(t.text_dim));
                    ui.add(egui::Label::new(RichText::new(path.display().to_string()).monospace()).selectable(true));
                    if *folder {
                        let b = ui.add_enabled(can_open, Button::new("Open folder"));
                        let b = if can_open {
                            b.on_hover_text(format!("Opens {} in your file manager (xdg-open).", path.display()))
                        } else {
                            b.on_disabled_hover_text("Opening folders is disabled in demo mode.")
                        };
                        if b.clicked() {
                            self.open_folder(ctx, path);
                        }
                    } else {
                        ui.label("");
                    }
                    ui.end_row();
                }
            });
            if let Some(n) = &self.open_note {
                ui.label(RichText::new(n).color(t.crit));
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
            ui.horizontal(|ui| {
                section_heading(ui, "Disk used by retained recordings");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add_enabled(!self.disk.is_loading(), Button::new("Refresh")).clicked() {
                        refresh = true;
                    }
                });
            });
            match (self.disk.value(), self.disk.error()) {
                (Some(d), _) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(format_bytes(d.sessions_bytes as f64)).monospace().size(18.0));
                        ui.label(format!("in {} recording(s)", d.sessions.len()));
                        if d.truncated {
                            caption(ui, "(counting stopped early: at least this much)");
                        }
                    });
                    if let Some(cap) = cap {
                        let f = (d.sessions_bytes as f64 / cap as f64).clamp(0.0, 1.0) as f32;
                        ui.add(ProgressBar::new(f).desired_width(360.0).desired_height(8.0));
                        caption(
                            ui,
                            format!(
                                "{} of the {} limit for all recordings",
                                format_bytes(d.sessions_bytes as f64),
                                format_bytes(cap as f64)
                            ),
                        );
                    }
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Snapshots").color(t.text_dim));
                        ui.label(RichText::new(format_bytes(d.snapshots_bytes as f64)).monospace());
                        ui.label(RichText::new("Test results").color(t.text_dim));
                        ui.label(RichText::new(format_bytes(d.results_bytes as f64)).monospace());
                        ui.label(RichText::new("Free on this disk").color(t.text_dim));
                        reading_label(
                            ui,
                            &d.free,
                            &StateHints { thing: Some("free disk space"), tool: Some("df"), ..StateHints::default() },
                            |b| format_bytes(*b as f64),
                        );
                    });
                    ui.add_space(4.0);
                    if d.sessions.is_empty() {
                        caption(ui, "No recordings are retained yet. Start recording to create one.");
                    } else {
                        egui::Grid::new("settings-sessions").num_columns(3).spacing([24.0, 3.0]).striped(true).show(
                            ui,
                            |ui| {
                                for h in ["Recording", "Last written (UTC)", "Size"] {
                                    ui.label(RichText::new(h).color(t.text_faint).size(crate::theme::SIZE_CAPTION));
                                }
                                ui.end_row();
                                for s in d.sessions.iter().take(SESSION_ROWS) {
                                    ui.label(RichText::new(crate::widgets::sanitize_inline(&s.name, 48)).monospace());
                                    match s.modified_ms {
                                        Some(ms) => ui.label(RichText::new(format_utc_datetime(ms)).monospace()),
                                        None => ui.label("unknown"),
                                    };
                                    ui.label(RichText::new(format_bytes(s.bytes as f64)).monospace());
                                    ui.end_row();
                                }
                            },
                        );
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
