//! The Board view: grouped motherboard sensors with mapping-confidence chips, and the hardware error sources
//! (EDAC memory-controller counters, PCIe AER, machine checks) with last-seen times and evidence links
//! (UI_DESIGN section 5, "Board").
//!
//! The view owns no I/O. A [`BoardProvider`] (real or synthetic) is called from a job; the view draws the
//! answer with the shared data-state widgets, so a missing reading is never a zero. Findings come from
//! `hypsicare-health` and are phrased as evidence, never as a verdict.

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::{Async, AsyncStatus};
use crate::theme::{self, SeriesKind, Tokens};
use crate::units::{format_age_ms, format_utc_datetime};
use crate::widgets::graph::{GraphSeries, TimeGraph, YAxis};
use crate::widgets::{
    StateHints, caption, chip, confidence_chip, describe_missing, page_title, reading_label, reading_value,
    sanitize_inline, section_heading, severity_dot, state_label,
};
use egui::{CornerRadius, Frame, Margin, RichText, Stroke, Ui, vec2};
use hypsicare_core::{Confidence, Finding, Missing, Novelty, Reading};
use hypsicare_health::board::{
    AerCounters, AerDevice, BOARD_DISCLAIMER, EdacController, HwmonChip, LastSeen, MachineCheckInfo, SensorChannel,
    SensorKind,
};
use std::sync::Arc;

#[path = "board/demo.rs"]
mod demo;
#[path = "board/provider.rs"]
mod provider;
#[cfg(test)]
#[path = "board/tests.rs"]
mod tests;

use demo::{DemoBoard, DemoBoardProvider};
use provider::{BoardBundle, BoardProvider, LiveBoard};

/// The sentence at the top of the page (UI_DESIGN section 5).
pub(crate) const HEADER_DISCLAIMER: &str =
    "Evidence worth investigating \u{2014} not a certification of the board or power supply.";

/// The text of a mapping chip whose label comes from the driver.
pub(crate) const CHIP_LABEL: &str = "chip label";

/// The text of a mapping chip for an unlabelled channel.
pub(crate) const GENERIC_INPUT: &str = "generic input \u{2014} mapping uncertain";

/// Seconds between two automatic reads while the view is visible.
const REFRESH_SECS: f64 = 5.0;

/// Width of a sensor sparkline.
const SPARK_W: f32 = 120.0;

/// The Board view.
#[derive(Default)]
pub struct BoardView {
    provider: Option<Arc<dyn BoardProvider>>,
    data: Async<BoardBundle>,
    /// UI time (seconds) when the current or last read was started; `None` until the first frame after a start.
    started_at: Option<f64>,
    reload_wanted: bool,
}

impl std::fmt::Debug for BoardView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardView").field("loading", &self.data.is_loading()).finish_non_exhaustive()
    }
}

impl BoardView {
    fn with_provider(p: Arc<dyn BoardProvider>) -> Self {
        Self { provider: Some(p), ..Self::default() }
    }

    /// A view that shows the synthetic desktop machine (no ECC, AER counters that moved) whatever the data
    /// source of the application is. Used by the tests.
    #[must_use]
    pub fn demo_desktop() -> Self {
        Self::with_provider(Arc::new(DemoBoardProvider::new(DemoBoard::Desktop)))
    }

    /// A view that shows the synthetic server machine (EDAC counters, machine-check counts and tools).
    #[must_use]
    pub fn demo_server() -> Self {
        Self::with_provider(Arc::new(DemoBoardProvider::new(DemoBoard::Server)))
    }

    /// A view over the real machine regardless of the data source. Never use it in tests.
    #[must_use]
    pub fn live() -> Self {
        Self::with_provider(Arc::new(LiveBoard::new()))
    }

    fn ensure_provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn BoardProvider> {
        if let Some(p) = &self.provider {
            return Arc::clone(p);
        }
        let p: Arc<dyn BoardProvider> = if ctx.services.source.synthetic() {
            let source = Arc::clone(&ctx.services.source);
            Arc::new(DemoBoardProvider::with_clock(DemoBoard::Desktop, Arc::new(move || source.now_ms())))
        } else {
            Arc::new(LiveBoard::new())
        };
        self.provider = Some(Arc::clone(&p));
        p
    }

