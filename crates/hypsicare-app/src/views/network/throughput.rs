//! The optional throughput test: download and upload speed against an endpoint the user supplies, and the
//! responsiveness-under-load figure. Nothing is contacted by default; starting needs an explicit confirmation
//! that names the endpoint(s) and the transfer caps.

use super::super::ViewCtx;
use super::forward::Forwarder;
use super::paint::{card, key, ms, value_or_state};
use super::provider::{Env, Progress, ThroughputOutcome, UrlCheck, check_url, url_authority};
use super::runner::{NetRunHandle, Tee, rebind_evidence};
use super::{detail_prose, small_prose};
use crate::theme::{self, SeriesKind, Theme};
use crate::units::{format_bytes, format_value};
use crate::widgets::{
    ConfirmRequest, GraphPoint, GraphSeries, PasswordPrompt, StateHints, TimeGraph, XLabels, YAxis, caption, card_grid,
    chip, describe_missing, sanitize_inline, section_heading, state_label, verdict_chip,
};
use egui::{RichText, Ui};
use hypsicare_core::{Reading, TestKind, TestSpec, Unit};
use hypsicare_net::ThroughputConfig;
use hypsicare_net::throughput::{DirectionResult, Grade, Responsiveness, StopReason, ThroughputPhase};
use std::sync::Arc;
use std::time::Duration;

/// The id of the confirmation dialog.
pub(super) const CONFIRM_ID: &str = "network-throughput";

/// State of the panel.
#[derive(Default)]
pub(super) struct ThroughputPanel {
    download: String,
    upload: String,
    run: NetRunHandle<ThroughputOutcome>,
    result: Option<ThroughputOutcome>,
    progress: Arc<Progress>,
    pending: Option<ThroughputConfig>,
    stopped: bool,
    forward: Forwarder,
}

fn stop_words(s: StopReason) -> &'static str {
    match s {
        StopReason::Completed => "the whole body was transferred",
        StopReason::ByteCap => "stopped at the byte cap",
        StopReason::TimeCap => "stopped at the time cap",
        StopReason::Cancelled => "stopped by the user",
        StopReason::ConnectionClosedEarly => "the connection closed early: the transfer is incomplete",
    }
}

fn phase_words(p: ThroughputPhase) -> &'static str {
    match p {
        ThroughputPhase::Idle => "idle",
        ThroughputPhase::Download => "download",
        ThroughputPhase::Upload => "upload",
    }
}

/// The fastest moment of either direction, so that both graphs have one scale.
fn fastest(results: [&Reading<DirectionResult>; 2]) -> f64 {
    let points = results.into_iter().filter_map(Reading::value).flat_map(|d| &d.points);
    points.map(|p| p.bits_per_sec).filter(|v| v.is_finite()).fold(0.0, f64::max)
}

/// One direction. `top` is the upper end of the graph's scale, in bits per second.
fn direction_block(ui: &mut Ui, th: &Theme, ctx: &ViewCtx<'_>, name: &str, r: &Reading<DirectionResult>, top: f64) {
    let t = th.tokens;
    let prefs = ctx.prefs();
    card(ui, &t, |ui| {
        section_heading(ui, name);
        match r {
            Reading::Unavailable(m) => {
                state_label(ui, &describe_missing(m, &StateHints::thing(&format!("{} result", name.to_lowercase()))));
                detail_prose(ui, sanitize_inline(&m.detail, 220));
            }
            Reading::Value(d) => {
                caption(ui, format!("endpoint {}", sanitize_inline(&d.host, 80)));
                let bad = d.stopped_by == StopReason::ConnectionClosedEarly;
                // what the key column leaves; "Transferred" is its widest word
                let value_width = ui.available_width()
                    - crate::widgets::text_width(ui, "Transferred", &egui::TextStyle::Small)
                    - 14.0;
                egui::Grid::new(("tp-dir", name)).num_columns(2).spacing([12.0, 3.0]).show(ui, |ui| {
                    key(ui, &t, "Mean");
                    ui.label(
                        RichText::new(format_value(Unit::BitsPerSec, d.mean_bits_per_sec, prefs))
                            .monospace()
                            .size(18.0),
                    );
                    ui.end_row();
                    key(ui, &t, "Peak");
                    ui.label(RichText::new(format_value(Unit::BitsPerSec, d.peak_bits_per_sec, prefs)).monospace());
                    ui.end_row();
                    key(ui, &t, "Transferred");
                    ui.label(
                        RichText::new(format!("{} in {:.1} s", format_bytes(d.bytes as f64), d.duration_ms / 1000.0))
                            .monospace(),
                    );
                    ui.end_row();
                    key(ui, &t, "Ended");
                    let size = egui::vec2(value_width, ui.spacing().interact_size.y);
                    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let text = RichText::new(stop_words(d.stopped_by)).color(if bad { t.crit } else { t.text_dim });
                        ui.add(egui::Label::new(text).wrap());
                    });
                    ui.end_row();
                });
                let pts: Vec<GraphPoint> =
                    d.points.iter().map(|p| GraphPoint::value(p.t_ms as f64, p.bits_per_sec)).collect();
                let end = d.points.last().map_or(1000.0, |p| p.t_ms.max(1) as f64);
                let series =
                    [GraphSeries::new(name, th.series_color(SeriesKind::Network), Unit::BitsPerSec, pts).filled()];
                TimeGraph::new(("tp-graph", name), "throughput over time", &series, (0.0, end))
                    .height(90.0)
                    .gap_threshold_ms(2000.0)
                    .y_axis(YAxis::Fixed(0.0, if top > 0.0 { top * 1.05 } else { 1.0 }))
                    .x_labels(XLabels::SinceStart)
                    .prefs(prefs)
                    .interactive(false)
                    .show(ui);
            }
        }
    });
}

