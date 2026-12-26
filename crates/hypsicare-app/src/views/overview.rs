//! The Overview: six live cards, the expandable detail graph, top processes, recent notable events and
//! the first-run capability summary (UI_DESIGN sections 5 and 6).

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::history::Histories;
use crate::services::history::{COARSE_MS, RAW_CAPACITY};
use crate::services::jobs::Async;
use crate::services::long_range::LongState;
use crate::services::recorder::RecorderStatus;
use crate::services::source::{Capability, TopProcess};
use crate::services::{SamplerState, Services};
use crate::state::AppAction;
use crate::state::{INTERVAL_PRESETS_MS, interval_name};
use crate::theme::{self, SeriesKind, Theme, adjust_lightness, from_hsl, to_hsl};
use crate::units::{UnitPrefs, format_bytes, format_utc_clock};
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, XLabels, YAxis};
use crate::widgets::metric_card::{MetricCard, Secondary};
use crate::widgets::{
    DataState, StateHints, caption, card_grid, columns_for, describe_missing, glyph, page_header, prose, reading_value,
    sanitize_inline, section_heading, severity_dot, state_label,
};
use egui::{Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui};
use hypsicare_core::{Event, Missing, Reading, Stats, Unit};
use std::collections::HashMap;

/// The six cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CardKind {
    /// Processor.
    Cpu,
    /// Graphics processor.
    Gpu,
    /// System memory.
    Memory,
    /// Video memory.
    Vram,
    /// Block devices.
    Disk,
    /// Network interfaces.
    Network,
}

impl CardKind {
    /// Grid order: three per row.
    pub const ALL: [CardKind; 6] = [Self::Cpu, Self::Gpu, Self::Memory, Self::Vram, Self::Disk, Self::Network];

    /// Card title.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Cpu => "CPU",
            Self::Gpu => "GPU",
            Self::Memory => "Memory",
            Self::Vram => "VRAM",
            Self::Disk => "Disk",
            Self::Network => "Network",
        }
    }

    fn series_kind(self) -> SeriesKind {
        match self {
            Self::Cpu => SeriesKind::Cpu,
            Self::Gpu => SeriesKind::Gpu,
            Self::Memory => SeriesKind::Ram,
            Self::Vram => SeriesKind::Vram,
            Self::Disk => SeriesKind::Disk,
            Self::Network => SeriesKind::Network,
        }
    }
}

/// What a graph or a card draws for one metric over a window.
struct GraphData {
    points: Vec<GraphPoint>,
    /// Distance between two points that still counts as continuous.
    gap_ms: f64,
    stats: Option<Stats>,
}

/// `true` when `[from, to]` is a window the in-memory histories cannot serve: it is longer than the raw
/// samples reach (one-minute averages only) and starts before anything this process sampled. Such a window
/// is read from the active recording (see [`crate::services::long_range`]). A short window on a young
/// process is not long: it is simply shown as far back as data exists.
fn is_long_range(services: &Services, interval: std::time::Duration, from: i64, to: i64) -> bool {
    let interval_ms = i64::try_from(interval.as_millis()).unwrap_or(1000).max(1);
    let raw_span = RAW_CAPACITY as i64 * interval_ms;
    to - from > raw_span && services.histories.earliest_ms().is_some_and(|e| e > from + 2 * COARSE_MS)
}

/// The points and statistics of `metric` over `[from, to]`. In-memory data is used where it exists; for a
/// `long` window the part before the histories begin is spliced in from the recording once it answered
/// (the recording's statistics then cover the whole window). A recording that started after the histories
/// did adds nothing, and the in-memory window is shown as it is.
fn graph_data(services: &mut Services, metric: &str, from: i64, to: i64, long: bool, gap_ms: f64) -> GraphData {
    let w = services.histories.window_info(metric, from, to);
    let mem =
        GraphData { gap_ms: w.gap_ms(gap_ms), stats: services.histories.stats(metric, from, to), points: w.points };
    if !long {
        return mem;
    }
    let cut = services.histories.earliest_ms().map_or(f64::MAX, |e| e as f64);
    let LongState::Ready(rec) = services.long.get(&services.source, &services.slow_jobs, metric, from, to) else {
        return mem;
    };
    let older: Vec<GraphPoint> = rec.points.iter().filter(|p| p.t < cut).copied().collect();
    let (rec_gap, rec_stats) = (rec.gap_ms(), rec.stats.clone());
    if older.iter().all(|p| p.v.is_none()) {
        return mem;
    }
    services.long.note_used();
    let mut points = older;
    points.extend(mem.points);
    GraphData { points, gap_ms: mem.gap_ms.max(rec_gap), stats: rec_stats.or(mem.stats) }
}

/// The one line above the cards when the range reaches back further than the in-memory history.
fn long_range_note(ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
    let (from, to) = ctx.window();
    if !is_long_range(ctx.services, ctx.state.interval, from, to) {
        return;
    }
    let since = ctx.services.histories.earliest_ms().map_or_else(String::new, |e| {
        format!(
            " The graphs reach back to {} UTC ({}).",
            format_utc_clock(e),
            crate::units::format_age_ms(ctx.services.now_ms() - e)
        )
    });
    let sum = ctx.services.long.summary().clone();
    let recording = matches!(ctx.services.recorder.status(), RecorderStatus::Recording { .. });
    ui.horizontal_wrapped(|ui| {
        if let Some(m) = sum.failed.as_ref().filter(|_| !sum.ready) {
            state_label(ui, &describe_missing(m, &StateHints::thing("recording")));
            caption(ui, format!("The earlier part of this range could not be read from the recording.{since}"));
        } else if sum.no_recording && recording {
            // the recorder says it records, but no recording of this data folder is running: do not offer to
            // start what is already started
            caption(
                ui,
                format!(
                    "The recorder reports a recording, but none that runs under this data folder can be read from here, so the time before Hypsicare started cannot be shown.{since}"
                ),
            );
        } else if sum.no_recording {
            caption(
                ui,
                format!("This range reaches back before Hypsicare started and no recording is running, so earlier data does not exist.{since}"),
            );
            if ui.button("Start recording").clicked() {
                ctx.request(AppAction::StartRecording);
            }
        } else if sum.loading && !sum.ready {
            caption(ui, format!("Reading the earlier part of this range from the recording\u{2026}{since}"));
        } else if sum.used {
            let lacking = if sum.failed.is_some() { " Some metrics are not in the recording; those show only what was sampled since start." } else { "" };
            caption(ui, format!("The part of this range before Hypsicare started is read from the recording (averages per bucket).{lacking}"));
        } else if sum.ready {
            caption(
                ui,
                format!("The recording that is running started after Hypsicare did, so it adds nothing older.{since}"),
            );
        }
    });
}