    fn reload(&mut self, ctx: &mut ViewCtx<'_>) {
        let p = self.ensure_provider(ctx);
        self.data.start(&ctx.services.jobs, "board-read", move |cancel| p.read(cancel));
        self.started_at = None;
        self.reload_wanted = false;
    }

    fn header(&mut self, ui: &mut Ui, ctx: &ViewCtx<'_>) {
        let t = ctx.tokens();
        ui.horizontal(|ui| {
            page_title(ui, "Board");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Refresh").clicked() {
                    self.reload_wanted = true;
                }
                let synthetic = self.provider.as_ref().is_some_and(|p| p.synthetic());
                let mut text = String::new();
                if synthetic {
                    text.push_str("Synthetic demo data \u{b7} ");
                }
                match self.data.value() {
                    Some(b) => {
                        text.push_str(&format!("read {}", format_age_ms(ctx.now_ms() - b.taken_ms)));
                    }
                    None if self.data.is_loading() => text.push_str("reading\u{2026}"),
                    None => text.push_str("not read"),
                }
                ui.label(RichText::new(text).size(theme::SIZE_CAPTION).color(t.text_faint));
            });
        });
        ui.add_space(theme::SPACE);
        Frame::new()
            .fill(theme::Theme::alpha(t.accent, 18))
            .stroke(Stroke::new(1.0, theme::Theme::alpha(t.accent, 90)))
            .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(Margin::symmetric(theme::CARD_PADDING as i8, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(HEADER_DISCLAIMER);
            });
        ui.add_space(theme::SPACE * 2.0);
    }
}

impl View for BoardView {
    fn id(&self) -> ViewId {
        ViewId::Board
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.reload(ctx);
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.data.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if self.provider.is_none() || matches!(self.data.status(), AsyncStatus::Idle) {
            self.reload(ctx);
        }
        self.data.poll();
        let now = ui.input(|i| i.time);
        if self.started_at.is_none() {
            self.started_at = Some(now);
        }
        let due = self.started_at.is_some_and(|s| now - s >= REFRESH_SECS);
        if (self.reload_wanted || due) && !self.data.is_loading() {
            self.reload(ctx);
            self.started_at = Some(now);
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));

        ui.add_space(theme::SPACE);
        self.header(ui, ctx);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let Some(bundle) = self.data.value() else {
                if let Some(e) = self.data.error() {
                    let t = ctx.tokens();
                    card(ui, &t, |ui| {
                        state_label(ui, &describe_missing(e, &StateHints::thing("board sensors")));
                        caption(ui, sanitize_inline(&e.detail, 240));
                        if ui.button("Retry").clicked() {
                            self.reload_wanted = true;
                        }
                    });
                } else {
                    state_label(
                        ui,
                        &crate::widgets::reading::describe_state(
                            crate::widgets::DataState::Waiting,
                            None,
                            &StateHints::default(),
                        ),
                    );
                }
                return;
            };
            sensors(ui, ctx, bundle);
            error_sources(ui, ctx, bundle);
            findings(ui, ctx, bundle);
            about(ui, ctx, bundle);
            ui.add_space(theme::SPACE * 2.0);
        });
    }
}

/// A card followed by the page's standard gap.
pub(super) fn card(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui)) {
    crate::widgets::card(ui, t, add);
    ui.add_space(theme::SPACE * 2.0);
}

pub(super) use crate::widgets::dim;

fn head_cell(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.label(RichText::new(text).size(theme::SIZE_CAPTION).strong().color(t.text_dim));
}

/// `1 error` / `7 errors`.
fn count_text(n: u64, noun: &str) -> String {
    if n == 1 { format!("1 {noun}") } else { format!("{n} {noun}s") }
}

fn series_kind(k: SensorKind) -> SeriesKind {
    match k {
        SensorKind::Temperature => SeriesKind::Temperature,
        SensorKind::Fan => SeriesKind::Fan,
        SensorKind::Voltage | SensorKind::Power | SensorKind::Current => SeriesKind::Power,
    }
}

