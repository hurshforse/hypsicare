//! The Board view: grouped motherboard sensors with mapping-confidence chips, and the hardware error sources
//! (EDAC memory-controller counters, PCIe AER, machine checks) with last-seen times and evidence links
//! (UI_DESIGN section 5, "Board").
//!
//! The view owns no I/O. A [`BoardProvider`] (real or synthetic) is called from a job; the view draws the
//! answer with the shared data-state widgets, so a missing reading is never a zero. Findings come from
//! `hypsicare-health` and are phrased as evidence, never as a verdict.

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::history::Window;
use crate::services::jobs::{Async, AsyncStatus};
use crate::theme::{self, SeriesKind, Tokens};
use crate::units::{format_age_ms, format_utc_datetime};
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, YAxis};
use crate::widgets::{
    StateHints, caption, card_grid, chip, confidence_chip, count, describe_missing, loading, page_header, prose,
    reading_label, reading_value, sanitize_inline, section_heading, severity_dot, state_label, text_measure,
    text_width,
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
/// Fewer measured points than this show no course: no history line is drawn.
const SPARK_POINTS: usize = 5;
/// Nor is a line drawn that would be shorter than this: just after the start it is only a dot.
const SPARK_MIN_W: f32 = 8.0;
/// Gap between two columns of a sensor table.
const SENSOR_GAP: f32 = 18.0;

/// Names up to this many characters share their line with the reading in a stacked sensor.
const SHORT_NAME: usize = 14;
/// Room for the longest mapping chip and the history line beside each other.
const MAPPING_AND_SPARK: f32 = 380.0;

/// The narrowest card that holds each table. Below it the same values are stacked, none is dropped.
const EDAC_TABLE_MIN: f32 = 680.0;
const AER_TABLE_MIN: f32 = 860.0;
const MCE_TABLE_MIN: f32 = 520.0;
/// From this page width the cards sit in two columns: each then has about 800 points inside, which holds a
/// sensor table with the usual names.
const TWO_COLUMNS_MIN: f32 = 1640.0;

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
        let synthetic = self.provider.as_ref().is_some_and(|p| p.synthetic());
        let mut status = String::new();
        if synthetic {
            status.push_str("Synthetic demo data \u{b7} ");
        }
        match self.data.value() {
            Some(b) => status.push_str(&format!("read {}", format_age_ms(ctx.now_ms() - b.taken_ms))),
            None if self.data.is_loading() => status.push_str("reading\u{2026}"),
            None => status.push_str("not read"),
        }
        status.push_str(" \u{b7} motherboard sensors and hardware error counters");
        let mut refresh = false;
        page_header(ui, &t, "Board", &status, |ui| {
            refresh = ui
                .button("Refresh")
                .on_hover_text(format!("Reads again now. The page also reads every {REFRESH_SECS:.0} seconds."))
                .clicked();
        });
        self.reload_wanted |= refresh;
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

        // the header scrolls with the page, so a short window is not all header
        egui::ScrollArea::vertical().id_salt("board-page").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(theme::SPACE);
            self.header(ui, ctx);
            let Some(bundle) = self.data.value() else {
                if let Some(e) = self.data.error() {
                    let t = ctx.tokens();
                    card(ui, &t, |ui| {
                        state_label(ui, &describe_missing(e, &StateHints::thing("board sensors")));
                        small_prose(ui, t.text_faint, sentence(&sanitize_inline(&e.detail, 240)));
                        if ui.button("Try again").clicked() {
                            self.reload_wanted = true;
                        }
                    });
                } else {
                    loading(ui, "Reading the sensors and the error counters\u{2026}");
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

/// `text` with a capital at its start.
pub(super) fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// [`prose`] at caption size: the same count of characters to a line, so a narrower cap.
fn small_prose(ui: &mut Ui, color: egui::Color32, text: String) {
    let w = (text_measure(ui) * theme::SIZE_CAPTION / theme::SIZE_BODY).min(ui.available_width());
    ui.allocate_ui(vec2(w, 0.0), |ui| {
        ui.set_max_width(w);
        ui.add(egui::Label::new(RichText::new(text).size(theme::SIZE_CAPTION).color(color)).wrap());
    });
}

fn head_cell(ui: &mut Ui, t: &Tokens, text: &str) {
    let r = ui.label(RichText::new(text).size(theme::SIZE_CAPTION).strong().color(t.text_dim));
    if let Some(help) = head_help(text) {
        r.on_hover_text(help);
    }
}

/// Plain words for the column headings that use jargon.
fn head_help(head: &str) -> Option<&'static str> {
    Some(match head {
        "Limits" => "The lowest, highest and critical values the driver reports for the sensor",
        "Mapping" => "Whether the name comes from the chip's driver or is only a numbered input",
        "Corrected (CE)" => "Corrected errors: found and repaired by ECC",
        "Uncorrected (UE)" => "Uncorrected errors: could not be repaired",
        "Correctable" => "PCIe errors the link recovered from by itself",
        "Non-fatal" => "Uncorrected PCIe errors that left the link usable",
        "Fatal" => "Uncorrected PCIe errors that made the link unreliable",
        _ => return None,
    })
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
    // how sure a chip's label is stands in the tooltip: two colours for the same words would say nothing
    let color = match ch.mapping_confidence {
        Confidence::Verified | Confidence::Suspected => t.text_dim,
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

/// The history of a channel in the window on screen, when it has enough points to show a course.
fn history(ctx: &ViewCtx<'_>, ch: &SensorChannel) -> Option<Window> {
    let (from, to) = ctx.window();
    let w = ctx.services.histories.window_info(ch.metric.0.as_str(), from, to);
    let mut measured = w.points.iter().filter(|p| p.v.is_some()).map(|p| p.t);
    let (first, last) = (measured.next()?, measured.next_back()?);
    let long = (last - first) / (to - from).max(1) as f64 >= f64::from(SPARK_MIN_W / SPARK_W);
    (long && measured.count() + 2 >= SPARK_POINTS).then_some(w)
}

/// The values the height of a history line stands for: those of `points`, but never fewer than a change that
/// matters for the kind of sensor, so that noise does not look like a swing. A flat line runs in the middle.
fn spark_range(kind: SensorKind, points: &[GraphPoint]) -> (f64, f64) {
    let values = || points.iter().filter_map(|p| p.v).filter(|v| v.is_finite());
    let (lo, hi) = (values().fold(f64::INFINITY, f64::min), values().fold(f64::NEG_INFINITY, f64::max));
    if lo > hi {
        return (0.0, 1.0);
    }
    let middle = f64::midpoint(lo, hi);
    let least = match kind {
        SensorKind::Temperature => 5.0,
        SensorKind::Fan => 200.0,
        SensorKind::Voltage | SensorKind::Power | SensorKind::Current => (middle.abs() * 0.05).max(0.01),
    };
    let half = ((hi - lo) * 1.1).max(least) / 2.0;
    (middle - half, middle + half)
}

fn sparkline(ui: &mut Ui, ctx: &ViewCtx<'_>, ch: &SensorChannel, w: Window) {
    let id = ch.metric.0.as_str();
    let (from, to) = ctx.window();
    let interval_ms = u64::try_from(ctx.state.interval.as_millis()).unwrap_or(1000) as f64;
    let gap = w.gap_ms((interval_ms * 3.0).max(2500.0));
    let (lo, hi) = spark_range(ch.kind, &w.points);
    let series = [GraphSeries::new(
        ch.display_name.clone(),
        ctx.theme().series_color(series_kind(ch.kind)),
        ch.kind.unit(),
        w.points,
    )];
    ui.allocate_ui(vec2(SPARK_W, 26.0), |ui| {
        ui.set_max_width(SPARK_W);
        TimeGraph::new(("board-spark", id), "sensor history", &series, (from as f64, to as f64))
            .height(24.0)
            .axes(false)
            .interactive(false)
            .y_axis(YAxis::Fixed(lo, hi))
            .gap_threshold_ms(gap)
            .prefs(ctx.prefs())
            .show(ui);
    });
}

/// The sensors of one kind, each with the chip it belongs to.
type SensorGroup<'a> = (SensorKind, Vec<(&'a HwmonChip, &'a SensorChannel)>);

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
                    small_prose(ui, t.text_faint, sentence(&sanitize_inline(&m.detail, 240)));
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
    let groups: Vec<SensorGroup<'_>> = hw.grouped();
    let channels = || groups.iter().flat_map(|(_, rows)| rows.iter().map(|(_, ch)| *ch));
    let has_history = channels().any(|ch| ctx.services.histories.has(ch.metric.0.as_str()));
    let mut lines: Vec<Vec<Option<Window>>> =
        groups.iter().map(|(_, rows)| rows.iter().map(|(_, ch)| history(ctx, ch)).collect()).collect();
    // the same columns in every card, and tables or stacked entries for the whole page
    let mut columns = sensor_columns(ui, &groups, prefs, has_history);
    let table_width = columns.iter().map(|c| c.1).sum::<f32>() + SENSOR_GAP * (columns.len() - 1) as f32;
    let width = ui.available_width();
    let inside = |cards: usize| {
        let gaps = ui.spacing().item_spacing.x * (cards - 1) as f32;
        (width - gaps) / cards as f32 - 2.0 * theme::CARD_PADDING - 2.0
    };
    let pairs = width >= TWO_COLUMNS_MIN && groups.len() > 1;
    let beside = if pairs && (inside(2) >= table_width || inside(1) < table_width) { 2 } else { 1 };
    let spare = inside(beside) - table_width;
    let table = spare >= 0.0;
    // what is left over goes to all columns alike, so that a table fills its card
    let share = spare.max(0.0) / columns.len() as f32;
    columns.iter_mut().for_each(|c| c.1 += share);
    for (nth, pair) in groups.chunks(beside).enumerate() {
        card_grid(ui, pair.len(), 1.0, beside, |ui, i| {
            let (kind, rows) = &pair[i];
            let lines = &mut lines[nth * beside + i];
            // the columns of a grid justify their content, which would stretch the rows of a table
            ui.vertical(|ui| {
                crate::widgets::card(ui, &t, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        section_heading(ui, kind.heading());
                        caption(ui, count(rows.len(), "reading", "readings"));
                    });
                    ui.add_space(theme::SPACE);
                    if table {
                        sensor_table(ui, ctx, (*kind, rows), &columns, lines, prefs);
                    } else {
                        card_grid(ui, rows.len(), 270.0, 3, |ui, i| {
                            let (chip_info, ch) = &rows[i];
                            sensor_block(ui, ctx, chip_info, ch, lines[i].take(), prefs);
                        });
                    }
                });
            });
        });
        ui.add_space(theme::SPACE * 2.0);
    }
}