/// Everything a card needs, computed from the histories.
struct CardData {
    primary: Reading<f64>,
    unit: Unit,
    /// The metric whose history is the sparkline and the `min / avg / max`.
    spark_metric: Option<String>,
    y: YAxis,
    /// What the big number is, where the title alone does not say it.
    caption: &'static str,
    secondaries: Vec<Secondary>,
}

/// The least width of a card before the grid uses fewer columns.
const CARD_MIN_WIDTH: f32 = 260.0;
/// From this width the six cards sit in one row.
const SIX_ACROSS_WIDTH: f32 = 1800.0;
/// Under this width the two lists below the cards are stacked.
const LISTS_SIDE_BY_SIDE: f32 = 900.0;

/// The space between cards, sideways and downwards.
const CARD_GAP: f32 = 12.0;
/// Under this width of the events card a message has its own line under the time and the links.
const EVENT_ONE_LINE_WIDTH: f32 = 470.0;

/// What a card needs besides its secondary rows, and one secondary row, in points: a row of cards is as tall
/// as the tallest of them (see [`card_height`]).
const CARD_BASE_HEIGHT: f32 = 146.0;
const CARD_ROW_HEIGHT: f32 = 24.0;

/// The inner height the content of a card with `secondaries` rows needs.
fn card_height(secondaries: usize) -> f32 {
    CARD_BASE_HEIGHT + CARD_ROW_HEIGHT * secondaries as f32
}

/// How many cards go side by side in `width` points: 1, 2, 3 or all 6, so that no card is left alone.
fn card_columns(width: f32) -> usize {
    if width >= SIX_ACROSS_WIDTH {
        return 6;
    }
    columns_for(width, CARD_MIN_WIDTH, 3)
}

const CPU_TEMP: [&str; 4] =
    ["cpu.package.0.temp", "cpu.package.0.tctl", "hwmon.k10temp.tctl", "hwmon.coretemp.package_id_0"];

