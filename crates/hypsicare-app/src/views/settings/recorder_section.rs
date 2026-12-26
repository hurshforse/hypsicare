//! The Recorder section: what the recorder reports, the options form, and start on login.

use super::form::{EVENT_SEVERITIES, Field, RecorderForm, live_patch};
use super::provider::UNIT_NAME;
use super::{SaveOutcome, SettingsView, card, form_row, note_line};
use crate::services::recorder::{CollectorKind, DaemonSettings, DaemonState, DaemonStatus, RecorderStatus};
use crate::state::AppAction;
use crate::theme::{self, Tokens};
use crate::units::{format_bytes, format_utc_datetime};
use crate::views::ViewCtx;
use crate::widgets::reading::describe_state;
use crate::widgets::{
    ConfirmRequest, DataState, Glyph, PasswordPrompt, StateHints, caption, chip, count, describe_missing, glyph,
    primary_button_enabled, reading_label, reading_value, sanitize_inline, section_heading, state_label,
};
use egui::{Button, RichText, TextEdit, Ui};
use hypsicare_core::{Reading, Severity, Unit};

/// Id of the confirmation that enables start on login.
pub(super) const CONFIRM_ENABLE: &str = "settings-login-enable";
/// Id of the confirmation that disables start on login.
pub(super) const CONFIRM_DISABLE: &str = "settings-login-disable";

/// A collector in the words of the other screens. The configuration key is [`CollectorKind::name`].
fn collector_label(k: CollectorKind) -> &'static str {
    match k {
        CollectorKind::Cpu => "CPU",
        CollectorKind::Memory => "Memory",
        CollectorKind::Hwmon => "Sensors",
        CollectorKind::Disk => "Disk",
        CollectorKind::Net => "Network",
        CollectorKind::Gpu => "GPU",
        CollectorKind::Process => "Processes (costly)",
    }
}

/// An event source of the recorder in plain words; one that is not known keeps its own name.
fn source_label(name: &str) -> String {
    match name {
        "journal" => "System journal".to_string(),
        "kmsg" => "Kernel log".to_string(),
        "audit" => "Audit log".to_string(),
        "coredump" => "Crash dumps".to_string(),
        other => format!("{} events", sanitize_inline(other, 40)),
    }
}

/// A severity threshold as the choice it makes.
fn severity_label(s: Severity) -> &'static str {
    match s {
        Severity::Critical => "Critical only",
        Severity::Error => "Errors and worse",
        Severity::Warning => "Warnings and worse",
        Severity::Notice => "Notices and worse",
        Severity::Info => "Information and worse",
        _ => s.name(),
    }
}

/// Which display state a free-text reason from the recorder belongs to. The recorder reports why a
/// collector or event source is not running as text; the wording of the data states stays the shared one.
pub(super) fn classify_reason(reason: &str) -> DataState {
    let r = reason.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| r.contains(w));
    if has(&["permission", "denied", "not permitted", "forbidden"]) {
        DataState::PermissionDenied
    } else if has(&["not found", "not installed", "no such file", "command not found", "missing tool"]) {
        DataState::ServiceAbsent
    } else if has(&["no gpu", "not present", "no such device", "no device", "no sensors"]) {
        DataState::NotPresent
    } else if has(&["unsupported", "not supported"]) {
        DataState::Unsupported
    } else {
        DataState::ReadFailed
    }
}