/// The text of the mapping chip of a channel (UI_DESIGN: `chip label` vs `generic input — mapping uncertain`).
pub(crate) fn mapping_chip_text(c: Confidence) -> &'static str {
    match c {
        Confidence::Verified | Confidence::Suspected => CHIP_LABEL,
        Confidence::Uncertain | Confidence::Unknown => GENERIC_INPUT,
    }
}

fn mapping_chip(ui: &mut Ui, t: &Tokens, ch: &SensorChannel) {
    let color = match ch.mapping_confidence {
        Confidence::Verified => t.accent_2,
        Confidence::Suspected => t.info,
        Confidence::Uncertain | Confidence::Unknown => t.warn,
    };
    let tip = format!(
        "{}: {}\nSource: {}",
        crate::widgets::chips::confidence_text(ch.mapping_confidence),
        sanitize_inline(&ch.mapping_note, 240),
        sanitize_inline(&ch.source, 200)
    );
    chip(ui, mapping_chip_text(ch.mapping_confidence), color, false).on_hover_text(tip);
}

fn limits_text(ch: &SensorChannel, prefs: crate::units::UnitPrefs) -> Option<String> {
    let unit = ch.kind.unit();
    let mut parts = Vec::new();
    for (name, r) in [("min", &ch.min), ("max", &ch.max), ("crit", &ch.crit)] {
        if let Reading::Value(v) = r {
            parts.push(format!("{name} {}", crate::units::format_value(unit, *v, prefs)));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

fn sparkline(ui: &mut Ui, ctx: &ViewCtx<'_>, ch: &SensorChannel) {
    let t = ctx.tokens();
    let h = &ctx.services.histories;
    let id = ch.metric.0.as_str();
    let (from, to) = ctx.window();
    let w = h.window_info(id, from, to);
    if !h.has(id) || w.points.is_empty() {
        ui.label(RichText::new("no history").size(theme::SIZE_CAPTION).color(t.text_faint))
            .on_hover_text(format!("The sampler has no series named {id}."));
        return;
    }
    let interval_ms = u64::try_from(ctx.state.interval.as_millis()).unwrap_or(1000) as f64;
    let gap = w.gap_ms((interval_ms * 3.0).max(2500.0));
    let series = [GraphSeries::new(
        ch.display_name.clone(),
        ctx.theme().series_color(series_kind(ch.kind)),
        ch.kind.unit(),
        w.points,
    )];
    ui.allocate_ui(vec2(SPARK_W, 26.0), |ui| {
        TimeGraph::new(("board-spark", id), "sensor history", &series, (from as f64, to as f64))
            .height(24.0)
            .axes(false)
            .interactive(false)
            .y_axis(YAxis::Auto { zero_based: false })
            .gap_threshold_ms(gap)
            .prefs(ctx.prefs())
            .show(ui);
    });
}

fn sensors(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    let prefs = ctx.prefs();
    let hw = match &b.snapshot.hwmon {
        Reading::Value(h) => h,
        Reading::Unavailable(m) => {
            card(ui, &t, |ui| {
                section_heading(ui, "Sensors");
                state_label(ui, &describe_missing(m, &StateHints::thing("hwmon sensor")));
                if !m.detail.is_empty() {
                    caption(ui, sanitize_inline(&m.detail, 240));
                }
            });
            return;
        }
    };
    if hw.chips.is_empty() {
        card(ui, &t, |ui| {
            section_heading(ui, "Sensors");
            state_label(
                ui,
                &describe_missing(
                    &Missing::not_present("no hwmon chip is registered"),
                    &StateHints::thing("hwmon chip"),
                ),
            );
        });
        return;
    }
    for (kind, rows) in hw.grouped() {
        card(ui, &t, |ui| {
            ui.horizontal(|ui| {
                section_heading(ui, kind.heading());
                caption(ui, format!("{} reading{}", rows.len(), if rows.len() == 1 { "" } else { "s" }));
            });
            ui.add_space(theme::SPACE);
            egui::Grid::new(("board-sensors", kind.heading())).num_columns(5).striped(true).spacing([18.0, 6.0]).show(
                ui,
                |ui| {
                    for h in ["Sensor", "Reading", "Limits", "History", "Mapping"] {
                        head_cell(ui, &t, h);
                    }
                    ui.end_row();
                    for (chip_info, ch) in rows {
                        sensor_row(ui, ctx, chip_info, ch, prefs);
                        ui.end_row();
                    }
                },
            );
        });
    }
}

fn sensor_row(
    ui: &mut Ui,
    ctx: &ViewCtx<'_>,
    chip_info: &HwmonChip,
    ch: &SensorChannel,
    prefs: crate::units::UnitPrefs,
) {
    let t = ctx.tokens();
    ui.horizontal(|ui| {
        ui.set_min_width(170.0);
        ui.label(sanitize_inline(&ch.display_name, 40));
        ui.label(
            RichText::new(format!(
                "{} \u{b7} {}",
                sanitize_inline(&chip_info.name, 24),
                sanitize_inline(&chip_info.bus, 12)
            ))
            .size(theme::SIZE_CAPTION)
            .color(t.text_faint),
        )
        .on_hover_text(match &chip_info.driver {
            Reading::Value(d) => format!("Driver: {}", sanitize_inline(d, 40)),
            Reading::Unavailable(_) => "Driver unknown".to_string(),
        });
    });
    ui.horizontal(|ui| {
        let hints = StateHints { thing: Some("this sensor"), source: Some(&ch.source), ..StateHints::default() };
        reading_value(ui, &ch.value, ch.kind.unit(), prefs, &hints);
        if ch.alarm.value() == Some(&true) {
            chip(ui, "driver alarm", t.warn, false)
                .on_hover_text("The driver raised this channel's alarm flag (a limit was crossed).");
        }
    });
    match limits_text(ch, prefs) {
        Some(text) => dim(ui, &t, text),
        None => {
            caption(ui, "no limits reported");
        }
    }
    sparkline(ui, ctx, ch);
    ui.vertical(|ui| {
        mapping_chip(ui, &t, ch);
        if let Some(g) = &ch.rail_guess {
            caption(ui, format!("closest nominal rail: {:.1} V (guess)", g.nominal_volts)).on_hover_text(&g.note);
        }
    });
}

// ---------------------------------------------------------------------------------------------------
// hardware error sources

fn error_sources(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    ui.horizontal(|ui| {
        section_heading(ui, "Hardware error sources");
    });
    ui.add_space(theme::SPACE);
    card(ui, &t, |ui| edac_section(ui, ctx, b));
    card(ui, &t, |ui| aer_section(ui, ctx, b));
    card(ui, &t, |ui| mce_section(ui, ctx, b));
}

/// The "last seen" cell: the time of the newest matching kernel event with a link to it, or why there is none.
fn last_seen_cell(ui: &mut Ui, ctx: &mut ViewCtx<'_>, last: Option<&LastSeen>, events: &Reading<usize>) {
    let t = ctx.tokens();
    match (last, events) {
        (Some(l), _) => {
            ui.vertical(|ui| {
                let age = ctx.now_ms() - l.ts.wall_ms;
                ui.label(RichText::new(format!("{} UTC", format_utc_datetime(l.ts.wall_ms))).monospace().color(t.text));
                ui.horizontal(|ui| {
                    if age >= 0 {
                        caption(ui, format_age_ms(age));
                    }
                    ctx.evidence_link(ui, "Open event", &EvidenceTarget::Event(l.origin.clone()));
                });
            });
        }
        (None, Reading::Value(_)) => {
            caption(ui, "none in this boot's kernel log").on_hover_text(
                "Counters carry no time. Only warnings in the current boot's kernel log can date an error.",
            );
        }
        (None, Reading::Unavailable(m)) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("kernel log")));
        }
    }
}