fn busiest_disk(h: &Histories) -> Option<String> {
    let ids = h.ids_matching("disk.", ".util");
    ids.iter()
        .filter_map(|id| h.latest(id).into_value().map(|v| (id.clone(), v)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(id, _)| id.trim_end_matches(".util").to_string())
        .or_else(|| ids.first().map(|id| id.trim_end_matches(".util").to_string()))
}

fn active_interface(h: &Histories) -> Option<String> {
    let ids: Vec<String> = h
        .ids_matching("net.", ".rx_bps")
        .into_iter()
        .map(|i| i.trim_start_matches("net.").trim_end_matches(".rx_bps").to_string())
        .filter(|i| i != "lo")
        .collect();
    ids.iter()
        .find(|i| h.latest(&format!("net.{i}.carrier")).value().is_some_and(|v| *v >= 0.5))
        .or_else(|| ids.first())
        .cloned()
}

/// The interface as the person knows it. The id segment of a renamed or hardware-address-named interface
/// (`wlx<mac>`, `enx<mac>`, a user-chosen name) is an opaque `if<hash>`; its readable name is the first word of
/// the metric label (`<name> receive rate`).
fn interface_name(h: &Histories, seg: &str) -> String {
    if hypsicare_core::MetricId::is_opaque_segment(seg, "if") {
        let from_label = h
            .desc(&format!("net.{seg}.rx_bps"))
            .and_then(|d| d.label.split_whitespace().next().map(|w| sanitize_inline(w, 40)));
        if let Some(name) = from_label.filter(|n| !n.is_empty()) {
            return name;
        }
    }
    seg.to_string()
}

fn card_data(
    kind: CardKind,
    h: &Histories,
    drivers: &[crate::services::source::DriverLine],
    facts: &crate::driver::DriverFacts,
) -> CardData {
    match kind {
        CardKind::Cpu => CardData {
            primary: h.latest("cpu.total.util"),
            unit: Unit::Percent,
            spark_metric: Some("cpu.total.util".into()),
            y: YAxis::Fixed(0.0, 100.0),
            caption: "",
            secondaries: vec![
                Secondary::number("Frequency", h.mean_of_latest("cpu.core.", ".freq"), Unit::Hertz),
                Secondary::number("Temperature", h.first_value_of(&CPU_TEMP), Unit::Celsius),
                // The whole package (the sum over sockets), never a sub-domain: RAPL's "core" domain is the cores only
                // (a single core's counter on AMD) and read about 4 W on a 70 W package. When the package counter
                // cannot be read the card says why (usually: needs permission), it does not show a sub-domain.
                Secondary::number("Package power", h.cpu_package_power(), Unit::Watts),
                Secondary::number("Throttle events", h.latest("thermal.throttle.core.count"), Unit::Count),
            ],
        },
        CardKind::Gpu => {
            let driver = drivers.iter().find(|d| d.gpu_index == 0);
            let driver = match driver {
                Some(d) => Secondary::text("Driver", d.driver.clone()),
                None => Secondary::text(
                    "Driver",
                    if h.has("gpu.0.util") {
                        Reading::Unavailable(Missing::unsupported("no driver details for this GPU"))
                    } else {
                        h.latest("gpu.0.util").map(|_| String::new())
                    },
                ),
            };
            CardData {
                primary: h.latest("gpu.0.util"),
                unit: Unit::Percent,
                spark_metric: Some("gpu.0.util".into()),
                y: YAxis::Fixed(0.0, 100.0),
                caption: "",
                secondaries: vec![
                    Secondary::number(
                        "Temperature",
                        h.first_value_of(&["gpu.0.temp", "gpu.0.temp_junction"]),
                        Unit::Celsius,
                    ),
                    Secondary::number("Clock", h.latest("gpu.0.clock.core"), Unit::Hertz),
                    Secondary::number("Power", h.latest("gpu.0.power"), Unit::Watts),
                    {
                        let (fan, unit) = h.gpu_fan();
                        Secondary::number("Fan", fan, unit)
                    },
                    driver,
                    Secondary::text("Driver package", facts.package.clone()),
                    Secondary::text("Driver update", crate::driver::update_text(&facts.update_available)),
                    {
                        // the card is narrow: the day and the boot, the whole line in the tooltip
                        let full = facts.last_reset.value().cloned();
                        let s = Secondary::text(
                            "Last driver reset",
                            facts.last_reset.clone().map(|l| crate::driver::reset_compact(&l)),
                        );
                        match full {
                            Some(f) => s.with_hover(f),
                            None => s,
                        }
                    },
                ],
            }
        }
        CardKind::Memory => {
            let total = h.latest("mem.total").into_value();
            CardData {
                primary: h.latest("mem.used"),
                unit: Unit::Bytes,
                spark_metric: Some("mem.used".into()),
                y: total.map_or(YAxis::Auto { zero_based: true }, |t| YAxis::Fixed(0.0, t)),
                caption: "used",
                secondaries: vec![
                    Secondary::number("Total", h.latest("mem.total"), Unit::Bytes),
                    Secondary::number("Cached", h.latest("mem.cached"), Unit::Bytes),
                    Secondary::number("Swap used", h.latest("swap.used"), Unit::Bytes),
                    Secondary::number("Pressure", h.latest("psi.memory.some.avg10"), Unit::Percent),
                ],
            }
        }
        CardKind::Vram => {
            let total = h.latest("gpu.0.vram.total").into_value();
            CardData {
                primary: h.latest("gpu.0.vram.used"),
                unit: Unit::Bytes,
                spark_metric: Some("gpu.0.vram.used".into()),
                y: total.map_or(YAxis::Auto { zero_based: true }, |t| YAxis::Fixed(0.0, t)),
                caption: "used",
                secondaries: vec![
                    Secondary::number("Total", h.latest("gpu.0.vram.total"), Unit::Bytes),
                    Secondary::number("Memory clock", h.latest("gpu.0.clock.mem"), Unit::Hertz),
                    Secondary::number("Memory activity", h.latest("gpu.0.mem_util"), Unit::Percent),
                ],
            }
        }
        CardKind::Disk => match busiest_disk(h) {
            Some(dev) => {
                let name = dev.trim_start_matches("disk.").to_string();
                CardData {
                    primary: h.latest(&format!("{dev}.util")),
                    unit: Unit::Percent,
                    spark_metric: Some(format!("{dev}.util")),
                    y: YAxis::Fixed(0.0, 100.0),
                    caption: "busy time",
                    secondaries: vec![
                        Secondary::number("Read", h.latest(&format!("{dev}.read_bps")), Unit::BytesPerSec),
                        Secondary::number("Write", h.latest(&format!("{dev}.write_bps")), Unit::BytesPerSec),
                        Secondary::text("Busiest device", Reading::Value(name)),
                    ],
                }
            }
            None => CardData {
                primary: h.latest("disk.none.util"),
                unit: Unit::Percent,
                spark_metric: None,
                y: YAxis::Fixed(0.0, 100.0),
                caption: "",
                secondaries: Vec::new(),
            },
        },
        CardKind::Network => match active_interface(h) {
            Some(i) => CardData {
                primary: h.latest(&format!("net.{i}.rx_bps")),
                unit: Unit::BytesPerSec,
                spark_metric: Some(format!("net.{i}.rx_bps")),
                y: YAxis::Auto { zero_based: true },
                caption: "download",
                secondaries: vec![
                    Secondary::number("Upload", h.latest(&format!("net.{i}.tx_bps")), Unit::BytesPerSec),
                    Secondary::text("Active interface", Reading::Value(interface_name(h, &i))),
                ],
            },
            None => CardData {
                primary: h.latest("net.none.rx_bps"),
                unit: Unit::BytesPerSec,
                spark_metric: None,
                y: YAxis::Auto { zero_based: true },
                caption: "",
                secondaries: Vec::new(),
            },
        },
    }
}

/// One selectable series set of the detail graph.
struct DetailSet {
    label: &'static str,
    unit: Unit,
    /// (metric id, label, on by default)
    series: Vec<(String, String, bool)>,
}

/// The metric a selection on the detail graph links to on the Timeline: the first series of the set that is
/// drawn, so the link opens the evidence the user brushed (never a fixed CPU metric).
fn evidence_metric(
    series: &[(String, String, bool)],
    toggles: &std::collections::HashMap<String, bool>,
) -> Option<hypsicare_core::MetricId> {
    series
        .iter()
        .find(|(id, _, on)| *toggles.get(id).unwrap_or(on))
        .map(|(id, _, _)| hypsicare_core::MetricId::new(id.as_str()))
}

fn label_of(h: &Histories, id: &str, fallback: &str) -> String {
    h.desc(id).map_or_else(|| fallback.to_string(), |d| sanitize_inline(&d.label, 60))
}

fn detail_sets(kind: CardKind, h: &Histories) -> Vec<DetailSet> {
    let mk = |ids: Vec<String>, on: &dyn Fn(usize, &str) -> bool| -> Vec<(String, String, bool)> {
        ids.into_iter().enumerate().map(|(i, id)| (id.clone(), label_of(h, &id, &id), on(i, &id))).collect()
    };
    match kind {
        CardKind::Cpu => {
            let mut util = vec!["cpu.total.util".to_string()];
            util.extend(h.ids_matching("cpu.core.", ".util"));
            let mut temps = h.ids_matching("cpu.", ".temp");
            temps.extend(h.ids_matching("hwmon.k10temp.", ""));
            temps.dedup();
            vec![
                DetailSet {
                    label: "Utilisation",
                    unit: Unit::Percent,
                    series: mk(util, &|_, id| id == "cpu.total.util"),
                },
                DetailSet {
                    label: "Frequency",
                    unit: Unit::Hertz,
                    series: mk(h.ids_matching("cpu.core.", ".freq"), &|_, _| true),
                },
                DetailSet { label: "Temperature", unit: Unit::Celsius, series: mk(temps, &|_, _| true) },
            ]
        }
        CardKind::Gpu => {
            let g = |s: &str| format!("gpu.0.{s}");
            vec![
                DetailSet { label: "Utilisation", unit: Unit::Percent, series: mk(vec![g("util")], &|_, _| true) },
                DetailSet {
                    label: "Temperature",
                    unit: Unit::Celsius,
                    series: mk(vec![g("temp"), g("temp_junction"), g("temp_mem")], &|_, _| true),
                },
                DetailSet {
                    label: "Clock",
                    unit: Unit::Hertz,
                    series: mk(vec![g("clock.core"), g("clock.mem")], &|_, _| true),
                },
                DetailSet {
                    label: "Power",
                    unit: Unit::Watts,
                    series: mk(vec![g("power"), g("power_limit")], &|_, _| true),
                },
            ]
        }
        CardKind::Memory => vec![
            DetailSet {
                label: "Usage",
                unit: Unit::Bytes,
                series: mk(vec!["mem.used".into(), "mem.cached".into(), "swap.used".into()], &|_, _| true),
            },
            DetailSet {
                label: "Pressure",
                unit: Unit::Percent,
                series: mk(vec!["psi.memory.some.avg10".into(), "psi.memory.full.avg10".into()], &|_, _| true),
            },
        ],
        CardKind::Vram => vec![DetailSet {
            label: "Usage",
            unit: Unit::Bytes,
            series: mk(vec!["gpu.0.vram.used".into(), "gpu.0.vram.total".into()], &|i, _| i == 0),
        }],
        CardKind::Disk => vec![
            DetailSet {
                label: "Busy",
                unit: Unit::Percent,
                series: mk(h.ids_matching("disk.", ".util"), &|_, _| true),
            },
            DetailSet {
                label: "Throughput",
                unit: Unit::BytesPerSec,
                series: {
                    let mut v = h.ids_matching("disk.", ".read_bps");
                    v.extend(h.ids_matching("disk.", ".write_bps"));
                    mk(v, &|_, _| true)
                },
            },
        ],
        CardKind::Network => {
            let mut v: Vec<String> = h.ids_matching("net.", ".rx_bps");
            v.extend(h.ids_matching("net.", ".tx_bps"));
            v.retain(|i| !i.starts_with("net.lo."));
            vec![DetailSet { label: "Throughput", unit: Unit::BytesPerSec, series: mk(v, &|_, _| true) }]
        }
    }
}

/// The colour of the `i`-th of `n` series of a card coloured `base`. Up to three get clearly different palette
/// colours; many equal ones (CPU cores) get steps of hue and lightness.
fn variant(th: &Theme, base: Color32, i: usize, n: usize) -> Color32 {
    if i == 0 && n <= 3 {
        return base;
    }
    if n <= 3 {
        let others = [SeriesKind::Disk, SeriesKind::Ram, SeriesKind::Network, SeriesKind::Cpu];
        let other = others.into_iter().map(|k| th.series_color(k)).filter(|c| *c != base).nth(i - 1);
        return other.unwrap_or(base);
    }
    let (h, s, l) = to_hsl(base);
    let hue = h + 23.0 * (i as f32);
    let dl = (((i % 5) as f32) - 2.0) * 0.05;
    from_hsl(hue, s, (l + dl).clamp(0.25, 0.85))
}

/// The screen that explains a capability of the welcome card that is not available, if one does.
fn explaining_screen(name: &str) -> Option<(&'static str, ViewId)> {
    match name {
        "SMART health" | "NVMe health" => Some(("Open Storage", ViewId::Storage)),
        "Wi-Fi details" => Some(("Open Network", ViewId::Network)),
        "CPU temperature" => Some(("Open Board", ViewId::Board)),
        "System journal" => Some(("Open Events", ViewId::Events)),
        "Service control" => Some(("Open Services", ViewId::Services)),
        "GPU" => Some(("Open Devices", ViewId::Devices)),
        _ => None,
    }
}

/// The screen with more about what a card shows.
fn detail_screen(kind: CardKind) -> (&'static str, ViewId) {
    match kind {
        CardKind::Cpu | CardKind::Memory => ("Open Processes", ViewId::Processes),
        CardKind::Gpu | CardKind::Vram => ("Open Hardware", ViewId::Hardware),
        CardKind::Disk => ("Open Storage", ViewId::Storage),
        CardKind::Network => ("Open Network", ViewId::Network),
    }
}

/// An evidence link that wraps as a unit. The link's frame has no width before it is drawn, so a wrapping row
/// would not move it to the next line: room for its measured width is asked for first.
fn unit_link(ui: &mut Ui, ctx: &mut ViewCtx<'_>, label: &str, view: ViewId) {
    let font = egui::FontId::proportional(theme::SIZE_CAPTION + 0.5);
    let text = ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER).size().x);
    // the link's inner margin and stroke, on both sides
    let size = egui::vec2(text + 14.0, ui.spacing().interact_size.y);
    ui.allocate_ui(size, |ui| ctx.evidence_link(ui, label, &EvidenceTarget::View(view)));
}