/// The sentence shown after a save, built from what the recorder answered.
pub(super) fn describe_outcome(out: &SaveOutcome) -> String {
    let mut s = String::from("Saved in config.toml.");
    if out.not_running {
        s.push_str(" The recorder is not running, so nothing was applied live; it uses these values when it starts.");
    } else if let Some(e) = &out.apply_error {
        s.push_str(&format!(" Applying to the running recorder failed: {e}"));
    } else if let Some(r) = &out.report {
        if r.applied.is_empty() {
            s.push_str(" Nothing changed in the running recorder.");
        } else {
            s.push_str(&format!(" Applied now: {}.", r.applied.join(", ")));
        }
        if !r.deferred.is_empty() {
            s.push_str(&format!(" Applies from the next recording: {}.", r.deferred.join("; ")));
        }
    } else if out.nothing_to_apply {
        if out.restart.is_empty() {
            s.push_str(" The running recorder already uses these values.");
        } else {
            s.push_str(" Nothing could be changed in the running recorder live.");
        }
    } else if out.restart.is_empty() {
        s.push_str(" They take effect the next time recording starts.");
    }
    if !out.restart.is_empty() {
        s.push_str(&format!(
            " Read only when the recorder process starts: {}. Stop the recorder (hypsicared stop) to use them.",
            out.restart.join(", ")
        ));
        // a plain save with both kinds of change: say what becomes of the others
        if out.live_changes && out.report.is_none() && out.apply_error.is_none() && !out.not_running {
            s.push_str(" The other changes take effect the next time recording starts.");
        }
    }
    s
}

/// Label and value as two grid cells (the caller ends the row).
fn readings_row(ui: &mut Ui, t: &Tokens, label: &str, r: &Reading<f64>, unit: Unit, prefs: crate::units::UnitPrefs) {
    ui.label(RichText::new(label).color(t.text_dim));
    reading_value(ui, r, unit, prefs, &StateHints::thing(&label.to_lowercase()));
}

/// A rounded status chip with a painted glyph (the bundled fonts have no dots).
fn status_chip(ui: &mut Ui, g: Glyph, text: &str, color: egui::Color32, outline: bool) {
    let fill = if outline { egui::Color32::TRANSPARENT } else { theme::Theme::alpha(color, 36) };
    let stroke = egui::Stroke::new(1.0, theme::Theme::alpha(color, if outline { 150 } else { 110 }));
    egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                glyph(ui, g, color, 10.0);
                ui.label(RichText::new(text).color(color));
            });
        });
}