fn count_cell(ui: &mut Ui, r: &Reading<u64>, noun: &str, hints: &StateHints<'_>) {
    reading_label(ui, r, hints, |v| count_text(*v, noun));
}

fn edac_section(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    section_heading(ui, "Memory controller errors (EDAC)");
    ui.add_space(theme::SPACE);
    match &b.snapshot.edac {
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("EDAC memory controller")));
            if !m.detail.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(sanitize_inline(&m.detail, 400)).size(theme::SIZE_CAPTION).color(t.text_faint),
                    )
                    .wrap(),
                );
            }
        }
        Reading::Value(s) => {
            for c in &s.controllers {
                edac_controller(ui, ctx, b, c);
            }
            if s.controllers.is_empty() {
                caption(ui, "EDAC is loaded but no controller reports.");
            }
        }
    }
}

fn edac_controller(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle, c: &EdacController) {
    let t = ctx.tokens();
    ui.horizontal(|ui| {
        ui.label(RichText::new(sanitize_inline(&c.name, 20)).strong());
        reading_label(ui, &c.mc_name, &StateHints::thing("controller name"), |s| sanitize_inline(s, 60));
        reading_label(ui, &c.size_mb, &StateHints::thing("controller memory size"), |v| {
            crate::units::format_bytes(*v as f64 * 1024.0 * 1024.0)
        });
        reading_label(ui, &c.seconds_since_reset, &StateHints::thing("controller uptime"), |v| {
            format!("counting for {}", crate::units::format_hms_short(*v))
        });
    });
    egui::Grid::new(("edac", c.index)).num_columns(4).striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
        for h in ["Counter", "Corrected (CE)", "Uncorrected (UE)", "Last seen"] {
            head_cell(ui, &t, h);
        }
        ui.end_row();
        ui.label("Controller total");
        count_cell(ui, &c.ce_count, "error", &StateHints::thing("corrected error count"));
        count_cell(ui, &c.ue_count, "error", &StateHints::thing("uncorrected error count"));
        ui.vertical(|ui| {
            dim(ui, &t, "CE");
            last_seen_cell(ui, ctx, c.last_ce_seen.as_ref(), &b.events);
            dim(ui, &t, "UE");
            last_seen_cell(ui, ctx, c.last_ue_seen.as_ref(), &b.events);
        });
        ui.end_row();
        for d in &c.dimms {
            ui.vertical(|ui| {
                ui.label(sanitize_inline(&d.name, 24));
                reading_label(ui, &d.label, &StateHints::thing("DIMM label"), |s| sanitize_inline(s, 48));
            });
            count_cell(ui, &d.ce_count, "error", &StateHints::thing("corrected error count"));
            count_cell(ui, &d.ue_count, "error", &StateHints::thing("uncorrected error count"));
            ui.horizontal(|ui| {
                reading_label(ui, &d.size_mb, &StateHints::thing("DIMM size"), |v| {
                    crate::units::format_bytes(*v as f64 * 1024.0 * 1024.0)
                });
                reading_label(ui, &d.mem_type, &StateHints::thing("memory type"), |s| sanitize_inline(s, 12));
            });
            ui.end_row();
        }
    });
    ui.add_space(theme::SPACE);
}