/// How far back the graphs reach, for the lines about how they are read.
const HISTORY_HELP: &str = "Beyond the newest ~50 min at 1 s the graphs show one-minute averages; the last 24 h since start are kept in memory, and earlier time is read from the recording when one is running.";

/// From this width the welcome card puts what is missing beside its other points.
const WELCOME_TWO_COLUMNS: f32 = 760.0;

/// What the welcome card says first: the program, how recording goes on, and what works.
fn welcome_intro(ui: &mut Ui, t: &theme::Tokens, working: &[&(String, Reading<String>)]) {
    section_heading(ui, "Welcome to Hypsicare");
    prose(
        ui,
        "Hypsicare measures, tests and records this machine, and says plainly when something cannot be measured.",
    );
    prose(ui, crate::wording::RECORDING_CONTINUITY_WELCOME);
    if working.is_empty() {
        return;
    }
    ui.add_space(theme::SPACE);
    ui.label(RichText::new("Available").strong().color(t.text_dim));
    // what works needs no row each: one run of names keeps the readings below in view
    let names: Vec<String> = working
        .iter()
        .map(|(name, r)| match r {
            Reading::Value(what) if what != "measured" => format!("{name} ({what})"),
            _ => name.clone(),
        })
        .collect();
    prose(ui, RichText::new(names.join(" \u{b7} ")).color(t.ok));
}

/// What the welcome card cannot offer now, each with its reason and the screen that explains it.
fn welcome_gaps(ui: &mut Ui, ctx: &mut ViewCtx<'_>, t: &theme::Tokens, other: &[&(String, Reading<String>)]) {
    if other.is_empty() {
        return;
    }
    ui.label(RichText::new("Not available now").strong().color(t.text_dim));
    // a gap has a link beside it, so it needs a wide cell
    card_grid(ui, other.len(), 390.0, 4, |ui, i| {
        let (name, r) = other[i];
        ui.horizontal_wrapped(|ui| {
            // a link moves to the next line rather than breaking its words
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.allocate_ui_with_layout(
                egui::vec2(120.0, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(120.0);
                    ui.label(RichText::new(name).color(t.text_dim));
                },
            );
            match r {
                Reading::Value(what) => {
                    ui.label(RichText::new(what).color(t.ok));
                }
                // The hardware is not there: say what is true, in words, not "not present".
                Reading::Unavailable(m)
                    if m.kind == hypsicare_core::Unavailable::NotPresent && !m.detail.is_empty() =>
                {
                    ui.add(egui::Label::new(RichText::new(&m.detail).color(t.text_dim)).wrap());
                }
                Reading::Unavailable(m) => {
                    state_label(ui, &describe_missing(m, &StateHints::thing(&name.to_lowercase())));
                }
            }
            if !r.is_value()
                && let Some((label, view)) = explaining_screen(name)
            {
                unit_link(ui, ctx, label, view);
            }
        });
    });
}