/// The sensors of one kind as a table with the page's `columns` (heading and width).
fn sensor_table(
    ui: &mut Ui,
    ctx: &ViewCtx<'_>,
    (kind, rows): (SensorKind, &[(&HwmonChip, &SensorChannel)]),
    columns: &[(&'static str, f32)],
    lines: &mut [Option<Window>],
    prefs: crate::units::UnitPrefs,
) {
    let t = ctx.tokens();
    let has_history = columns.iter().any(|c| c.0 == HISTORY);
    egui::Grid::new(("board-sensors", kind.heading()))
        .num_columns(columns.len())
        .striped(true)
        .min_col_width(0.0)
        .spacing([SENSOR_GAP, 6.0])
        .show(ui, |ui| {
            // a cell keeps its line: wrapped in a narrow column it would grow very tall
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            for (head, width) in columns {
                ui.horizontal(|ui| {
                    ui.set_min_width(*width);
                    head_cell(ui, &t, head);
                });
            }
            ui.end_row();
            for ((chip_info, ch), line) in rows.iter().zip(lines) {
                ui.horizontal(|ui| {
                    sensor_name(ui, ch, false);
                    sensor_source(ui, &t, chip_info);
                });
                ui.horizontal(|ui| sensor_reading(ui, &t, ch, prefs));
                sensor_limits(ui, &t, ch, prefs);
                if has_history {
                    history_cell(ui, ctx, ch, line.take());
                }
                // the chip has the height of a line of its own, whether a second line follows or not
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.horizontal(|ui| mapping_chip(ui, &t, ch));
                    rail_guess(ui, ch);
                });
                ui.end_row();
            }
        });
}