fn aer_totals(c: &AerCounters) -> u64 {
    c.effective_total()
}

fn aer_counter_cell(ui: &mut Ui, t: &Tokens, r: &Reading<AerCounters>) {
    match r {
        Reading::Value(c) => {
            let total = aer_totals(c);
            let text = count_text(total, "error");
            let non_zero = c.non_zero();
            let tip = if non_zero.is_empty() {
                "No error type has a non-zero count.".to_string()
            } else {
                non_zero.iter().map(|(n, v)| format!("{}: {v}", sanitize_inline(n, 24))).collect::<Vec<_>>().join("\n")
            };
            let color = if total > 0 { t.warn } else { t.text };
            ui.label(RichText::new(text).monospace().color(color)).on_hover_text(tip);
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("AER counter")));
        }
    }
}

fn aer_device_name(d: &AerDevice) -> String {
    let class = d.class_name.as_deref().unwrap_or("PCI function");
    match &d.driver {
        Reading::Value(drv) => format!("{} \u{b7} {}", sanitize_inline(class, 40), sanitize_inline(drv, 24)),
        Reading::Unavailable(_) => sanitize_inline(class, 40),
    }
}

fn aer_section(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    section_heading(ui, "PCIe errors (AER)");
    ui.add_space(theme::SPACE);
    match &b.snapshot.aer {
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("PCIe AER counter")));
            if !m.detail.is_empty() {
                caption(ui, sanitize_inline(&m.detail, 300));
            }
        }
        Reading::Value(s) => {
            if s.devices.is_empty() {
                state_label(
                    ui,
                    &describe_missing(
                        &Missing::not_present("no PCI function reports AER counters"),
                        &StateHints::thing("PCIe AER counter"),
                    ),
                );
            } else {
                egui::Grid::new("aer").num_columns(6).striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
                    for h in ["Function", "Device", "Correctable", "Non-fatal", "Fatal", "Last seen"] {
                        head_cell(ui, &t, h);
                    }
                    ui.end_row();
                    for d in &s.devices {
                        ui.label(RichText::new(sanitize_inline(&d.address, 16)).monospace());
                        // truncated: a long controller name must not push the card past the window edge
                        ui.scope(|ui| {
                            ui.set_max_width(160.0);
                            let name = aer_device_name(d);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(name.clone()).size(theme::SIZE_CAPTION).color(t.text_dim),
                                )
                                .truncate(),
                            )
                            .on_hover_text(name);
                        });
                        aer_counter_cell(ui, &t, &d.correctable);
                        aer_counter_cell(ui, &t, &d.nonfatal);
                        aer_counter_cell(ui, &t, &d.fatal);
                        last_seen_cell(ui, ctx, d.last_seen.as_ref(), &b.events);
                        ui.end_row();
                    }
                });
            }
            if s.devices_without_aer > 0 {
                caption(ui, format!("{} other PCI functions do not report AER.", s.devices_without_aer));
            }
        }
    }
}