/// The Overview view.
#[derive(Default)]
pub struct OverviewView {
    expanded: Option<CardKind>,
    set_index: HashMap<CardKind, usize>,
    toggles: HashMap<String, bool>,
    events: Async<Reading<Vec<Event>>>,
    events_at: Option<f64>,
    procs: Option<(f64, Reading<Vec<TopProcess>>)>,
    /// The detail graph was just opened and should be brought into view.
    reveal_detail: bool,
}

impl std::fmt::Debug for OverviewView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OverviewView").field("expanded", &self.expanded).finish_non_exhaustive()
    }
}

impl OverviewView {
    /// The card currently expanded into the detail graph.
    #[must_use]
    pub fn expanded(&self) -> Option<CardKind> {
        self.expanded
    }

    fn controls(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let t = ctx.tokens();
        page_header(ui, &t, "Overview", "This machine right now", |ui| {
            let cur = u64::try_from(ctx.state.interval.as_millis()).unwrap_or(1000);
            ui.horizontal(|ui| {
                let label = ui.label("Sampling interval");
                egui::ComboBox::from_id_salt("overview-interval")
                    .width(80.0)
                    .selected_text(interval_name(cur))
                    .show_ui(ui, |ui| {
                        for ms in INTERVAL_PRESETS_MS {
                            if crate::widgets::selectable_label(ui, cur == ms, interval_name(ms)).clicked() {
                                ctx.state.set_interval_ms(ms);
                                ctx.services.set_interval(std::time::Duration::from_millis(ms));
                            }
                        }
                    })
                    .response
                    .labelled_by(label.id)
                    .on_hover_text(format!("How often the readings are taken. {HISTORY_HELP}"));
            });
        });
        // The time range is the top bar's one control (UI_DESIGN section 3); this page only says so.
        prose(
            ui,
            RichText::new(format!(
                "Select a card for its detail graph. Time range (top bar): {}.",
                ctx.state.range.label()
            ))
            .size(theme::SIZE_CAPTION)
            .color(t.text_faint),
        )
        .on_hover_text(HISTORY_HELP);
    }

    fn welcome(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        if ctx.state.settings.welcome_dismissed {
            return;
        }
        let t = ctx.tokens();
        Frame::new()
            .fill(Theme::alpha(t.accent, 18))
            .stroke(Stroke::new(1.0, Theme::alpha(t.accent, 90)))
            .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(Margin::same(theme::CARD_PADDING as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let h = &ctx.services.histories;
                let metric_caps: [(&str, Reading<f64>); 8] = [
                    ("CPU utilisation", h.latest("cpu.total.util")),
                    ("CPU temperature", h.first_value_of(&CPU_TEMP)),
                    ("CPU package power", h.cpu_package_power()),
                    ("GPU", h.latest("gpu.0.util")),
                    ("Memory", h.latest("mem.used")),
                    ("Memory pressure", h.latest("psi.memory.some.avg10")),
                    (
                        "Disk I/O",
                        busiest_disk(h).map_or_else(|| h.latest("disk.none.util"), |d| h.latest(&format!("{d}.util"))),
                    ),
                    (
                        "Network",
                        active_interface(h)
                            .map_or_else(|| h.latest("net.none.rx_bps"), |i| h.latest(&format!("net.{i}.rx_bps"))),
                    ),
                ];
                let tools: Vec<Capability> = ctx.services.tools.value().cloned().unwrap_or_default();
                let mut items: Vec<(String, Reading<String>)> = metric_caps
                    .iter()
                    .map(|(n, r)| ((*n).to_string(), r.clone().map(|_| "measured".to_string())))
                    .collect();
                items.extend(tools.iter().map(|c| (c.name.clone(), c.state.clone())));
                let (working, other): (Vec<_>, Vec<_>) = items.iter().partition(|(_, r)| r.is_value());
                if ui.available_width() >= WELCOME_TWO_COLUMNS && !other.is_empty() {
                    let spacing = ui.spacing().item_spacing;
                    ui.spacing_mut().item_spacing.x = 2.0 * CARD_GAP;
                    ui.columns(2, |cols| {
                        for col in cols.iter_mut() {
                            col.spacing_mut().item_spacing = spacing;
                        }
                        welcome_intro(&mut cols[0], &t, &working);
                        welcome_gaps(&mut cols[1], ctx, &t, &other);
                    });
                    ui.spacing_mut().item_spacing = spacing;
                } else {
                    welcome_intro(ui, &t, &working);
                    welcome_gaps(ui, ctx, &t, &other);
                }
                if ctx.services.tools.is_loading() {
                    caption(ui, "Looking for optional tools\u{2026}");
                }
                ui.add_space(theme::SPACE);
                if ui.button("Got it").clicked() {
                    ctx.state.settings.welcome_dismissed = true;
                    ctx.state.settings_dirty = true;
                }
            });
        ui.add_space(CARD_GAP - ui.spacing().item_spacing.y);
    }