/// The history line of a sensor, or a dash where the program keeps none.
fn history_cell(ui: &mut Ui, ctx: &ViewCtx<'_>, ch: &SensorChannel, line: Option<Window>) {
    match line {
        Some(w) => sparkline(ui, ctx, ch, w),
        None => {
            let why = if ctx.services.histories.has(ch.metric.0.as_str()) {
                "Too short a history for this time range"
            } else {
                "The program keeps no history of this sensor"
            };
            caption(ui, "\u{2014}").on_hover_text(why);
        }
    }
}

/// Heading of the column with the history lines.
const HISTORY: &str = "History";

/// The columns of the sensor tables with the width of their widest cell in any of `groups`, each text measured at
/// the size it is drawn at. It errs a little on the large side.
fn sensor_columns(
    ui: &Ui,
    groups: &[SensorGroup<'_>],
    prefs: crate::units::UnitPrefs,
    has_history: bool,
) -> Vec<(&'static str, f32)> {
    let measure = |text: &str, font: egui::FontId| {
        ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font, egui::Color32::PLACEHOLDER).size().x)
    };
    let body = |text: &str| text_width(ui, text, &egui::TextStyle::Body);
    let small = |text: &str| measure(text, egui::FontId::proportional(theme::SIZE_CAPTION));
    // a chip is its text a little over caption size, with a margin and a stroke
    let chip_w = |text: &str| measure(text, egui::FontId::proportional(theme::SIZE_CAPTION + 0.5)) + 18.0;
    let gap = ui.spacing().item_spacing.x;
    // a value in the monospace face (a fixed stand-in, so the layout does not move with the reading), or a state
    // glyph and the longest state words
    let value = measure("00000.0 MHz", egui::FontId::monospace(theme::SIZE_BODY));
    let state = body("needs permission") + theme::SIZE_BODY + gap;
    let mut columns = ["Sensor", "Reading", "Limits", HISTORY, "Mapping"].map(|head| (head, small(head)));
    for (chip_info, ch) in groups.iter().flat_map(|(_, rows)| rows) {
        let source = format!("{} \u{b7} {}", sanitize_inline(&chip_info.name, 24), sanitize_inline(&chip_info.bus, 12));
        let alarm = if ch.alarm.value() == Some(&true) { chip_w("driver alarm") + gap } else { 0.0 };
        let limits = limits_text(ch, prefs).unwrap_or_else(|| NO_LIMITS.to_string());
        let rail = if ch.rail_guess.is_some() { small("closest nominal rail: 12.0 V (guess)") } else { 0.0 };
        let row = [
            body(&sanitize_inline(&ch.display_name, 30)) + gap + small(&source),
            if ch.value.is_unavailable() { state } else { value } + alarm,
            small(&limits),
            SPARK_W,
            chip_w(mapping_chip_text(ch.mapping_confidence)).max(rail),
        ];
        for (c, w) in columns.iter_mut().zip(row) {
            c.1 = c.1.max(w);
        }
    }
    columns.into_iter().filter(|c| has_history || c.0 != HISTORY).collect()
}