fn responsiveness_block(ui: &mut Ui, th: &Theme, r: &Reading<Responsiveness>) {
    let t = th.tokens;
    card(ui, &t, |ui| {
        section_heading(ui, "Responsiveness under load");
        match r {
            Reading::Unavailable(m) => {
                state_label(ui, &describe_missing(m, &StateHints::thing("responsiveness figure")));
                detail_prose(ui, sanitize_inline(&m.detail, 220));
            }
            Reading::Value(r) => {
                ui.label(RichText::new(format!("{:.0} round trips per minute", r.rpm)).monospace().size(18.0));
                let (text, color) = match r.grade {
                    Grade::Good => ("Good", t.ok),
                    Grade::Fair => ("Fair", t.warn),
                    Grade::Poor => ("Poor", t.crit),
                };
                // on its own row: a chip does not wrap, so beside the figure it can widen the column
                ui.horizontal(|ui| {
                    chip(ui, text, color, false)
                        .on_hover_text("Graded from the latency added while the link is busy, and from loss.");
                });
                egui::Grid::new("tp-load").num_columns(2).spacing([12.0, 3.0]).show(ui, |ui| {
                    let rows = [
                        ("Idle latency", ms(r.idle_p50_ms)),
                        ("Loaded latency", ms(r.loaded_p50_ms)),
                        ("Added latency", format!("+{}", ms(r.added_ms))),
                    ];
                    for (name, value) in rows {
                        key(ui, &t, name);
                        ui.label(RichText::new(value).monospace())
                            .on_hover_text("The median of the probes, with the link idle or busy.");
                        ui.end_row();
                    }
                    key(ui, &t, "Loss under load");
                    let color = if r.loaded_loss_pct > 1.0 { t.warn } else { t.text };
                    let loss = Reading::Value(r.loaded_loss_pct);
                    value_or_state(ui, &loss, color, &StateHints::default(), |v| format!("{v:.1} %"));
                    ui.end_row();
                });
                // a sentence of its own, below the figures
                ui.label(
                    RichText::new(format!(
                        "Measured against the {} during {}.",
                        format!("{:?}", r.basis).to_lowercase(),
                        phase_words(r.worst_phase)
                    ))
                    .size(theme::SIZE_CAPTION)
                    .color(t.text_dim),
                );
                if !r.lost_all_phases.is_empty() {
                    let phases: Vec<&str> = r.lost_all_phases.iter().map(|p| phase_words(*p)).collect();
                    ui.label(
                        RichText::new(format!(
                            "Every probe was lost during {}: the loaded median is a lower bound.",
                            phases.join(" and ")
                        ))
                        .color(t.crit),
                    );
                }
            }
        }
    });
}

impl ThroughputPanel {
    /// `true` while the test runs.
    pub(super) fn running(&self) -> bool {
        self.run.is_active()
    }