    fn cards(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let (from, to) = ctx.window();
        let interval_ms = u64::try_from(ctx.state.interval.as_millis()).unwrap_or(1000) as f64;
        let gap_ms = (interval_ms * 3.0).max(2500.0);
        let prefs = ctx.prefs();
        let th = ctx.theme();
        let long = is_long_range(ctx.services, ctx.state.interval, from, to);
        let facts = ctx.services.primary_driver_facts();
        let data: Vec<(CardKind, CardData)> = CardKind::ALL
            .iter()
            .map(|k| (*k, card_data(*k, &ctx.services.histories, &ctx.services.info.gpu_drivers, &facts)))
            .collect();
        // one gap both ways; inside a column the spacing is the page's again
        let spacing = ui.spacing().item_spacing;
        ui.spacing_mut().item_spacing.x = CARD_GAP;
        let columns = card_columns(ui.available_width());
        let mut clicked = None;
        for row in data.chunks(columns) {
            // every card of a row is as tall as the tallest one (the GPU card has the driver rows); a card on its
            // own row is only as tall as it needs
            let row_height = if columns == 1 {
                0.0
            } else {
                row.iter().map(|(_, d)| card_height(d.secondaries.len())).fold(0.0, f32::max)
            };
            ui.columns(columns, |cols| {
                for (col, (kind, d)) in cols.iter_mut().zip(row) {
                    col.spacing_mut().item_spacing = spacing;
                    let (stats, spark, card_gap) = match &d.spark_metric {
                        Some(m) => {
                            let g = graph_data(ctx.services, m, from, to, long, gap_ms);
                            (g.stats, g.points, g.gap_ms)
                        }
                        None => (None, Vec::new(), gap_ms),
                    };
                    let card =
                        MetricCard::new(kind.title(), th.series_color(kind.series_kind()), d.primary.clone(), d.unit)
                            .stats(stats)
                            .spark(spark, (from as f64, to as f64), card_gap)
                            .y_axis(d.y)
                            .caption(d.caption)
                            .secondaries(d.secondaries.clone())
                            .min_height(row_height)
                            .selected(self.expanded == Some(*kind))
                            .prefs(prefs);
                    if card.show(col).clicked() {
                        clicked = Some(*kind);
                    }
                }
            });
            ui.add_space(CARD_GAP - spacing.y);
            // the graph opens under the row of its card, where the click was
            if let Some(k) = self.expanded.filter(|k| row.iter().any(|(kind, _)| kind == k)) {
                self.detail(ui, ctx, k);
            }
        }
        ui.spacing_mut().item_spacing = spacing;
        if let Some(k) = clicked {
            self.expanded = if self.expanded == Some(k) { None } else { Some(k) };
            self.reveal_detail = self.expanded.is_some();
            ui.ctx().request_repaint();
        }
    }