fn sensor_name(ui: &mut Ui, ch: &SensorChannel, strong: bool) {
    let name = RichText::new(sanitize_inline(&ch.display_name, 30));
    ui.label(if strong { name.strong() } else { name }).on_hover_text(sanitize_inline(&ch.display_name, 80));
}

fn sensor_source(ui: &mut Ui, t: &Tokens, chip_info: &HwmonChip) {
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
        Reading::Value(d) => format!("Driver chip and bus. Driver: {}", sanitize_inline(d, 40)),
        Reading::Unavailable(_) => "Driver chip and bus. Driver unknown".to_string(),
    });
}

fn sensor_reading(ui: &mut Ui, t: &Tokens, ch: &SensorChannel, prefs: crate::units::UnitPrefs) {
    let hints = StateHints { thing: Some("this sensor"), source: Some(&ch.source), ..StateHints::default() };
    reading_value(ui, &ch.value, ch.kind.unit(), prefs, &hints);
    if ch.alarm.value() == Some(&true) {
        chip(ui, "driver alarm", t.warn, false)
            .on_hover_text("The driver raised this channel's alarm flag (a limit was crossed).");
    }
}

/// Said where the driver gives no limits.
const NO_LIMITS: &str = "no limits reported";

fn sensor_limits(ui: &mut Ui, t: &Tokens, ch: &SensorChannel, prefs: crate::units::UnitPrefs) {
    match limits_text(ch, prefs) {
        Some(text) => dim(ui, t, text),
        None => {
            caption(ui, NO_LIMITS);
        }
    };
}

/// The standard supply voltage a reading is closest to, which is only a guess.
fn rail_guess(ui: &mut Ui, ch: &SensorChannel) {
    if let Some(g) = &ch.rail_guess {
        caption(ui, format!("closest nominal rail: {:.1} V (guess)", g.nominal_volts)).on_hover_text(&g.note);
    }
}

