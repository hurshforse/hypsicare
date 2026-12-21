//! The Recorder section: what the recorder reports, the options form, and start on login.

use super::form::{EVENT_SEVERITIES, Field, RecorderForm, live_patch};
use super::provider::UNIT_NAME;
use super::{SaveOutcome, SettingsView, card, note_line};
use crate::services::recorder::{CollectorKind, DaemonSettings, DaemonState, DaemonStatus, RecorderStatus};
use crate::state::AppAction;
use crate::theme::{self, Tokens};
use crate::units::{format_bytes, format_utc_datetime};
use crate::views::ViewCtx;
use crate::widgets::reading::describe_state;
use crate::widgets::{
    ConfirmRequest, DataState, Glyph, PasswordPrompt, StateHints, caption, chip, describe_missing, glyph,
    reading_label, reading_value, sanitize_inline, section_heading, state_label,
};
use egui::{Button, RichText, TextEdit, Ui};
use hypsicare_core::{Reading, Unit};

/// Id of the confirmation that enables start on login.
pub(super) const CONFIRM_ENABLE: &str = "settings-login-enable";
/// Id of the confirmation that disables start on login.
pub(super) const CONFIRM_DISABLE: &str = "settings-login-disable";

/// Width of the label column of the form.
const LABEL_W: f32 = 230.0;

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
        s.push_str(" The running recorder already uses these values.");
    } else {
        s.push_str(" They take effect the next time recording starts.");
    }
    if !out.restart.is_empty() {
        s.push_str(&format!(
            " Read only when the recorder process starts: {}. Stop the recorder (hypsicared stop) to use them.",
            out.restart.join(", ")
        ));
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
    let stroke =
        if outline { egui::Stroke::new(1.5, color) } else { egui::Stroke::new(1.0, theme::Theme::alpha(color, 110)) };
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
            ui.horizontal(|ui| {
                section_heading(ui, "Recorder status");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| match &status {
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
                });
            });
            match &status {
                RecorderStatus::Recording { started_ms, bytes, last_saved_ms, .. } => {
                    ui.horizontal(|ui| {
                        status_chip(ui, Glyph::Dot, "Recording", t.ok, false);
                        let size = match bytes {
                            Reading::Value(b) => format_bytes(*b as f64),
                            Reading::Unavailable(why) => {
                                format!("size unknown ({})", sanitize_inline(&why.to_string(), 80))
                            }
                        };
                        ui.label(format!("since {} UTC \u{b7} {size}", format_utc_datetime(*started_ms)));
                        match last_saved_ms {
                            Some(ms) => caption(ui, format!("last saved {} UTC", format_utc_datetime(*ms))),
                            None => caption(ui, "not saved yet"),
                        };
                    });
                    caption(ui, crate::wording::RECORDING_CONTINUITY);
                }
                RecorderStatus::NotRecording => {
                    ui.horizontal(|ui| {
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
        egui::Grid::new("recorder-detail").num_columns(4).spacing([28.0, 3.0]).show(ui, |ui| {
            ui.label(RichText::new("Version").color(t.text_dim));
            ui.label(RichText::new(&d.version).monospace());
            ui.label(RichText::new("Process").color(t.text_dim));
            ui.label(RichText::new(format!("pid {}", d.pid)).monospace());
            ui.end_row();
            ui.label(RichText::new("State").color(t.text_dim));
            ui.label(match d.state {
                DaemonState::Idle => "running, not recording",
                DaemonState::Recording => "recording",
                DaemonState::ShuttingDown => "shutting down",
            });
            ui.label(RichText::new("Sampling").color(t.text_dim));
            ui.label(RichText::new(format!("every {} ms", d.settings.recorder.metrics_interval_ms)).monospace());
            ui.end_row();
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
            for pair in rows.chunks(2) {
                for (label, r, unit) in pair {
                    readings_row(ui, t, label, r, *unit, prefs);
                }
                ui.end_row();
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
            egui::Grid::new("recorder-sources").num_columns(3).spacing([24.0, 3.0]).show(ui, |ui| {
                for (kind, reason) in &d.collectors_unavailable {
                    ui.label(RichText::new(format!("{} collector", kind.name())).color(t.text_dim));
                    let st = describe_state(
                        classify_reason(reason),
                        Some(reason),
                        &StateHints { thing: Some(kind.name()), tool: Some(kind.name()), ..StateHints::default() },
                    );
                    state_label(ui, &st);
                    caption(ui, sanitize_inline(reason, 90));
                    ui.end_row();
                }
                for s in &d.event_sources {
                    ui.label(RichText::new(format!("{} events", s.name)).color(t.text_dim));
                    match &s.unavailable {
                        None if s.following => {
                            ui.label(RichText::new("following").color(t.ok));
                            caption(ui, format!("{} recorded", s.recorded));
                        }
                        None => {
                            ui.label("not following");
                            caption(ui, "");
                        }
                        Some(reason) => {
                            let st = describe_state(
                                classify_reason(reason),
                                Some(reason),
                                &StateHints { thing: Some(&s.name), tool: Some(&s.name), ..StateHints::default() },
                            );
                            state_label(ui, &st);
                            caption(ui, sanitize_inline(reason, 90));
                        }
                    }
                    ui.end_row();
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
        let dirty = form != RecorderForm::from_settings(&self.saved);
        let running = ctx.services.recorder.detail().map(|d| d.settings);
        let writable = Self::can_write(ctx);
        let mut action: Option<(DaemonSettings, bool)> = None;
        card(ui, t, |ui| {
            ui.horizontal(|ui| {
                section_heading(ui, "Recording options");
                caption(ui, "Saved in config.toml, section [recorder]. Start recording uses these values.");
            });
            for n in &self.config_notes {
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
            ui.horizontal(|ui| {
                ui.add_sized([LABEL_W, 18.0], egui::Label::new(RichText::new("Record").color(t.text_dim)));
                ui.checkbox(&mut form.record_events, "Events (journal and kernel log)");
                ui.checkbox(&mut form.record_metrics, "Metrics");
            });
            ui.horizontal(|ui| {
                let l =
                    ui.add_sized([LABEL_W, 18.0], egui::Label::new(RichText::new("Event severity").color(t.text_dim)));
                egui::ComboBox::from_id_salt("settings-event-severity")
                    .selected_text(form.event_min_severity.name())
                    .show_ui(ui, |ui| {
                        for s in EVENT_SEVERITIES {
                            ui.selectable_value(&mut form.event_min_severity, s, s.name());
                        }
                    })
                    .response
                    .labelled_by(l.id);
                caption(ui, "Less severe events are kept only when they carry a diagnostic tag.");
            });
            ui.horizontal_wrapped(|ui| {
                ui.add_sized([LABEL_W, 18.0], egui::Label::new(RichText::new("Collectors").color(t.text_dim)));
                for k in CollectorKind::ALL {
                    let mut on = form.collectors.contains(&k);
                    let label = if k == CollectorKind::Process { "process (costly)" } else { k.name() };
                    if ui.checkbox(&mut on, label).changed() {
                        if on {
                            form.collectors.insert(k);
                        } else {
                            form.collectors.remove(&k);
                        }
                    }
                }
            });
            error_line(ui, t, errors.of(Field::Collectors));
            ui.horizontal(|ui| {
                ui.add_sized([LABEL_W, 18.0], egui::Label::new(RichText::new("Network monitor").color(t.text_dim)));
                ui.checkbox(&mut form.net_monitor, "Run the network monitor (opt-in)");
            });
            ui.horizontal(|ui| {
                ui.add_space(LABEL_W + ui.spacing().item_spacing.x);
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
            ui.horizontal(|ui| {
                let can_save = parsed.is_ok() && writable && !self.save.is_loading();
                let why_not = if !writable {
                    "Settings are not saved in this mode."
                } else if parsed.is_err() {
                    "Fix the highlighted values first."
                } else {
                    "Saving is already running."
                };
                if let Ok(s) = &parsed {
                    if ui.add_enabled(can_save, Button::new("Save")).on_disabled_hover_text(why_not).clicked() {
                        action = Some((s.clone(), false));
                    }
                    let live = ui.add_enabled(can_save && running.is_some(), Button::new("Save and apply now"));
                    let live = if running.is_some() {
                        live.on_hover_text("Also changes the running recorder, without restarting the recording.")
                    } else {
                        live.on_disabled_hover_text(
                            "The recorder process is not running; there is nothing to apply to.",
                        )
                    };
                    if live.clicked() {
                        action = Some((s.clone(), true));
                    }
                } else {
                    ui.add_enabled(false, Button::new("Save")).on_disabled_hover_text(why_not);
                    ui.add_enabled(false, Button::new("Save and apply now")).on_disabled_hover_text(why_not);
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
                if dirty {
                    caption(ui, "unsaved changes");
                }
                if errors.count() > 0 {
                    ui.label(RichText::new(format!("{} value(s) need attention", errors.count())).color(t.crit));
                }
            });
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
            if !apply {
                return Ok(out);
            }
            let Some(running) = running else {
                out.not_running = true;
                return Ok(out);
            };
            let (patch, restart) = live_patch(&running, &settings);
            out.restart = restart;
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
            ui.horizontal(|ui| {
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
                    egui::Frame::new().fill(t.bg_window).inner_margin(egui::Margin::same(8)).corner_radius(4).show(
                        ui,
                        |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("unit-text")
                                .max_height(150.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(text).monospace().size(theme::SIZE_CAPTION + 0.5),
                                        )
                                        .wrap(),
                                    );
                                });
                        },
                    );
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
            ui.horizontal(|ui| {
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
                    ui.spinner();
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
    ui.horizontal(|ui| {
        let l = ui.add_sized([LABEL_W, 20.0], egui::Label::new(RichText::new(label).color(t.text_dim)));
        let invalid = error.is_some();
        let mut edit = TextEdit::singleline(value).desired_width(96.0).id_salt(("settings-field", label));
        if invalid {
            edit = edit.text_color(t.crit);
        }
        let r = ui.add(edit).labelled_by(l.id);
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
}

fn error_line(ui: &mut Ui, t: &Tokens, error: Option<&str>) {
    if let Some(e) = error {
        ui.horizontal(|ui| {
            ui.add_space(LABEL_W + ui.spacing().item_spacing.x);
            ui.add(
                egui::Label::new(RichText::new(format!("! {e}")).color(t.crit).size(theme::SIZE_CAPTION + 0.5)).wrap(),
            );
        });
    }
}