impl SettingsView {
    pub(super) fn recorder_ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        self.status_card(ui, ctx, t);
        ui.add_space(2.0 * theme::SPACE);
        self.options_card(ui, ctx, t);
        ui.add_space(2.0 * theme::SPACE);
        self.login_card(ui, ctx, t);
    }

    fn status_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        let status = ctx.services.recorder.status();
        let detail = ctx.services.recorder.detail();
        let prefs = ctx.prefs();
        card(ui, t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Recorder status");
                ui.add_space(theme::SPACE);
                match &status {
                    RecorderStatus::Recording { .. } => {
                        if ui.button("Stop recording").clicked() {
                            ctx.request(AppAction::StopRecording);
                        }
                    }
                    RecorderStatus::NotRecording => {
                        if ui.button("Start recording").clicked() {
                            ctx.request(AppAction::StartRecording);
                        }
                    }
                    RecorderStatus::Unreachable { .. } => {}
                }
            });
            match &status {
                RecorderStatus::Recording { started_ms, bytes, last_saved_ms, .. } => {
                    ui.horizontal_wrapped(|ui| {
                        status_chip(ui, Glyph::Dot, "Recording", t.ok, false);
                        let size = match bytes {
                            Reading::Value(b) => format_bytes(*b as f64),
                            Reading::Unavailable(why) => {
                                format!("size unknown ({})", sanitize_inline(&why.to_string(), 80))
                            }
                        };
                        ui.label(format!("since {} UTC \u{b7} {size}", format_utc_datetime(*started_ms)));
                        match last_saved_ms {
                            // one piece: it moves to the next row whole
                            Some(ms) => ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!("last saved {} UTC", format_utc_datetime(*ms)))
                                        .size(crate::theme::SIZE_CAPTION)
                                        .color(t.text_faint),
                                )
                                .extend(),
                            ),
                            None => caption(ui, "not saved yet"),
                        };
                    });
                    caption(ui, crate::wording::RECORDING_CONTINUITY);
                }
                RecorderStatus::NotRecording => {
                    ui.horizontal_wrapped(|ui| {
                        status_chip(ui, Glyph::Ring, "Not recording", t.text_dim, false);
                        if detail.is_none() {
                            caption(ui, "The recorder process is not running; it starts when you start recording.");
                        }
                    });
                }
                RecorderStatus::Unreachable { reason } => {
                    ui.horizontal(|ui| {
                        status_chip(ui, Glyph::HalfDot, "Recorder unreachable", t.warn, true);
                    });
                    ui.add(egui::Label::new(RichText::new(sanitize_inline(reason, 300)).color(t.warn)).wrap());
                    caption(ui, "Nothing is being saved. Starting a recording tries again.");
                }
            }
            if let Some(d) = &detail {
                ui.add_space(theme::SPACE);
                Self::detail_grid(ui, t, d, prefs);
            }
        });
    }

    fn detail_grid(ui: &mut Ui, t: &Tokens, d: &DaemonStatus, prefs: crate::units::UnitPrefs) {
        let pairs = if ui.available_width() < 540.0 { 1 } else { 2 };
        egui::Grid::new(("recorder-detail", pairs)).num_columns(2 * pairs).spacing([16.0, 3.0]).show(ui, |ui| {
            let end_pair = |ui: &mut Ui, done: &mut usize| {
                *done += 1;
                if done.is_multiple_of(pairs) {
                    ui.end_row();
                }
            };
            let mut done = 0;
            ui.label(RichText::new("Version").color(t.text_dim));
            ui.label(RichText::new(&d.version).monospace());
            end_pair(ui, &mut done);
            ui.label(RichText::new("Process").color(t.text_dim));
            ui.label(RichText::new(format!("pid {}", d.pid)).monospace());
            end_pair(ui, &mut done);
            ui.label(RichText::new("State").color(t.text_dim));
            ui.label(match d.state {
                DaemonState::Idle => "running, not recording",
                DaemonState::Recording => "recording",
                DaemonState::ShuttingDown => "shutting down",
            });
            end_pair(ui, &mut done);
            ui.label(RichText::new("Sampling").color(t.text_dim));
            ui.label(RichText::new(format!("every {} ms", d.settings.recorder.metrics_interval_ms)).monospace());
            end_pair(ui, &mut done);
            let o = &d.overhead;
            let rss = o.rss_bytes.clone().map(|v| v as f64);
            let rows: [(&str, &Reading<f64>, Unit); 7] = [
                ("CPU use", &o.cpu_percent, Unit::Percent),
                ("Memory", &rss, Unit::Bytes),
                ("Write rate", &o.bytes_per_sec, Unit::BytesPerSec),
                ("Records per second", &o.records_per_sec, Unit::CountPerSec),
                ("CPU time total", &o.cpu_seconds_total, Unit::Seconds),
                ("Last disk sync", &o.last_fsync_ms, Unit::Millis),
                ("Write latency (p99)", &o.write_latency_p99_ms, Unit::Millis),
            ];
            for (label, r, unit) in rows {
                readings_row(ui, t, label, r, unit, prefs);
                end_pair(ui, &mut done);
            }
        });
        if let Some(s) = &d.session {
            ui.add_space(theme::SPACE);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Session").color(t.text_dim));
                ui.label(RichText::new(s.id.as_str()).monospace());
                reading_label(ui, &s.session_bytes, &StateHints::thing("session size"), |b| format_bytes(*b as f64));
                for deg in &s.degradations {
                    chip(ui, &sanitize_inline(deg, 80), t.warn, true);
                }
            });
        }
        if !d.collectors_unavailable.is_empty() || !d.event_sources.is_empty() {
            ui.add_space(theme::SPACE);
            let why = |ui: &mut Ui, reason: &str| {
                ui.add(
                    egui::Label::new(
                        RichText::new(sanitize_inline(reason, 90)).size(theme::SIZE_CAPTION).color(t.text_faint),
                    )
                    .wrap(),
                );
            };
            // measured here: inside `form_row` the label column is already taken off
            let one_line = ui.available_width() >= super::STACK_BELOW;
            // a label and its state on one line: stacked, what explains it stands close below
            let row = move |ui: &mut Ui, label: &str, key: &str, state: &dyn Fn(&mut Ui), more: &dyn Fn(&mut Ui)| {
                if one_line {
                    form_row(ui, t, label, |ui, id| {
                        ui.horizontal_wrapped(|ui| {
                            state(ui);
                            more(ui);
                        })
                        .response
                        .labelled_by(id)
                        .on_hover_text(key);
                    });
                } else {
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.spacing_mut().interact_size.y = 0.0;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(label).color(t.text_dim)).on_hover_text(key);
                            state(ui);
                        });
                        more(ui);
                    });
                    ui.add_space(10.0 - ui.spacing().item_spacing.y);
                }
            };
            ui.scope(|ui| {
                // one-line rows stand as close as the grid above, so the options stay on the first screen
                if one_line {
                    ui.spacing_mut().interact_size.y = 18.0;
                }
                for (kind, reason) in &d.collectors_unavailable {
                    let name = collector_label(*kind);
                    let st = describe_state(
                        classify_reason(reason),
                        Some(reason),
                        &StateHints { thing: Some(name), tool: Some(name), ..StateHints::default() },
                    );
                    // "(costly)" is for the check box that switches it on, not for its status
                    let label = format!("{} collector", name.trim_end_matches(" (costly)"));
                    let state = |ui: &mut Ui| {
                        state_label(ui, &st);
                    };
                    row(ui, &label, kind.name(), &state, &|ui| why(ui, reason));
                }
                for s in &d.event_sources {
                    let label = source_label(&s.name);
                    let hints = StateHints { thing: Some(&s.name), tool: Some(&s.name), ..StateHints::default() };
                    match &s.unavailable {
                        None if s.following => {
                            let state = |ui: &mut Ui| {
                                ui.label(RichText::new("following").color(t.ok));
                            };
                            row(ui, &label, &s.name, &state, &|ui| {
                                caption(ui, format!("{} recorded", s.recorded));
                            });
                        }
                        None => {
                            let state = |ui: &mut Ui| {
                                ui.label("not following");
                            };
                            row(ui, &label, &s.name, &state, &|_| {});
                        }
                        Some(reason) => {
                            let st = describe_state(classify_reason(reason), Some(reason), &hints);
                            let state = |ui: &mut Ui| {
                                state_label(ui, &st);
                            };
                            row(ui, &label, &s.name, &state, &|ui| why(ui, reason));
                        }
                    }
                }
            });
        }
        for n in &d.notes {
            caption(ui, format!("Note: {}", sanitize_inline(n, 200)));
        }
        if let Some(p) = &d.previous_session {
            ui.add_space(theme::SPACE);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Previous recording").color(t.warn));
                ui.label(sanitize_inline(&p.note, 240));
                match &p.last_sample_ms {
                    Reading::Value(ms) => caption(ui, format!("last sample {} UTC", format_utc_datetime(*ms))),
                    Reading::Unavailable(m) => {
                        state_label(ui, &describe_missing(m, &StateHints::thing("last sample time")))
                            .on_hover_text("The recorder could not read the time of the last sample.");
                        ui.label("")
                    }
                };
            });
        }
    }

    fn can_write(ctx: &ViewCtx<'_>) -> bool {
        ctx.state.synthetic || (ctx.state.persist_settings && !ctx.state.settings.file_protected)
    }

    fn options_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        let Some(mut form) = self.form.take() else {
            card(ui, t, |ui| {
                section_heading(ui, "Recording options");
                state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::default()));
            });
            return;
        };
        let parsed = form.parse(&self.saved);
        let errors = parsed.as_ref().err().cloned().unwrap_or_default();
        let dirty = form.is_edited(&self.saved);
        // what is shown is not what the file holds, also when the user has edited nothing
        let unsaved = dirty || self.recorder_problem.is_some();
        let running = ctx.services.recorder.detail().map(|d| d.settings);
        let writable = Self::can_write(ctx);
        let mut action: Option<(DaemonSettings, bool)> = None;
        card(ui, t, |ui| {
            section_heading(ui, "Recording options");
            caption(ui, "Saved in config.toml, section [recorder]. Start recording uses these values.");
            for n in [&self.recorder_problem, &self.privacy_problem].into_iter().flatten().chain(&self.config_notes) {
                note_line(ui, t, false, n);
            }
            ui.add_space(theme::SPACE);
            text_row(
                ui,
                t,
                "Sampling interval",
                &mut form.interval,
                "ms (250 to 10000; 500ms and 2s also work)",
                errors.of(Field::Interval),
            );
            text_row(
                ui,
                t,
                "Checkpoint period",
                &mut form.checkpoint_secs,
                "seconds (1 to 3600): how often data is forced to disk",
                errors.of(Field::Checkpoint),
            );
            text_row(
                ui,
                t,
                "Size limit of one recording",
                &mut form.session_cap_mib,
                "MiB",
                errors.of(Field::SessionCap),
            );
            text_row(
                ui,
                t,
                "Size limit of all recordings",
                &mut form.total_cap_mib,
                "MiB; the oldest finished recordings go first",
                errors.of(Field::TotalCap),
            );
            text_row(ui, t, "Keep recordings for", &mut form.retention_days, "days", errors.of(Field::Retention));
            text_row(
                ui,
                t,
                "Keep this much disk free",
                &mut form.min_free_mib,
                "MiB; below it only events are recorded",
                errors.of(Field::MinFree),
            );
            ui.add_space(theme::SPACE);
            form_row(ui, t, "Record", |ui, _| {
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut form.record_events, "Events (journal and kernel log)");
                    ui.checkbox(&mut form.record_metrics, "Metrics");
                });
            });
            form_row(ui, t, "Event severity", |ui, label| {
                egui::ComboBox::from_id_salt("settings-event-severity")
                    .selected_text(severity_label(form.event_min_severity))
                    .show_ui(ui, |ui| {
                        for s in EVENT_SEVERITIES {
                            crate::widgets::selectable_value(ui, &mut form.event_min_severity, s, severity_label(s))
                                .on_hover_text(format!("event_min_severity = \"{}\"", s.name()));
                        }
                    })
                    .response
                    .labelled_by(label);
                caption(ui, "Less severe events are kept only when they carry a diagnostic tag.");
            });
            form_row(ui, t, "Collectors", |ui, _| {
                ui.horizontal_wrapped(|ui| {
                    for k in CollectorKind::ALL {
                        let mut on = form.collectors.contains(&k);
                        let key = format!("collectors: \"{}\"", k.name());
                        if ui.checkbox(&mut on, collector_label(k)).on_hover_text(key).changed() {
                            if on {
                                form.collectors.insert(k);
                            } else {
                                form.collectors.remove(&k);
                            }
                        }
                    }
                });
                error_line(ui, t, errors.of(Field::Collectors));
            });
            form_row(ui, t, "Network monitor", |ui, _| {
                ui.checkbox(&mut form.net_monitor, "Run the network monitor (opt-in)");
                ui.add_enabled(
                    form.net_monitor,
                    egui::Checkbox::new(&mut form.net_probes, "Probe the gateway and DNS resolver"),
                )
                .on_hover_text(
                    "Sends one small probe per sample to your gateway and your first resolver. Off by default.",
                );
            });
            if let Some(g) = &errors.general {
                note_line(ui, t, false, g);
            }
            ui.add_space(theme::SPACE);
            let can_save = parsed.is_ok() && writable && !self.save.is_loading();
            let why_not = if !writable {
                "Settings are not saved in this mode."
            } else if parsed.is_err() {
                "Fix the highlighted values first."
            } else {
                "Saving is already running."
            };
            ui.horizontal_wrapped(|ui| {
                // the main action is the one that does the most: with a recorder running, save and apply
                // saved values that the running recorder does not have yet can still be applied
                let behind = running.as_ref().is_some_and(|r| !live_patch(r, &self.saved).0.is_empty());
                let can_apply = can_save && running.is_some() && (unsaved || behind);
                let main_live = unsaved && can_apply;
                let save = |ui: &mut Ui, enabled: bool| {
                    if unsaved && running.is_none() && can_save {
                        primary_button_enabled(ui, t, enabled, "Save")
                    } else {
                        ui.add_enabled(enabled, Button::new("Save"))
                    }
                };
                let apply = |ui: &mut Ui, enabled: bool| {
                    if main_live {
                        primary_button_enabled(ui, t, enabled, "Save and apply now")
                    } else {
                        ui.add_enabled(enabled, Button::new("Save and apply now"))
                    }
                };
                let unchanged = "Nothing has changed.";
                if let Ok(parsed) = &parsed {
                    // an untouched form is what is saved, also where its fields cannot say it exactly
                    let s = if dirty { parsed } else { &self.saved };
                    let off = if can_save { unchanged } else { why_not };
                    if save(ui, can_save && unsaved).on_disabled_hover_text(off).clicked() {
                        action = Some((s.clone(), false));
                    }
                    let live = apply(ui, can_apply);
                    let live = if running.is_some() {
                        live.on_hover_text("Also changes the running recorder, without restarting the recording.")
                            .on_disabled_hover_text(off)
                    } else {
                        live.on_disabled_hover_text(
                            "The recorder process is not running; there is nothing to apply to.",
                        )
                    };
                    if live.clicked() {
                        action = Some((s.clone(), true));
                    }
                } else {
                    save(ui, false).on_disabled_hover_text(why_not);
                    apply(ui, false).on_disabled_hover_text(why_not);
                }
                if ui.add_enabled(dirty, Button::new("Revert")).clicked() {
                    form = RecorderForm::from_settings(&self.saved);
                }
                if ui
                    .button("Defaults")
                    .on_hover_text("Fill in the recorder's default values (not saved until you save).")
                    .clicked()
                {
                    form = RecorderForm::from_settings(&DaemonSettings::default());
                }
            });
            if dirty {
                ui.add(
                    egui::Label::new(
                        RichText::new("You have unsaved changes; nothing is in effect yet.").color(t.warn),
                    )
                    .wrap(),
                );
                if let (Ok(s), Some(running)) = (&parsed, &running) {
                    let (_, restart) = live_patch(running, s);
                    if !restart.is_empty() {
                        caption(
                            ui,
                            format!(
                                "Read only when the recorder process starts, so a restart is needed: {}.",
                                restart.join(", ")
                            ),
                        );
                    }
                }
            }
            if errors.count() > 0 {
                let text = count(errors.count(), "value needs attention", "values need attention");
                ui.label(RichText::new(text).color(t.crit));
            }
            if self.save.is_loading() {
                caption(ui, "Saving\u{2026}");
            } else if !can_save {
                caption(ui, format!("Saving is off: {why_not}"));
            } else if running.is_none() {
                caption(ui, "Save and apply now needs a running recorder; it is not running.");
            }
            if let Some((ok, text)) = &self.save_note {
                note_line(ui, t, *ok, text);
            }
        });
        self.form = Some(form);
        if let Some((settings, apply)) = action {
            self.start_save(ctx, settings, apply, running);
        }
    }

    fn start_save(
        &mut self,
        ctx: &mut ViewCtx<'_>,
        settings: DaemonSettings,
        apply: bool,
        running: Option<DaemonSettings>,
    ) {
        let provider = self.provider(ctx);
        let paths = ctx.state.paths.clone();
        let link = ctx.services.recorder.link();
        self.pending_save = Some(settings.clone());
        self.save_note = None;
        self.save.start(&ctx.services.jobs, "settings-save-recorder", move |_| {
            provider.save_recorder(&paths, &settings)?;
            let mut out = SaveOutcome::default();
            // named after a plain save too: these do not reach a recorder process that is already running
            let live = running.as_ref().map(|r| live_patch(r, &settings));
            if let Some((patch, restart)) = &live {
                out.restart.clone_from(restart);
                out.live_changes = !patch.is_empty();
            }
            if !apply {
                return Ok(out);
            }
            let Some((patch, _)) = live else {
                out.not_running = true;
                return Ok(out);
            };
            if patch.is_empty() {
                out.nothing_to_apply = true;
            } else {
                match link.set_config(patch) {
                    Ok(r) => out.report = Some(r),
                    Err(e) => out.apply_error = Some(e.to_string()),
                }
            }
            Ok(out)
        });
    }

    fn login_card(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &Tokens) {
        // answers of the confirmation dialog
        let exe = self.daemon_exe.value().cloned().flatten();
        for (id, enable) in [(CONFIRM_ENABLE, true), (CONFIRM_DISABLE, false)] {
            if ctx.confirmed(id) == Some(true) {
                let exe = exe.clone().unwrap_or_default();
                if enable && exe.as_os_str().is_empty() {
                    ctx.toast_error("The recorder binary was not found, so the unit cannot be written.");
                    continue;
                }
                let p = self.provider(ctx);
                self.login_note = None;
                self.login_change
                    .start(&ctx.services.slow_jobs, "settings-login-change", move |_| p.set_login(enable, &exe));
            }
        }
        let state = self.login.value().cloned();
        let unit_path = self.unit_path.clone();
        card(ui, t, |ui| {
            section_heading(ui, "Start on login");
            ui.label("Starts the recorder with your user session, through a systemd user unit. It never runs as root.");
            ui.add_space(theme::SPACE);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Status").color(t.text_dim));
                match &state {
                    Some(Reading::Value(true)) => {
                        ui.label(RichText::new("enabled").color(t.ok));
                    }
                    Some(Reading::Value(false)) => {
                        ui.label(RichText::new("not enabled").color(t.text_dim));
                    }
                    Some(Reading::Unavailable(m)) => {
                        state_label(
                            ui,
                            &describe_missing(
                                m,
                                &StateHints {
                                    thing: Some("start on login"),
                                    tool: Some("systemctl"),
                                    ..StateHints::default()
                                },
                            ),
                        );
                    }
                    None => {
                        state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::default()));
                    }
                }
            });
            let unit_shown = unit_path
                .as_ref()
                .map_or_else(|| format!("~/.config/systemd/user/{UNIT_NAME}"), |p| p.display().to_string());
            let command_enable = format!("systemctl --user enable {UNIT_NAME}");
            let command_disable = format!("systemctl --user disable {UNIT_NAME}");
            ui.add_space(theme::SPACE);
            ui.label(RichText::new("Unit file").color(t.text_dim));
            match &exe {
                Some(exe) => {
                    let text = hypsicare_recorder::spawn::systemd_user_unit(exe);
                    caption(ui, format!("Written to {unit_shown}"));
                    // closed until asked for, then whole: a small box that scrolls inside the page hides half of it
                    egui::CollapsingHeader::new("Show the unit file").id_salt("unit-text").show(ui, |ui| {
                        let frame = egui::Frame::new().fill(t.bg_window).inner_margin(egui::Margin::same(8));
                        frame.corner_radius(4).show(ui, |ui| {
                            let text = RichText::new(text).monospace().size(theme::SIZE_CAPTION + 0.5);
                            ui.add(egui::Label::new(text).wrap());
                        });
                    });
                }
                None if self.daemon_exe.is_loading() => {
                    state_label(ui, &describe_state(DataState::Waiting, None, &StateHints::default()));
                }
                None => {
                    state_label(
                        ui,
                        &describe_state(
                            DataState::ServiceAbsent,
                            Some("hypsicared: the binary was not found next to this program or on PATH"),
                            &StateHints {
                                thing: Some("the recorder binary"),
                                tool: Some("hypsicared"),
                                ..StateHints::default()
                            },
                        ),
                    );
                }
            }
            ui.add_space(theme::SPACE);
            ui.horizontal_wrapped(|ui| {
                let busy = self.login_change.is_loading();
                let enabled_now = state.as_ref().and_then(|r| r.value().copied());
                let can_enable = exe.is_some() && enabled_now != Some(true) && !busy && state.as_ref().is_some_and(|r| r.is_value());
                if ui.add_enabled(can_enable, Button::new("Enable start on login\u{2026}")).clicked() {
                    ctx.confirm(ConfirmRequest {
                        id: CONFIRM_ENABLE.to_string(),
                        title: "Start the recorder on login".to_string(),
                        summary: format!(
                            "Writes the unit file {unit_shown} and enables it for your user. The recorder then starts with your next login; nothing starts now."
                        ),
                        command: Some(command_enable.clone()),
                        password: PasswordPrompt::None,
                        confirm_label: "Enable".to_string(),
                        destructive: false,
                    });
                }
                let can_disable = enabled_now == Some(true) && !busy;
                if ui.add_enabled(can_disable, Button::new("Disable\u{2026}")).clicked() {
                    ctx.confirm(ConfirmRequest {
                        id: CONFIRM_DISABLE.to_string(),
                        title: "Stop starting the recorder on login".to_string(),
                        summary: format!("Disables the unit. The unit file {unit_shown} stays where it is."),
                        command: Some(command_disable.clone()),
                        password: PasswordPrompt::None,
                        confirm_label: "Disable".to_string(),
                        destructive: false,
                    });
                }
                if busy {
                    crate::widgets::spinner(ui);
                }
            });
            caption(ui, "A user unit needs no password. A recorder that is already running is not touched.");
            if let Some((ok, text)) = &self.login_note {
                note_line(ui, t, *ok, text);
            }
        });
    }
}