/// One sensor stacked, for a card too narrow for the table.
fn sensor_block(
    ui: &mut Ui,
    ctx: &ViewCtx<'_>,
    chip_info: &HwmonChip,
    ch: &SensorChannel,
    line: Option<Window>,
    prefs: crate::units::UnitPrefs,
) {
    let t = ctx.tokens();
    ui.separator();
    ui.spacing_mut().item_spacing.y = 2.0;
    // in a wrapping row a chip moves to the next line whole; breaking its text would make a column of letters
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
    // a chip is a frame and a wrapping row does not move a frame down: give long names a line of their own
    if ch.display_name.chars().count() <= SHORT_NAME {
        ui.horizontal_wrapped(|ui| {
            sensor_name(ui, ch, true);
            sensor_reading(ui, &t, ch, prefs);
        });
    } else {
        let full = sanitize_inline(&ch.display_name, 80);
        ui.add(egui::Label::new(RichText::new(full.clone()).strong()).truncate()).on_hover_text(full);
        ui.horizontal_wrapped(|ui| sensor_reading(ui, &t, ch, prefs));
    }
    ui.horizontal_wrapped(|ui| {
        sensor_source(ui, &t, chip_info);
        sensor_limits(ui, &t, ch, prefs);
    });
    let beside = ui.available_width() >= MAPPING_AND_SPARK;
    let mut line = line;
    ui.horizontal_wrapped(|ui| {
        mapping_chip(ui, &t, ch);
        rail_guess(ui, ch);
        if beside && let Some(w) = line.take() {
            sparkline(ui, ctx, ch, w);
        }
    });
    if let Some(w) = line {
        sparkline(ui, ctx, ch, w);
    }
    ui.add_space(theme::SPACE);
}

// ---------------------------------------------------------------------------------------------------
// hardware error sources

fn error_sources(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    section_heading(ui, "Hardware error sources");
    caption(ui, "Error counters the hardware and the kernel keep.");
    ui.add_space(theme::SPACE);
    let beside = if ui.available_width() >= TWO_COLUMNS_MIN { 2 } else { 1 };
    for nth in (0..2).step_by(beside) {
        card_grid(ui, beside, 1.0, beside, |ui, i| {
            // the columns of a grid justify their content, which would stretch the rows of a table
            ui.vertical(|ui| {
                crate::widgets::card(ui, &t, |ui| match nth + i {
                    0 => edac_section(ui, ctx, b),
                    _ => mce_section(ui, ctx, b),
                });
            });
        });
        ui.add_space(theme::SPACE * 2.0);
    }
    card(ui, &t, |ui| aer_section(ui, ctx, b));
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

/// An error counter: a quiet zero, or the count in words in the colour of a warning.
fn count_cell(ui: &mut Ui, r: &Reading<u64>, one: &str, many: &str, hints: &StateHints<'_>) {
    match r {
        Reading::Value(n) => error_count(ui, *n, one, many),
        Reading::Unavailable(m) => state_label(ui, &describe_missing(m, hints)),
    };
}

fn error_count(ui: &mut Ui, n: u64, one: &str, many: &str) -> egui::Response {
    let t = theme::current(ui.ctx()).tokens;
    let (text, color) = if n == 0 { ("0".to_string(), t.text_dim) } else { (count(n, one, many), t.warn) };
    ui.label(RichText::new(text).monospace().color(color))
}

fn edac_section(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    section_heading(ui, "Memory controller errors (EDAC)");
    caption(ui, "EDAC is the Linux driver that counts memory errors, mostly on ECC memory.");
    ui.add_space(theme::SPACE);
    match &b.snapshot.edac {
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("EDAC memory controller")));
            if !m.detail.is_empty() {
                small_prose(ui, t.text_faint, sentence(&sanitize_inline(&m.detail, 400)));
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

/// What is known about a part, in quiet words, or the state of the reading.
fn fact<T>(ui: &mut Ui, r: &Reading<T>, thing: &str, text: impl FnOnce(&T) -> String) {
    let t = theme::current(ui.ctx()).tokens;
    match r {
        Reading::Value(v) => dim(ui, &t, text(v)),
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing(thing)));
        }
    }
}

fn mib_text(mib: u64) -> String {
    crate::units::format_bytes(mib as f64 * 1024.0 * 1024.0)
}