    /// Collects a finished run; call every frame. The runner has already adopted the result (Results,
    /// badge, toast, recorder); this takes the full report the page is drawn from.
    pub(super) fn poll(&mut self, ctx: &mut ViewCtx<'_>) {
        if self.run.poll(ctx.services, |out, runner_result| {
            let mut result = runner_result.clone();
            rebind_evidence(&mut result.findings, &result.run);
            out.report.run = result.run.clone();
            out.result = result;
        }) {
            if let Some(out) = self.run.take_value() {
                self.forward.observe(ctx, &out.result);
                self.result = Some(out);
            } else if let Some(e) = self.run.error() {
                ctx.toast_error(format!("The throughput test produced no result: {e}"));
            }
        }
    }

    /// Shows `outcome` as if a run had just finished, without forwarding it (the synthetic demo result).
    pub(super) fn seed(&mut self, outcome: ThroughputOutcome, download: &str, upload: &str) {
        self.download = download.to_string();
        self.upload = upload.to_string();
        self.result = Some(outcome);
    }

    fn answer(&mut self, ctx: &mut ViewCtx<'_>, env: &Env<'_>) {
        match ctx.confirmed(CONFIRM_ID) {
            Some(true) => {
                if let Some(cfg) = self.pending.take() {
                    self.progress.reset();
                    self.stopped = false;
                    self.result = None;
                    self.forward.clear();
                    let provider = Arc::clone(env.provider);
                    let progress = Arc::clone(&self.progress);
                    let config = serde_json::to_value(&cfg).unwrap_or(serde_json::Value::Null);
                    let mut spec = TestSpec::new(TestKind::NetThroughput, "Network throughput test");
                    // the limits the engine itself would put on the spec
                    let per = cfg.max_secs_per_direction.clamp(1.0, hypsicare_net::throughput::HARD_MAX_SECS);
                    spec.duration_limit =
                        Some(Duration::from_secs_f64(cfg.idle_secs.clamp(0.5, 30.0) + 2.0 * per + 20.0));
                    spec.budget.workers = Some(1);
                    spec.budget.memory_bytes = Some(8 * 1024 * 1024);
                    self.forward.arm(ctx);
                    self.run.start(
                        ctx.services,
                        spec,
                        config,
                        Box::new(move |cancel, runner_sink| {
                            provider.run_throughput(cfg, cancel, &Tee(runner_sink, progress.as_ref()))
                        }),
                        |o| &o.result,
                    );
                }
            }
            Some(false) => self.pending = None,
            None => {}
        }
    }

    fn ask(&mut self, ctx: &mut ViewCtx<'_>, env: &Env<'_>, dl: Option<String>, ul: Option<String>) {
        let mut cfg = env.provider.throughput_base();
        cfg.download_url = dl.clone();
        cfg.upload_url = ul.clone();
        let cap_bytes = cfg.max_bytes_per_direction.clamp(64 * 1024, hypsicare_net::throughput::HARD_MAX_BYTES);
        let cap_secs = cfg.max_secs_per_direction.clamp(1.0, hypsicare_net::throughput::HARD_MAX_SECS);
        let mut parts: Vec<String> = Vec::new();
        if let Some(d) = &dl {
            parts.push(format!("download from {} (a GET request)", url_authority(d)));
        }
        if let Some(u) = &ul {
            parts.push(format!("upload to {} (POST requests with generated data)", url_authority(u)));
        }
        let directions = if dl.is_some() && ul.is_some() { 2.0 } else { 1.0 };
        let summary = format!(
            "Hypsicare will {}. Each direction stops after {} or {:.0} s, whichever comes first, so at most {} is used. It also sends small latency probes to your gateway and to the endpoint to measure how the connection behaves under load. The endpoint operator will see your address. This uses your internet connection and may count against a data cap.",
            parts.join(" and "),
            format_bytes(cap_bytes as f64),
            cap_secs,
            format_bytes(cap_bytes as f64 * directions),
        );
        self.pending = Some(cfg);
        ctx.confirm(ConfirmRequest {
            id: CONFIRM_ID.into(),
            title: "Start the throughput test?".into(),
            summary,
            command: None,
            password: PasswordPrompt::None,
            confirm_label: "Start throughput test".into(),
            destructive: false,
        });
    }