fn mce_section(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    let mc: &MachineCheckInfo = &b.snapshot.machine_check;
    section_heading(ui, "Machine checks");
    ui.add_space(theme::SPACE);
    egui::Grid::new("mce").num_columns(2).striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
        let rows: [(&str, &Reading<u64>, &str); 6] = [
            ("Machine-check exceptions", &mc.counts.exceptions, "exception"),
            ("Corrected errors found by polling", &mc.counts.polls, "poll"),
            ("Threshold interrupts", &mc.counts.threshold_interrupts, "interrupt"),
            ("Deferred-error interrupts", &mc.counts.deferred_interrupts, "interrupt"),
            ("Thermal events", &mc.counts.thermal_events, "event"),
            ("Error banks", &mc.banks, "bank"),
        ];
        let all_missing = rows.iter().all(|r| r.1.is_unavailable()) && mc.check_interval_s.is_unavailable();
        for (name, r, noun) in rows.into_iter().take(if all_missing { 1 } else { 6 }) {
            let name = if all_missing { "Machine-check counters" } else { name };
            ui.label(name);
            if noun == "bank" {
                reading_label(ui, r, &StateHints::thing("machine-check bank count"), |v| count_text(*v, noun));
            } else {
                count_cell(ui, r, noun, &StateHints::thing("machine-check counter"));
            }
            ui.end_row();
        }
        if !all_missing {
            ui.label("Polling interval");
            reading_label(ui, &mc.check_interval_s, &StateHints::thing("machine-check polling interval"), |v| {
                crate::units::format_hms_short(*v)
            });
            ui.end_row();
        }
        ui.label("Last seen");
        last_seen_cell(ui, ctx, mc.last_seen.as_ref(), &b.events);
        ui.end_row();
        ui.label("Error-logging tools");
        let tool = |name: &str, found: bool| if found { format!("{name} found") } else { format!("{name} not found") };
        dim(
            ui,
            &t,
            format!(
                "{} \u{b7} {}",
                tool("rasdaemon", mc.tools.rasdaemon_installed),
                tool("mcelog", mc.tools.mcelog_installed)
            ),
        );
        ui.end_row();
    });
    if let Reading::Value(per_cpu) = &mc.counts.exceptions_per_cpu {
        let hot: Vec<String> = per_cpu.iter().filter(|(_, n)| *n > 0).map(|(c, n)| format!("CPU {c}: {n}")).collect();
        if !hot.is_empty() {
            caption(ui, format!("Exceptions per CPU \u{2014} {}", hot.join(", ")));
        }
    }
}