fn edac_controller(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle, c: &EdacController) {
    let t = ctx.tokens();
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(sanitize_inline(&c.name, 20)).strong());
        fact(ui, &c.mc_name, "controller name", |s| sanitize_inline(s, 60));
        fact(ui, &c.size_mb, "controller memory size", |v| mib_text(*v));
        fact(ui, &c.seconds_since_reset, "controller uptime", |v| {
            format!("counting for {}", crate::units::format_hms_short(*v))
        });
    });
    let ce = StateHints::thing("corrected error count");
    let ue = StateHints::thing("uncorrected error count");
    let dimm_size = |ui: &mut Ui, size: &Reading<u64>, kind: &Reading<String>| {
        fact(ui, size, "DIMM size", |v| mib_text(*v));
        fact(ui, kind, "memory type", |s| sanitize_inline(s, 12));
    };
    let dimm_label = |ui: &mut Ui, label: &Reading<String>| {
        fact(ui, label, "DIMM label", |s| sanitize_inline(s, 48));
    };
    if ui.available_width() >= EDAC_TABLE_MIN {
        egui::Grid::new(("edac", c.index)).num_columns(4).striped(true).spacing([SENSOR_GAP, 8.0]).show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            for h in ["Counter", "Corrected (CE)", "Uncorrected (UE)", "Last seen"] {
                head_cell(ui, &t, h);
            }
            ui.end_row();
            ui.label("Controller total");
            count_cell(ui, &c.ce_count, "error", "errors", &ce);
            count_cell(ui, &c.ue_count, "error", "errors", &ue);
            ui.vertical(|ui| {
                for (kind, seen) in [("CE", &c.last_ce_seen), ("UE", &c.last_ue_seen)] {
                    ui.horizontal_top(|ui| {
                        dim(ui, &t, kind);
                        last_seen_cell(ui, ctx, seen.as_ref(), &b.events);
                    });
                }
            });
            ui.end_row();
            for d in &c.dimms {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.horizontal(|ui| {
                        ui.label(sanitize_inline(&d.name, 24));
                        dimm_size(ui, &d.size_mb, &d.mem_type);
                    });
                    dimm_label(ui, &d.label);
                });
                count_cell(ui, &d.ce_count, "error", "errors", &ce);
                count_cell(ui, &d.ue_count, "error", "errors", &ue);
                ui.end_row();
            }
        });
    } else {
        let counts = |ui: &mut Ui, c_count: &Reading<u64>, u_count: &Reading<u64>| {
            ui.horizontal_wrapped(|ui| {
                head_cell(ui, &t, "Corrected (CE)");
                count_cell(ui, c_count, "error", "errors", &ce);
            });
            ui.horizontal_wrapped(|ui| {
                head_cell(ui, &t, "Uncorrected (UE)");
                count_cell(ui, u_count, "error", "errors", &ue);
            });
        };
        ui.separator();
        ui.label("Controller total");
        counts(ui, &c.ce_count, &c.ue_count);
        dim(ui, &t, "Last seen, corrected");
        last_seen_cell(ui, ctx, c.last_ce_seen.as_ref(), &b.events);
        dim(ui, &t, "Last seen, uncorrected");
        last_seen_cell(ui, ctx, c.last_ue_seen.as_ref(), &b.events);
        for d in &c.dimms {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label(sanitize_inline(&d.name, 24));
                dimm_label(ui, &d.label);
                dimm_size(ui, &d.size_mb, &d.mem_type);
            });
            counts(ui, &d.ce_count, &d.ue_count);
        }
    }
    ui.add_space(theme::SPACE);
}

fn aer_counter_cell(ui: &mut Ui, r: &Reading<AerCounters>) {
    match r {
        Reading::Value(c) => {
            let non_zero = c.non_zero();
            let tip = if non_zero.is_empty() {
                "No error type has a non-zero count.".to_string()
            } else {
                non_zero.iter().map(|(n, v)| format!("{}: {v}", sanitize_inline(n, 24))).collect::<Vec<_>>().join("\n")
            };
            error_count(ui, c.effective_total(), "error", "errors").on_hover_text(tip);
        }
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("AER counter")));
        }
    }
}

/// The three error counters of a function.
fn aer_counters(d: &AerDevice) -> [&Reading<AerCounters>; 3] {
    [&d.correctable, &d.nonfatal, &d.fatal]
}

/// Whether a function has counted an error.
fn aer_counted(d: &AerDevice) -> bool {
    aer_counters(d).into_iter().any(|r| r.value().is_some_and(|c| c.effective_total() > 0))
}

/// Whether a function certainly has nothing to show: all its counters were read and are zero, and no error of it
/// is known from the kernel log (which may not have been readable).
fn aer_quiet(d: &AerDevice) -> bool {
    aer_counters(d).into_iter().all(Reading::is_value) && !aer_counted(d) && d.last_seen.is_none()
}

fn aer_device_name(d: &AerDevice) -> String {
    let class = d.class_name.as_deref().unwrap_or("PCI function");
    match &d.driver {
        Reading::Value(drv) => format!("{} \u{b7} {}", sanitize_inline(class, 40), sanitize_inline(drv, 24)),
        Reading::Unavailable(_) => sanitize_inline(class, 40),
    }
}

fn aer_name_label(ui: &mut Ui, t: &Tokens, d: &AerDevice) {
    let name = aer_device_name(d);
    ui.add(egui::Label::new(RichText::new(name.clone()).size(theme::SIZE_CAPTION).color(t.text_dim)).truncate())
        .on_hover_text(name);
}