    fn url_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str, enabled: bool) -> UrlCheck {
        let l = ui.label(label);
        let width = ui.available_width().min(420.0);
        ui.add(egui::TextEdit::singleline(value).hint_text(hint).desired_width(width).interactive(enabled))
            .labelled_by(l.id);
        if value.len() > 2100 {
            *value = value.chars().take(2100).collect();
        }
        check_url(value)
    }

    /// Draws the panel.
    pub(super) fn show(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, env: &Env<'_>, busy_other: bool) {
        self.answer(ctx, env);
        let th = ctx.theme();
        let t = th.tokens;
        let running = self.run.is_active();
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Throughput and responsiveness");
                ui.label(RichText::new("optional").color(t.text_dim));
            });
            small_prose(
                ui,
                t.text_faint,
                "Nothing is contacted by default. Enter the address of a server you choose: any HTTP(S) address that serves a large file for download and/or accepts POST uploads.",
            );
            let base = env.provider.throughput_base();
            small_prose(
                ui,
                t.text_faint,
                format!(
                    "Transfers stop after {} or {:.0} s per direction (hard limit {} and {:.0} s).",
                    format_bytes(base.max_bytes_per_direction as f64),
                    base.max_secs_per_direction,
                    format_bytes(hypsicare_net::throughput::HARD_MAX_BYTES as f64),
                    hypsicare_net::throughput::HARD_MAX_SECS
                ),
            );
            ui.add_space(theme::SPACE);
            let dl_check = Self::url_field(
                ui,
                "Download URL",
                &mut self.download,
                "https://your-server.example/large-file",
                !running,
            );
            let ul_check =
                Self::url_field(ui, "Upload URL", &mut self.upload, "https://your-server.example/upload", !running);
            for (what, c) in [("download", &dl_check), ("upload", &ul_check)] {
                if let UrlCheck::Invalid(why) = c {
                    ui.label(RichText::new(format!("The {what} address cannot be used: {why}.")).color(t.crit));
                }
            }
            let any_invalid = matches!(dl_check, UrlCheck::Invalid(_)) || matches!(ul_check, UrlCheck::Invalid(_));
            let valid = |c: &UrlCheck| match c {
                UrlCheck::Valid(u) => Some(u.clone()),
                _ => None,
            };
            let (dl, ul) = (valid(&dl_check), valid(&ul_check));
            ui.horizontal_wrapped(|ui| {
                let can = !running && !busy_other && !any_invalid && (dl.is_some() || ul.is_some());
                if ui.add_enabled(can, egui::Button::new("Run throughput test\u{2026}")).clicked() {
                    self.ask(ctx, env, dl.clone(), ul.clone());
                }
                if running && ui.button("Stop throughput test").clicked() {
                    self.run.stop(ctx.services);
                    self.stopped = true;
                    ctx.toast_info("Throughput test stopped.");
                }
                if dl.is_none() && ul.is_none() && !any_invalid && !running {
                    caption(ui, "Enter at least one address to enable the test.");
                } else if busy_other && !running {
                    caption(ui, "The guided test is running; wait for it to finish or stop it first.");
                }
            });
            if running || self.stopped || self.result.is_some() || self.run.error().is_some() {
                ui.add_space(theme::SPACE);
            }
            if running {
                let p = self.progress.get();
                ui.horizontal_wrapped(|ui| {
                    match p.fraction {
                        Some(f) => {
                            ui.add(
                                egui::ProgressBar::new(f.clamp(0.0, 1.0))
                                    .fill(t.progress_fill(t.accent))
                                    .desired_width(ui.available_width().min(260.0))
                                    .show_percentage(),
                            );
                        }
                        None => {
                            crate::widgets::spinner(ui);
                        }
                    }
                    ui.label(if p.phase.is_empty() { "starting".to_string() } else { sanitize_inline(&p.phase, 80) });
                });
                ui.ctx().request_repaint_after(Duration::from_millis(250));
                return;
            }
            let Some(out) = self.result.as_ref() else {
                if let Some(e) = self.run.error() {
                    state_label(ui, &describe_missing(e, &StateHints::thing("throughput result")));
                    detail_prose(ui, sanitize_inline(&e.detail, 240));
                } else if self.stopped {
                    caption(ui, "The test was stopped. No result was kept.");
                }
                return;
            };
            ui.horizontal(|ui| {
                verdict_chip(ui, &out.result.verdict);
            });
            for f in out.result.findings.iter().take(3) {
                ui.label(RichText::new(sanitize_inline(&f.summary, 260)).color(t.warn));
            }
            ui.add_space(theme::SPACE);
            let report = &out.report;
            let top = fastest([&report.download, &report.upload]);
            card_grid(ui, 3, 280.0, 3, |ui, i| match i {
                0 => direction_block(ui, &th, ctx, "Download", &report.download, top),
                1 => direction_block(ui, &th, ctx, "Upload", &report.upload, top),
                _ => responsiveness_block(ui, &th, &report.responsiveness),
            });
            self.forward.show(ui, ctx);
        });
    }
}