/// A labelled one-line text field with a unit hint and an inline error.
fn text_row(ui: &mut Ui, t: &Tokens, label: &str, value: &mut String, hint: &str, error: Option<&str>) {
    form_row(ui, t, label, |ui, id| {
        ui.horizontal_wrapped(|ui| {
            let invalid = error.is_some();
            let mut edit = TextEdit::singleline(value).desired_width(96.0).id_salt(("settings-field", label));
            if invalid {
                edit = edit.text_color(t.crit);
            }
            let r = ui.add(edit).labelled_by(id);
            if invalid {
                ui.painter().rect_stroke(
                    r.rect.expand(1.0),
                    3.0,
                    egui::Stroke::new(1.0, t.crit),
                    egui::StrokeKind::Outside,
                );
            }
            caption(ui, hint);
        });
        error_line(ui, t, error);
    });
}

fn error_line(ui: &mut Ui, t: &Tokens, error: Option<&str>) {
    if let Some(e) = error {
        ui.add(egui::Label::new(RichText::new(format!("! {e}")).color(t.crit).size(theme::SIZE_CAPTION + 0.5)).wrap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEXT: &str = "take effect the next time recording starts";

    fn restart_only() -> SaveOutcome {
        SaveOutcome { restart: vec!["network monitor"], ..SaveOutcome::default() }
    }

    #[test]
    fn the_save_note_promises_the_next_recording_only_to_what_it_reaches() {
        let plain = describe_outcome(&restart_only());
        assert!(plain.contains("network monitor") && !plain.contains(NEXT), "{plain}");
        let mixed = describe_outcome(&SaveOutcome { live_changes: true, ..restart_only() });
        assert!(mixed.contains("network monitor") && mixed.ends_with(&format!("The other changes {NEXT}.")), "{mixed}");
        let applied = describe_outcome(&SaveOutcome { nothing_to_apply: true, ..restart_only() });
        assert!(!applied.contains("already uses") && !applied.contains(NEXT), "{applied}");
        let stopped = describe_outcome(&SaveOutcome { not_running: true, ..SaveOutcome::default() });
        assert!(stopped.contains("not running"), "{stopped}");
    }
}