fn aer_section(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    section_heading(ui, "PCIe errors (AER)");
    caption(ui, "AER is how PCIe devices report link errors.");
    ui.add_space(theme::SPACE);
    match &b.snapshot.aer {
        Reading::Unavailable(m) => {
            state_label(ui, &describe_missing(m, &StateHints::thing("PCIe AER counter")));
            if !m.detail.is_empty() {
                small_prose(ui, t.text_faint, sentence(&sanitize_inline(&m.detail, 300)));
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
                // what has counted something comes first; all the zeros are folded away below it
                let (quiet, mut shown): (Vec<&AerDevice>, Vec<&AerDevice>) =
                    s.devices.iter().partition(|d| aer_quiet(d));
                shown.sort_by_key(|d| !aer_counted(d));
                aer_functions(ui, ctx, b, &shown);
                if !quiet.is_empty() {
                    aer_without_errors(ui, &t, &quiet, b.events.is_value());
                }
            }
            if s.devices_without_aer > 0 {
                caption(
                    ui,
                    count(s.devices_without_aer, "other PCI function does", "other PCI functions do")
                        + " not report AER.",
                );
            }
        }
    }
}

/// The functions that counted an error or could not be read.
fn aer_functions(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle, functions: &[&AerDevice]) {
    let t = ctx.tokens();
    if functions.is_empty() {
        ui.label("No PCIe function has counted an error.");
    } else if ui.available_width() >= AER_TABLE_MIN {
        egui::Grid::new("aer").num_columns(6).striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            for h in ["Function", "Device", "Correctable", "Non-fatal", "Fatal", "Last seen"] {
                head_cell(ui, &t, h);
            }
            ui.end_row();
            for d in functions {
                ui.label(RichText::new(sanitize_inline(&d.address, 16)).monospace());
                // truncated: a long controller name must not push the card past the window edge
                ui.scope(|ui| {
                    ui.set_max_width(260.0);
                    aer_name_label(ui, &t, d);
                });
                aer_counter_cell(ui, &d.correctable);
                aer_counter_cell(ui, &d.nonfatal);
                aer_counter_cell(ui, &d.fatal);
                last_seen_cell(ui, ctx, d.last_seen.as_ref(), &b.events);
                ui.end_row();
            }
        });
    } else {
        for d in functions {
            ui.separator();
            ui.label(RichText::new(sanitize_inline(&d.address, 16)).monospace());
            aer_name_label(ui, &t, d);
            for (head, counter) in [("Correctable", &d.correctable), ("Non-fatal", &d.nonfatal), ("Fatal", &d.fatal)] {
                ui.horizontal_wrapped(|ui| {
                    head_cell(ui, &t, head);
                    aer_counter_cell(ui, counter);
                });
            }
            head_cell(ui, &t, "Last seen");
            last_seen_cell(ui, ctx, d.last_seen.as_ref(), &b.events);
        }
    }
}

/// The functions whose counters are all zero: a closed section that only names them. `log_read`: the kernel log
/// could be searched for errors of them.
fn aer_without_errors(ui: &mut Ui, t: &Tokens, functions: &[&AerDevice], log_read: bool) {
    let title = count(functions.len(), "function", "functions") + " without errors";
    egui::CollapsingHeader::new(RichText::new(title).color(t.text)).id_salt("aer-quiet").show(ui, |ui| {
        caption(
            ui,
            if log_read {
                "All three counters of these read 0, and the kernel log names none of them."
            } else {
                "All three counters of these read 0. The kernel log could not be read."
            },
        );
        card_grid(ui, functions.len(), 300.0, 3, |ui, i| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(sanitize_inline(&functions[i].address, 16)).monospace());
                aer_name_label(ui, t, functions[i]);
            });
        });
    });
}