// ---------------------------------------------------------------------------------------------------
// findings and notes

fn novelty_text(n: Novelty) -> &'static str {
    match n {
        Novelty::Routine => "routine",
        Novelty::New => "new",
        Novelty::Repeated => "repeated",
        Novelty::NearIncident => "near an incident",
        Novelty::Unknown => "unknown novelty",
    }
}

fn findings(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    card(ui, &t, |ui| {
        section_heading(ui, "Findings");
        ui.add_space(theme::SPACE);
        if b.findings.is_empty() {
            ui.add(
                egui::Label::new(
                    "Nothing in this snapshot is worth flagging. That is not a certification: a counter at zero does \
                     not prove a component is healthy, and missing counters mean errors cannot be observed this way.",
                )
                .wrap(),
            );
        }
        for (i, f) in b.findings.iter().enumerate() {
            if i > 0 {
                ui.separator();
            }
            finding(ui, ctx, f);
        }
    });
}

pub(super) fn finding(ui: &mut Ui, ctx: &mut ViewCtx<'_>, f: &Finding) {
    let t = ctx.tokens();
    ui.horizontal_wrapped(|ui| {
        severity_dot(ui, f.severity);
        ui.label(RichText::new(sanitize_inline(&f.title, 140)).strong());
        confidence_chip(ui, f.confidence);
        caption(ui, novelty_text(f.novelty));
    });
    ui.add(egui::Label::new(sanitize_inline(&f.summary, 700)).wrap());
    for e in &f.evidence {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("Evidence: {}", sanitize_inline(&e.description, 300)))
                    .size(theme::SIZE_CAPTION)
                    .color(t.text_dim),
            );
            for o in &e.events {
                ctx.evidence_link(ui, "Open event", &EvidenceTarget::Event(o.clone()));
            }
        });
    }
    if !f.missing.is_empty() {
        let list: Vec<String> = f.missing.iter().map(|m| sanitize_inline(m, 160)).collect();
        ui.add(
            egui::Label::new(
                RichText::new(format!("Not known: {}", list.join("; "))).size(theme::SIZE_CAPTION).color(t.text_faint),
            )
            .wrap(),
        );
    }
    if !f.next_tests.is_empty() {
        let list: Vec<String> = f.next_tests.iter().map(|m| sanitize_inline(m, 160)).collect();
        ui.add(
            egui::Label::new(
                RichText::new(format!("Next: {}", list.join("; "))).size(theme::SIZE_CAPTION).color(t.text_dim),
            )
            .wrap(),
        );
    }
}

fn about(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    card(ui, &t, |ui| {
        section_heading(ui, "What was checked");
        ui.add_space(theme::SPACE);
        for line in b.snapshot.coverage() {
            dim(ui, &t, format!("\u{b7} {}", sanitize_inline(&line, 300)));
        }
        match &b.events {
            Reading::Value(n) => {
                dim(
                    ui,
                    &t,
                    format!(
                        "\u{b7} kernel log: {n} warning-or-worse kernel message(s) this boot used for last-seen times"
                    ),
                );
            }
            Reading::Unavailable(m) => {
                dim(
                    ui,
                    &t,
                    format!(
                        "\u{b7} kernel log: {} (last-seen times are unknown)",
                        sanitize_inline(&m.to_string(), 200)
                    ),
                );
            }
        }
        ui.add_space(theme::SPACE);
        ui.add(egui::Label::new(RichText::new(BOARD_DISCLAIMER).size(theme::SIZE_CAPTION).color(t.text_faint)).wrap());
    });
}

/// Sensor counts per kind of a bundle, for the tests.
#[cfg(test)]
pub(crate) fn sensor_count(b: &BoardBundle) -> usize {
    b.snapshot.hwmon.value().map_or(0, |h| h.chips.iter().map(|c| c.channels.len()).sum())
}