    fn detail(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, kind: CardKind) {
        let th = ctx.theme();
        let t = th.tokens;
        let prefs = ctx.prefs();
        let (from, to) = ctx.window();
        let interval_ms = u64::try_from(ctx.state.interval.as_millis()).unwrap_or(1000) as f64;
        let gap_ms = (interval_ms * 3.0).max(2500.0);
        let long = is_long_range(ctx.services, ctx.state.interval, from, to);
        let sets = detail_sets(kind, &ctx.services.histories);
        let idx = (*self.set_index.get(&kind).unwrap_or(&0)).min(sets.len().saturating_sub(1));
        let Some(set) = sets.get(idx) else { return };
        let shown = Frame::new()
            .fill(t.bg_raised)
            .stroke(Stroke::new(1.0, t.line))
            .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(Margin::same(theme::CARD_PADDING as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    // a control moves to the next line rather than breaking its words
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    section_heading(ui, &format!("{} detail", kind.title()));
                    ui.add_space(12.0);
                    for (i, s) in sets.iter().enumerate() {
                        if crate::widgets::selectable_label(ui, i == idx, s.label).clicked() {
                            self.set_index.insert(kind, i);
                        }
                    }
                    ui.add_space(12.0);
                    let (label, view) = detail_screen(kind);
                    unit_link(ui, ctx, label, view);
                    if ui.button("Close").clicked() {
                        self.expanded = None;
                    }
                });
                // series toggles
                let multi = set.series.len() > 1;
                if multi {
                    ui.horizontal_wrapped(|ui| {
                        if set.series.len() > 4 {
                            if ui.button("All on").clicked() {
                                for (id, _, _) in &set.series {
                                    self.toggles.insert(id.clone(), true);
                                }
                            }
                            if ui.button("All off").clicked() {
                                for (id, _, _) in &set.series {
                                    self.toggles.insert(id.clone(), false);
                                }
                            }
                        }
                        for (i, (id, label, default_on)) in set.series.iter().enumerate() {
                            let on = *self.toggles.entry(id.clone()).or_insert(*default_on);
                            let color = variant(&th, th.series_color(kind.series_kind()), i, set.series.len());
                            let text = RichText::new(label).color(if on { color } else { t.text_faint });
                            let r = crate::widgets::selectable_label(ui, on, text);
                            let latest = ctx.services.histories.latest(id);
                            let tip = match &latest {
                                Reading::Value(_) => format!(
                                    "{id}\nlatest: {}",
                                    crate::widgets::reading_text(&latest, set.unit, prefs, &StateHints::default())
                                ),
                                Reading::Unavailable(_) => format!(
                                    "{id}\ncurrently {}",
                                    crate::widgets::reading_text(&latest, set.unit, prefs, &StateHints::default())
                                ),
                            };
                            if r.on_hover_text(tip).clicked() {
                                self.toggles.insert(id.clone(), !on);
                            }
                        }
                    });
                }
                let mut gap_ms = gap_ms;
                let evidence_metric = evidence_metric(&set.series, &self.toggles);
                let series: Vec<GraphSeries> = set
                    .series
                    .iter()
                    .enumerate()
                    .filter(|(_, (id, _, on))| *self.toggles.get(id).unwrap_or(on))
                    .map(|(i, (id, label, _))| {
                        let w = graph_data(ctx.services, id, from, to, long, gap_ms);
                        gap_ms = gap_ms.max(w.gap_ms);
                        GraphSeries::new(
                            label.clone(),
                            variant(&th, th.series_color(kind.series_kind()), i, set.series.len()),
                            set.unit,
                            w.points,
                        )
                    })
                    .collect();
                if series.is_empty() {
                    ui.label(RichText::new("No series selected.").color(t.text_faint));
                } else {
                    let y = if set.unit == Unit::Percent {
                        YAxis::Fixed(0.0, 100.0)
                    } else {
                        YAxis::Auto { zero_based: true }
                    };
                    let xl = if ctx.state.range.is_live() { XLabels::RelativeToNow(to as f64) } else { XLabels::Utc };
                    let r = TimeGraph::new(
                        ("overview-detail", kind.title()),
                        "detail graph",
                        &series,
                        (from as f64, to as f64),
                    )
                    .height(230.0)
                    .y_axis(y)
                    .gap_threshold_ms(gap_ms)
                    .sync_group("overview")
                    .x_labels(xl)
                    .prefs(prefs)
                    .show(ui);
                    if let Some((a, b)) = r.selection {
                        ctx.state.live_brush = Some(hypsicare_core::TimeRange::new(a as i64, b as i64));
                    }
                    if let Some(sel) = ctx.state.live_brush {
                        ui.horizontal_wrapped(|ui| {
                            caption(
                                ui,
                                format!(
                                    "Selection {} to {} UTC",
                                    format_utc_clock(sel.start_ms),
                                    format_utc_clock(sel.end_ms)
                                ),
                            );
                            if ui.button("Clear").clicked() {
                                ctx.state.live_brush = None;
                            }
                            if let Some(metric) = &evidence_metric
                                && ui.button("Show on timeline").clicked()
                            {
                                ctx.state.open(EvidenceTarget::Metric { metric: metric.clone(), range: sel });
                            }
                        });
                    }
                }
            });
        if std::mem::take(&mut self.reveal_detail) {
            // a detail taller than the page shows its top, where the heading and Close are
            let tall = shown.response.rect.height() > ui.clip_rect().height();
            shown.response.scroll_to_me(tall.then_some(egui::Align::TOP));
        }
        ui.add_space(CARD_GAP - ui.spacing().item_spacing.y);
    }

    fn top_processes(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let now = ui.input(|i| i.time);
        if self.procs.as_ref().is_none_or(|(t0, _)| now - t0 >= 0.5) {
            self.procs = Some((now, ctx.services.top_processes(5)));
        }
        let t = ctx.tokens();
        let prefs = ctx.prefs();
        let rows = self.procs.as_ref().map(|(_, r)| r);
        crate::widgets::card(ui, &t, |ui| {
            ui.horizontal(|ui| {
                section_heading(ui, "Top processes");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ctx.evidence_link(ui, "All processes", &EvidenceTarget::View(ViewId::Processes));
                });
            });
            // the narrowest page has no room for the owner: it moves into the name's tooltip
            let with_user = ui.available_width() >= 340.0;
            let columns = if with_user { 5 } else { 4 };
            let gap = if with_user { 12.0 } else { 8.0 };
            // the number columns are as wide as the largest values they can hold, so nothing moves or grows
            let style = egui::TextStyle::Monospace;
            let pid_width = crate::widgets::text_width(ui, "4194304", &style).ceil();
            let cpu_width = crate::widgets::text_width(ui, "1600.0 %", &style).ceil();
            let memory_width = crate::widgets::text_width(ui, "1023.9 MiB", &style).ceil();
            let room = ui.available_width() - pid_width - cpu_width - memory_width - gap * (columns - 1) as f32;
            let user_width = if with_user { (room * 0.3).clamp(48.0, 140.0) } else { 0.0 };
            let name_width = (room - user_width).max(60.0);
            match rows {
                Some(Reading::Value(list)) => {
                    egui::Grid::new(("top-procs", columns))
                        .num_columns(columns)
                        .spacing([gap, 3.0])
                        .min_col_width(0.0)
                        .striped(true)
                        .show(ui, |ui| {
                            let title = |text| RichText::new(text).color(t.text_faint).size(theme::SIZE_CAPTION);
                            name_cell(ui, name_width, |ui| {
                                ui.label(title("Name"));
                            });
                            number_cell(ui, pid_width, |ui| {
                                ui.label(title("PID"));
                            });
                            if with_user {
                                name_cell(ui, user_width, |ui| {
                                    ui.label(title("User"));
                                });
                            }
                            number_cell(ui, cpu_width, |ui| {
                                ui.label(title("CPU"));
                            });
                            number_cell(ui, memory_width, |ui| {
                                ui.label(title("Memory"));
                            });
                            ui.end_row();
                            for p in list {
                                // Cut with an ellipsis: a long name or owner would push the page past the window.
                                let name = sanitize_inline(&p.name, 40);
                                name_cell(ui, name_width, |ui| {
                                    let tip = if with_user {
                                        name.clone()
                                    } else {
                                        let owner = match &p.user {
                                            Reading::Value(u) => sanitize_inline(u, 24),
                                            Reading::Unavailable(m) => {
                                                describe_missing(m, &StateHints::thing("process owner")).words
                                            }
                                        };
                                        format!("{name}\nUser: {owner}")
                                    };
                                    ui.add(egui::Label::new(&name).truncate().show_tooltip_when_elided(false))
                                        .on_hover_text(tip);
                                });
                                number_cell(ui, pid_width, |ui| {
                                    ui.label(RichText::new(p.pid.to_string()).monospace());
                                });
                                if with_user {
                                    name_cell(ui, user_width, |ui| match &p.user {
                                        Reading::Value(u) => {
                                            ui.add(egui::Label::new(sanitize_inline(u, 24)).truncate());
                                        }
                                        Reading::Unavailable(m) => state_sign(ui, &t, m, "process owner"),
                                    });
                                }
                                number_cell(ui, cpu_width, |ui| match &p.cpu_percent {
                                    Reading::Value(_) => {
                                        reading_value(
                                            ui,
                                            &p.cpu_percent,
                                            Unit::Percent,
                                            prefs,
                                            &StateHints::thing("process CPU use"),
                                        );
                                    }
                                    Reading::Unavailable(m) => state_sign(ui, &t, m, "process CPU use"),
                                });
                                number_cell(ui, memory_width, |ui| {
                                    ui.label(RichText::new(format_bytes(p.rss_bytes as f64)).monospace());
                                });
                                ui.end_row();
                            }
                        });
                    if !with_user {
                        caption(ui, "Hidden at this width: User (point at a name to see it)");
                    }
                    if list.is_empty() {
                        caption(ui, "No processes reported.");
                    }
                }
                Some(Reading::Unavailable(m)) => {
                    state_label(ui, &describe_missing(m, &StateHints::thing("process list")));
                }
                None => {
                    state_label(
                        ui,
                        &crate::widgets::reading::describe_state(DataState::Waiting, None, &StateHints::default()),
                    );
                }
            }
        });
    }

    fn notable_events(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let now = ui.input(|i| i.time);
        self.events.poll();
        if !self.events.is_loading() && self.events_at.is_none_or(|t0| now - t0 >= 5.0) {
            let src = std::sync::Arc::clone(&ctx.services.events);
            self.events.start(&ctx.services.jobs, "recent-events", move |cancel| Ok(src.recent(5, cancel)));
            self.events_at = Some(now);
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs(5));
        let t = ctx.tokens();
        crate::widgets::card(ui, &t, |ui| {
            ui.horizontal(|ui| {
                section_heading(ui, "Recent notable events");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ctx.evidence_link(ui, "All events", &EvidenceTarget::View(ViewId::Events));
                });
            });
            match self.events.value() {
                Some(Reading::Value(list)) if list.is_empty() => {
                    caption(ui, "No warnings or errors recorded recently.");
                    if let Some(c) = ctx.services.events.origin().caption() {
                        caption(ui, c);
                    }
                }
                Some(Reading::Value(list)) => {
                    // on a narrow card the message has its own line under the time and the links
                    let narrow = ui.available_width() < EVENT_ONE_LINE_WIDTH;
                    for e in list.iter().take(5) {
                        let full = sanitize_inline(&e.message, 200);
                        let message = |ui: &mut Ui| {
                            // cut with an ellipsis, whole in the tooltip
                            ui.add(egui::Label::new(&full).truncate().show_tooltip_when_elided(false))
                                .on_hover_text(&full);
                        };
                        ui.horizontal(|ui| {
                            severity_dot(ui, e.severity);
                            let at = format!("{} UTC", format_utc_clock(e.ts.wall_ms));
                            ui.label(RichText::new(at).monospace().color(t.text_dim));
                            // the links first, from the right: they end under the "All events" link
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let window =
                                    hypsicare_core::TimeRange::new(e.ts.wall_ms - 60_000, e.ts.wall_ms + 60_000);
                                ctx.evidence_link(
                                    ui,
                                    "Timeline",
                                    &EvidenceTarget::Timeline {
                                        session: None,
                                        range: window,
                                        origin: Some(e.origin.clone()),
                                    },
                                );
                                ctx.evidence_link(ui, "Open", &EvidenceTarget::Event(e.origin.clone()));
                                if !narrow {
                                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), message);
                                }
                            });
                        });
                        if narrow {
                            message(ui);
                            ui.add_space(theme::SPACE);
                        }
                    }
                    if let Some(c) = ctx.services.events.origin().caption() {
                        caption(ui, c);
                    }
                }
                Some(Reading::Unavailable(m)) => {
                    state_label(ui, &describe_missing(m, &StateHints::thing("event log")));
                    if !m.detail.is_empty() {
                        caption(ui, sanitize_inline(&m.detail, 160));
                    }
                }
                None => {
                    if let Some(e) = self.events.error() {
                        state_label(ui, &describe_missing(e, &StateHints::thing("event log")));
                    } else {
                        state_label(
                            ui,
                            &crate::widgets::reading::describe_state(DataState::Waiting, None, &StateHints::default()),
                        );
                    }
                }
            }
        });
    }
}