fn mce_section(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    let mc: &MachineCheckInfo = &b.snapshot.machine_check;
    section_heading(ui, "Machine checks");
    caption(ui, "Hardware faults the processor reports to the kernel.");
    ui.add_space(theme::SPACE);
    let table = ui.available_width() >= MCE_TABLE_MIN;
    let rows: [(&str, &Reading<u64>, &str, &str); 6] = [
        ("Machine-check exceptions", &mc.counts.exceptions, "exception", "exceptions"),
        ("Polls for corrected errors", &mc.counts.polls, "poll", "polls"),
        ("Threshold interrupts", &mc.counts.threshold_interrupts, "interrupt", "interrupts"),
        ("Deferred-error interrupts", &mc.counts.deferred_interrupts, "interrupt", "interrupts"),
        ("Thermal events", &mc.counts.thermal_events, "event", "events"),
        ("Error banks", &mc.banks, "bank", "banks"),
    ];
    let all_missing = rows.iter().all(|r| r.1.is_unavailable()) && mc.check_interval_s.is_unavailable();
    let mut body = |ui: &mut Ui| {
        // one label and its value: two cells of the table, or two lines
        let end = |ui: &mut Ui| {
            if table {
                ui.end_row();
            } else {
                ui.add_space(theme::SPACE * 2.0);
            }
        };
        let name_of = |ui: &mut Ui, name: &str| {
            if table {
                ui.label(name);
            } else {
                dim(ui, &t, name);
            }
        };
        for (name, r, one, many) in rows.into_iter().take(if all_missing { 1 } else { 6 }) {
            name_of(ui, if all_missing { "Machine-check counters" } else { name });
            // the kernel looks for errors at fixed times, and the banks are what it looks at: neither counts errors
            if matches!(one, "bank" | "poll") {
                reading_label(ui, r, &StateHints::thing("machine-check count"), |v| count(*v, one, many));
            } else {
                count_cell(ui, r, one, many, &StateHints::thing("machine-check counter"));
            }
            end(ui);
        }
        if !all_missing {
            name_of(ui, "Polling interval");
            reading_label(ui, &mc.check_interval_s, &StateHints::thing("machine-check polling interval"), |v| {
                crate::units::format_hms_short(*v)
            });
            end(ui);
        }
        name_of(ui, "Last seen");
        last_seen_cell(ui, ctx, mc.last_seen.as_ref(), &b.events);
        end(ui);
        name_of(ui, "Error-logging tools");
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
        end(ui);
    };
    if table {
        egui::Grid::new("mce").num_columns(2).striped(true).spacing([18.0, 4.0]).show(ui, body);
    } else {
        ui.scope(|ui| {
            // a value stands close under the label it belongs to
            ui.spacing_mut().item_spacing.y = 2.0;
            body(ui);
        });
    }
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
            prose(
                ui,
                "Nothing in this snapshot is worth flagging. That is not a certification: a counter at zero does \
                 not prove a component is healthy, and missing counters mean errors cannot be observed this way.",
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
    ui.horizontal_top(|ui| {
        severity_dot(ui, f.severity);
        ui.add(egui::Label::new(RichText::new(sanitize_inline(&f.title, 140)).strong()).wrap());
    });
    // chips and links on their own row: after a long sentence they would be squeezed into a letter column
    ui.horizontal_wrapped(|ui| {
        confidence_chip(ui, f.confidence);
        caption(ui, novelty_text(f.novelty));
    });
    prose(ui, sanitize_inline(&f.summary, 700));
    for e in &f.evidence {
        small_prose(ui, t.text_dim, format!("Evidence: {}", sanitize_inline(&e.description, 300)));
        if !e.events.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for o in &e.events {
                    ctx.evidence_link(ui, "Open event", &EvidenceTarget::Event(o.clone()));
                }
            });
        }
    }
    for m in &f.missing {
        small_prose(ui, t.text_faint, format!("Not known: {}", sanitize_inline(m, 160)));
    }
    for next in &f.next_tests {
        small_prose(ui, t.text_dim, format!("Next: {}", sanitize_inline(next, 160)));
    }
}

fn about(ui: &mut Ui, ctx: &mut ViewCtx<'_>, b: &BoardBundle) {
    let t = ctx.tokens();
    card(ui, &t, |ui| {
        section_heading(ui, "What was checked");
        ui.add_space(theme::SPACE);
        let kernel_log = match &b.events {
            Reading::Value(n) => {
                let messages = count(*n, "message", "messages");
                format!("Kernel log: {messages} of level warning or worse in this boot, searched for last-seen times")
            }
            Reading::Unavailable(m) => {
                format!("Kernel log: {} (last-seen times are unknown)", sanitize_inline(&m.to_string(), 200))
            }
        };
        for line in b.snapshot.coverage().iter().map(|l| sentence(&sanitize_inline(l, 300))).chain([kernel_log]) {
            small_prose(ui, t.text_dim, format!("\u{b7} {line}"));
        }
        ui.add_space(theme::SPACE);
        small_prose(ui, t.text_faint, BOARD_DISCLAIMER.to_string());
    });
}

/// Sensor counts per kind of a bundle, for the tests.
#[cfg(test)]
pub(crate) fn sensor_count(b: &BoardBundle) -> usize {
    b.snapshot.hwmon.value().map_or(0, |h| h.chips.iter().map(|c| c.channels.len()).sum())
}