impl View for OverviewView {
    fn id(&self) -> ViewId {
        ViewId::Overview
    }

    fn on_show(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.events_at = None;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.events.cancel();
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        egui::ScrollArea::vertical().id_salt("overview-page").auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(theme::SPACE);
            self.controls(ui, ctx);
            ui.add_space(theme::SPACE);
            if let SamplerState::Failed(m) = ctx.services.sampler_state().clone() {
                let t = ctx.tokens();
                Frame::new().stroke(Stroke::new(1.0, t.crit)).corner_radius(4).inner_margin(Margin::same(8)).show(
                    ui,
                    |ui| {
                        state_label(
                            ui,
                            &describe_missing(&Missing::error(m.detail.clone()), &StateHints::thing("sampler")),
                        );
                        ui.label("Live monitoring could not start, so the cards below show no data.");
                    },
                );
                ui.add_space(theme::SPACE);
            }
            self.welcome(ui, ctx);
            ctx.services.long.begin_frame();
            long_range_note(ui, ctx);
            self.cards(ui, ctx);
            if ui.available_width() >= LISTS_SIDE_BY_SIDE {
                let spacing = ui.spacing().item_spacing;
                ui.spacing_mut().item_spacing.x = CARD_GAP;
                // a grid, so that the two end at the same height
                card_grid(ui, 2, CARD_MIN_WIDTH, 2, |ui, i| {
                    ui.spacing_mut().item_spacing = spacing;
                    if i == 0 {
                        self.top_processes(ui, ctx);
                    } else {
                        self.notable_events(ui, ctx);
                    }
                });
                ui.spacing_mut().item_spacing = spacing;
            } else {
                self.top_processes(ui, ctx);
                ui.add_space(CARD_GAP - ui.spacing().item_spacing.y);
                self.notable_events(ui, ctx);
            }
            ui.add_space(theme::SPACE);
        });
    }
}

/// A cell of the process list that holds a number: a fixed width, filled from the right.
fn number_cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.set_min_width(width);
        add(ui);
    });
}

/// A cell of the process list that holds a name: a fixed width, filled from the left.
fn name_cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    let size = egui::vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        add(ui);
    });
}

/// The sign of a data state in a narrow cell; the words and the explanation are in the tooltip.
fn state_sign(ui: &mut Ui, t: &theme::Tokens, m: &Missing, thing: &str) {
    let st = describe_missing(m, &StateHints::thing(thing));
    let words = st.words.clone();
    let r = glyph(ui, st.state.glyph(), st.state.color(t), 13.0).on_hover_text(format!("{}\n{}", st.words, st.tooltip));
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, words.clone()));
}

#[allow(dead_code)]
fn _keep(_: UnitPrefs, _: fn(Color32, f32) -> Color32) {
    let _ = adjust_lightness;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timeline_link_follows_the_first_drawn_series_of_the_set() {
        let series = vec![
            ("net.0.rx_bps".to_string(), "Down".to_string(), true),
            ("net.0.tx_bps".to_string(), "Up".to_string(), true),
        ];
        let mut toggles = HashMap::new();
        assert_eq!(evidence_metric(&series, &toggles).map(|m| m.to_string()), Some("net.0.rx_bps".to_string()));
        toggles.insert("net.0.rx_bps".to_string(), false);
        assert_eq!(evidence_metric(&series, &toggles).map(|m| m.to_string()), Some("net.0.tx_bps".to_string()));
        toggles.insert("net.0.tx_bps".to_string(), false);
        assert!(evidence_metric(&series, &toggles).is_none(), "nothing drawn, nothing to link");
    }

    /// A renamed or hardware-address-named interface has an opaque id segment; the card names it by its label.
    #[test]
    fn the_network_card_names_an_opaque_interface_by_its_label() {
        use hypsicare_collect::Batch;
        use hypsicare_core::{Confidence, MetricDesc, Timestamp};
        let seg = hypsicare_core::MetricId::net_segment("wlx0013ef123456");
        assert!(seg.starts_with("if"), "{seg}");
        let mut h = Histories::new();
        h.ingest(&Batch {
            collector: "net",
            seq: 0,
            ts: Timestamp::new(1000, 0),
            samples: Vec::new(),
            new_metrics: vec![MetricDesc {
                id: hypsicare_core::MetricId::new(format!("net.{seg}.rx_bps")),
                unit: Unit::BytesPerSec,
                label: "wlx0013ef123456 receive rate".into(),
                source: "/sys/class/net/wlx0013ef123456/statistics".into(),
                mapping_confidence: Confidence::Verified,
            }],
        });
        assert_eq!(interface_name(&h, &seg), "wlx0013ef123456");
        assert_eq!(interface_name(&h, "enp4s0"), "enp4s0");
        assert_eq!(interface_name(&Histories::new(), &seg), seg, "no label known: the id segment");
    }
}
