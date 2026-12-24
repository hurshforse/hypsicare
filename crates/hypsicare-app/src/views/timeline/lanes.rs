//! The lane stack: stacked, time-aligned lanes drawn from a [`Timeline`] of `hypsicare-analyze`.
//!
//! One component serves the Timeline view and the *Final minutes* of the Previous run view, so both draw
//! the same thing from the same data. All lanes share one x axis owned by [`LaneState`]:
//!
//! * **recording**: what the recorder was doing; gaps and not-recorded stretches are hatched,
//! * **tests**: bars, unfinished ones with a hatched fill and a torn right edge,
//! * **events**: severity ticks, or a density strip when there are too many to draw one by one,
//! * **services**: state changes, **notes**: annotations,
//! * **metrics**: one graph per selected metric (gaps are breaks, never zero),
//! * boot boundaries are rules through every lane, labelled with the last characters of the boot id.
//!
//! Gestures: primary drag brushes a range, `Ctrl`+scroll zooms around the pointer, horizontal scroll or a
//! secondary drag pans, a double click resets, a click picks the item under the pointer.

use crate::theme::{self, Theme, Tokens};
use crate::units::{UnitPrefs, format_utc_clock, format_utc_datetime, format_value};
use crate::widgets::chips::stat_text;
use crate::widgets::chips::{severity_color, verdict_style, verdict_text};
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, XLabels, YAxis, hatch_lines, time_tick_step_ms};
use crate::widgets::reading::DataState;
use crate::widgets::reading::describe_state;
use crate::widgets::{StateHints, describe_missing, sanitize_inline, state_label};
use egui::text::{LayoutJob, TextWrapping};
use egui::{Align2, Color32, FontId, PointerButton, Pos2, Rect, Sense, Shape, Stroke, Ui, pos2, vec2};
use hypsicare_analyze::query::TestState;
use hypsicare_analyze::timeline::{
    AnnotationMark, BootMark, EventLaneMode, EventTick, MetricLane, RecordingState, ServiceMark, TestBar, Timeline,
};
use hypsicare_core::{EventOrigin, Missing, Reading, Severity, TimeRange, Unavailable, Unit};
use hypsicare_store::BucketStatus;

/// Width of the label column left of the plot.
pub(crate) const LABEL_W: f32 = 118.0;
/// Width the graph widget reserves left of its plot for the y labels (must equal `TimeGraph`'s).
const Y_AXIS_W: f32 = 54.0;
/// Right margin of the plot (equals `TimeGraph`'s).
const RIGHT_PAD: f32 = 4.0;
/// The shortest span the view may zoom to.
pub(crate) const MIN_SPAN_MS: f64 = 2_000.0;

const AXIS_H: f32 = 22.0;
const REC_H: f32 = 20.0;
const TEST_ROW_H: f32 = 18.0;
const EVENTS_H: f32 = 40.0;
const SMALL_H: f32 = 20.0;
const PICK_TOLERANCE_PX: f64 = 6.0;
/// Under this width the lane names sit above their lanes instead of in a column left of them.
const STACKED_BELOW: f32 = 560.0;
/// Height of the name strip above a lane in the stacked layout (one line, and two for a graph).
const STRIP_H: f32 = 16.0;
const GRAPH_STRIP_H: f32 = 30.0;
/// Half the width of a time label on the axis, so that the outermost ones are not cut off.
const TICK_HALF_W: f32 = 26.0;

/// The kinds of row in the stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Row {
    /// The time axis.
    Axis,
    /// Recording state.
    Recording,
    /// Tests.
    Tests,
    /// Events.
    Events,
    /// Service changes.
    Services,
    /// Annotations.
    Notes,
    /// The `i`-th selected metric.
    Metric(usize),
}

/// What a click picked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Picked {
    /// An event tick.
    Event(EventTick),
    /// A test bar.
    Test(TestBar),
    /// A service change.
    Service(ServiceMark),
    /// A note.
    Note(AnnotationMark),
    /// A boot boundary.
    Boot(BootMark),
}

impl Picked {
    /// The origin to open in the Events view, for an event.
    pub(crate) fn origin(&self) -> Option<EventOrigin> {
        match self {
            Self::Event(t) => Some(EventOrigin::new(t.provenance.source.clone(), t.provenance.locator.clone())),
            _ => None,
        }
    }

    /// The time the item sits at (start for bars).
    pub(crate) fn at_ms(&self) -> i64 {
        match self {
            Self::Event(t) => t.at.wall_ms,
            Self::Test(b) => b.range.start_ms,
            Self::Service(s) => s.at.wall_ms,
            Self::Note(n) => n.at.wall_ms,
            Self::Boot(b) => b.at.wall_ms,
        }
    }
}

/// Options of one drawing.
pub(crate) struct LaneOptions<'a> {
    /// Distinguishes several stacks on one page.
    pub id: &'a str,
    /// Display preferences.
    pub prefs: UnitPrefs,
    /// The furthest the view may zoom out or pan (the session or the shown window).
    pub bounds: (f64, f64),
    /// Height of one metric graph.
    pub graph_height: f32,
    /// The committed selection, drawn as a band through every lane.
    pub selection: Option<TimeRange>,
    /// Gestures on or off.
    pub interactive: bool,
    /// A vertical marker with a label (the last saved sample on the Previous run view).
    pub marker: Option<(i64, &'a str)>,
    /// Text of the empty events lane.
    pub events_empty: &'a str,
}

/// What a drawing reports.
#[derive(Debug, Default)]
pub(crate) struct LaneOutput {
    /// A range brushed this frame.
    pub brushed: Option<TimeRange>,
    /// The view changed (zoom, pan, reset).
    pub view_changed: bool,
    /// The view was reset by a double click.
    pub reset: bool,
    /// Something was picked this frame.
    pub picked: bool,
}

/// State kept between frames: the visible window, the brush in progress, the picked item.
#[derive(Debug, Default)]
pub(crate) struct LaneState {
    /// Visible window (unix ms); `None` shows the timeline's whole range.
    pub view: Option<(f64, f64)>,
    /// The picked item.
    pub picked: Option<Picked>,
    anchor: Option<f64>,
}

impl LaneState {
    /// The window that is shown for `tl`.
    pub(crate) fn effective_view(&self, tl: &Timeline) -> (f64, f64) {
        sane_view(self.view.unwrap_or((tl.range.start_ms as f64, tl.range.end_ms as f64)), tl.range)
    }

    /// Zooms in (`factor` > 1) or out around the centre of the window.
    pub(crate) fn zoom_by(&mut self, tl: &Timeline, bounds: (f64, f64), factor: f64) {
        let v = self.effective_view(tl);
        self.view = Some(zoom_view(v, (v.0 + v.1) / 2.0, factor, bounds));
    }

    /// Pans by a fraction of the window (`-0.5` moves half a window earlier).
    pub(crate) fn pan_by(&mut self, tl: &Timeline, bounds: (f64, f64), fraction: f64) {
        let v = self.effective_view(tl);
        self.view = Some(pan_view(v, fraction * (v.1 - v.0), bounds));
    }

    /// Shows exactly `range`.
    pub(crate) fn show_range(&mut self, range: TimeRange, bounds: (f64, f64)) {
        let v = (range.start_ms as f64, range.end_ms as f64);
        self.view = Some(zoom_view(v, (v.0 + v.1) / 2.0, 1.0, bounds));
    }
}

fn sane_view(v: (f64, f64), fallback: TimeRange) -> (f64, f64) {
    if v.0.is_finite() && v.1.is_finite() && v.1 > v.0 {
        v
    } else {
        let a = fallback.start_ms as f64;
        (a, (fallback.end_ms as f64).max(a + MIN_SPAN_MS))
    }
}

/// Shifts `(a, b)` back inside `bounds` without changing its length.
fn shift_into(a: f64, b: f64, bounds: (f64, f64)) -> (f64, f64) {
    let span = b - a;
    if span >= bounds.1 - bounds.0 {
        return (bounds.0, bounds.0 + span.max(MIN_SPAN_MS));
    }
    let (mut a, mut b) = (a, b);
    if a < bounds.0 {
        b += bounds.0 - a;
        a = bounds.0;
    }
    if b > bounds.1 {
        a -= b - bounds.1;
        b = bounds.1;
    }
    (a.max(bounds.0), b)
}

/// The window after zooming by `factor` (`> 1` zooms in) with the point `at` staying where it is.
pub(crate) fn zoom_view(view: (f64, f64), at: f64, factor: f64, bounds: (f64, f64)) -> (f64, f64) {
    let span = (view.1 - view.0).max(MIN_SPAN_MS);
    let max_span = (bounds.1 - bounds.0).max(MIN_SPAN_MS);
    let factor = if factor.is_finite() && factor > 0.0 { factor } else { 1.0 };
    let new_span = (span / factor).clamp(MIN_SPAN_MS.min(max_span), max_span);
    let frac = ((at - view.0) / span).clamp(0.0, 1.0);
    let a = at - frac * new_span;
    shift_into(a, a + new_span, bounds)
}

/// The window after panning by `dt` milliseconds, kept inside `bounds`.
pub(crate) fn pan_view(view: (f64, f64), dt: f64, bounds: (f64, f64)) -> (f64, f64) {
    if !dt.is_finite() {
        return view;
    }
    shift_into(view.0 + dt, view.1 + dt, bounds)
}

/// Greedy row packing of time bars: the row each bar goes to so that no two bars in a row overlap.
pub(crate) fn pack_rows(bars: &[(i64, i64)]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..bars.len()).collect();
    order.sort_by_key(|i| (bars[*i].0, bars[*i].1));
    let mut row_end: Vec<i64> = Vec::new();
    let mut out = vec![0; bars.len()];
    for i in order {
        let (s, e) = bars[i];
        match row_end.iter().position(|end| *end <= s) {
            Some(r) => {
                row_end[r] = e.max(s + 1);
                out[i] = r;
            }
            None => {
                row_end.push(e.max(s + 1));
                out[i] = row_end.len() - 1;
            }
        }
    }
    out
}

/// The row heights of a stack and where the tests sit.
struct Layout {
    rows: Vec<(Row, f32, f32)>,
    total: f32,
    test_rows: Vec<usize>,
}

fn layout(tl: &Timeline, graph_h: f32, stacked: bool) -> Layout {
    let bars: Vec<(i64, i64)> = tl.lanes.tests.iter().map(|b| (b.range.start_ms, b.range.end_ms)).collect();
    let test_rows = pack_rows(&bars);
    let n_test_rows = test_rows.iter().copied().max().map_or(1, |m| m + 1).min(8);
    let mut rows = Vec::new();
    let mut y = 0.0;
    let mut push = |row: Row, h: f32, y: &mut f32| {
        if stacked {
            *y += match row {
                Row::Axis => 0.0,
                Row::Metric(_) => GRAPH_STRIP_H,
                _ => STRIP_H,
            };
        }
        rows.push((row, *y, h));
        *y += h + 2.0;
    };
    push(Row::Axis, AXIS_H, &mut y);
    push(Row::Recording, REC_H, &mut y);
    push(Row::Tests, TEST_ROW_H * n_test_rows as f32 + 6.0, &mut y);
    push(Row::Events, EVENTS_H, &mut y);
    push(Row::Services, SMALL_H, &mut y);
    push(Row::Notes, SMALL_H, &mut y);
    for i in 0..tl.lanes.metrics.len() {
        // a lane with nothing to draw stays small, so that tall windows are not filled with empty blocks
        let drawn = tl.lanes.metrics[i]
            .series
            .value()
            .is_some_and(|s| s.series.buckets.iter().any(|b| b.stats.as_ref().is_some_and(|st| st.avg.is_finite())));
        push(Row::Metric(i), if drawn { graph_h } else { graph_h.min(88.0) }, &mut y);
    }
    Layout { rows, total: y, test_rows }
}

fn row_name(row: Row) -> &'static str {
    match row {
        Row::Axis => "",
        Row::Recording => "Recording",
        Row::Tests => "Tests",
        Row::Events => "Events",
        Row::Services => "Services",
        Row::Notes => "Notes",
        Row::Metric(_) => "",
    }
}

/// A value of a metric lane at one time, or why there is none.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MetricAt {
    /// A bucket with values.
    Value {
        /// Smallest sample.
        min: f64,
        /// Mean.
        avg: f64,
        /// Largest sample.
        max: f64,
        /// Number of samples.
        n: u64,
    },
    /// A data state with its detail.
    State(DataState, String),
}

/// The value of `lane` at `t` (unix ms).
pub(crate) fn metric_at(lane: &MetricLane, t: f64) -> MetricAt {
    let s = match &lane.series {
        Reading::Value(s) => s,
        Reading::Unavailable(m) => return MetricAt::State(DataState::from_unavailable(m.kind), m.detail.clone()),
    };
    let ti = t as i64;
    let Some(b) = s.series.buckets.iter().find(|b| ti >= b.start_ms && ti < b.end_ms.max(b.start_ms + 1)) else {
        return MetricAt::State(DataState::Waiting, "outside the range that was read".into());
    };
    match b.status() {
        BucketStatus::Data => match &b.stats {
            Some(st) => MetricAt::Value { min: st.min, avg: st.avg, max: st.max, n: st.n },
            None => MetricAt::State(DataState::Waiting, String::new()),
        },
        BucketStatus::Unavailable => MetricAt::State(
            DataState::from_unavailable(b.unavailable.unwrap_or(Unavailable::NotSampled)),
            format!("{} sample(s) without a value", b.missing),
        ),
        BucketStatus::Gap => MetricAt::State(DataState::Gap, "the recorder wrote a gap here".into()),
        BucketStatus::NoSamples => MetricAt::State(DataState::Waiting, "no sample in this stretch".into()),
    }
}

/// The text of a [`MetricAt`] in the data-state vocabulary.
pub(crate) fn metric_at_text(at: &MetricAt, unit: Unit, prefs: UnitPrefs) -> String {
    match at {
        MetricAt::Value { min, avg, max, n } => {
            if *n > 1 {
                format!(
                    "{} (min {}, max {}, n {n})",
                    format_value(unit, *avg, prefs),
                    format_value(unit, *min, prefs),
                    format_value(unit, *max, prefs)
                )
            } else {
                format_value(unit, *avg, prefs)
            }
        }
        MetricAt::State(state, detail) => describe_state(*state, Some(detail), &StateHints::default()).words,
    }
}

/// The unit of a metric lane (`Unit::None` when the series is absent).
pub(crate) fn lane_unit(lane: &MetricLane) -> Unit {
    lane.series.value().map_or(Unit::None, |s| s.unit)
}

/// A human label of a metric lane.
pub(crate) fn lane_label(lane: &MetricLane) -> String {
    match &lane.series {
        Reading::Value(s) if !s.label.is_empty() => sanitize_inline(&s.label, 60),
        _ => sanitize_inline(lane.metric.as_str(), 60),
    }
}

/// The colour kind of a metric id.
pub(crate) fn series_kind_of(id: &str) -> theme::SeriesKind {
    use theme::SeriesKind as K;
    let low = id.to_ascii_lowercase();
    if low.contains("temp") || low.contains("thermal") {
        K::Temperature
    } else if low.contains("power") || low.contains("watt") {
        K::Power
    } else if low.contains("fan") || low.contains("rpm") {
        K::Fan
    } else if low.contains("vram") {
        K::Vram
    } else if low.starts_with("gpu") {
        K::Gpu
    } else if low.starts_with("mem") || low.starts_with("swap") || low.starts_with("psi.memory") {
        K::Ram
    } else if low.starts_with("disk") {
        K::Disk
    } else if low.starts_with("net") {
        K::Network
    } else {
        K::Cpu
    }
}

/// The graph series of a metric lane, or `None` when no bucket holds a value.
fn graph_series(lane: &MetricLane, color: Color32) -> Option<(Vec<GraphSeries>, f64)> {
    let s = lane.series.value()?;
    let mut avg = Vec::with_capacity(s.series.buckets.len());
    let mut lo = Vec::new();
    let mut hi = Vec::new();
    let mut any = false;
    for b in &s.series.buckets {
        let mid = (b.start_ms as f64 + b.end_ms.max(b.start_ms) as f64) / 2.0;
        match &b.stats {
            Some(st) if st.avg.is_finite() => {
                any = true;
                avg.push(GraphPoint::value(mid, st.avg));
                if st.n > 1 && st.min.is_finite() && st.max.is_finite() {
                    lo.push(GraphPoint::value(mid, st.min));
                    hi.push(GraphPoint::value(mid, st.max));
                }
            }
            _ => {
                let why = match b.status() {
                    BucketStatus::Unavailable => b.unavailable.unwrap_or(Unavailable::NotSampled),
                    _ => Unavailable::NotSampled,
                };
                avg.push(GraphPoint::missing(mid, why));
            }
        }
    }
    if !any {
        return None;
    }
    let faint = Theme::alpha(color, 90);
    let mut out = vec![GraphSeries::new(lane_label(lane), color, s.unit, avg).filled()];
    if !lo.is_empty() {
        out.push(GraphSeries::new(format!("{} min", lane_label(lane)), faint, s.unit, lo));
        out.push(GraphSeries::new(format!("{} max", lane_label(lane)), faint, s.unit, hi));
    }
    Some((out, (s.series.bucket_ms as f64 * 1.6).max(1000.0)))
}

fn y_axis_for(unit: Unit) -> YAxis {
    match unit {
        Unit::Percent => YAxis::Fixed(0.0, 100.0),
        Unit::Celsius | Unit::Hertz | Unit::Volts | Unit::Rpm => YAxis::Auto { zero_based: false },
        _ => YAxis::Auto { zero_based: true },
    }
}

/// Why a metric lane has no graph, in the data-state vocabulary.
fn lane_missing(lane: &MetricLane) -> Missing {
    match &lane.series {
        Reading::Unavailable(m) => m.clone(),
        Reading::Value(s) => {
            let reason = s.series.buckets.iter().find_map(|b| b.unavailable);
            match reason {
                Some(k) => Missing::with_detail(k, "every sample in this range was unavailable"),
                None if s.series.buckets.iter().any(|b| b.in_gap) => {
                    Missing::with_detail(Unavailable::NotSampled, "the recorder wrote a gap for this range")
                }
                None => Missing::with_detail(Unavailable::NotSampled, "no sample in this range"),
            }
        }
    }
}

struct Mapper {
    x0: f32,
    x1: f32,
    v: (f64, f64),
}

impl Mapper {
    fn sx(&self, t: f64) -> f32 {
        self.x0 + ((t - self.v.0) / (self.v.1 - self.v.0)) as f32 * (self.x1 - self.x0)
    }

    fn tx(&self, x: f32) -> f64 {
        self.v.0 + f64::from((x - self.x0) / (self.x1 - self.x0)) * (self.v.1 - self.v.0)
    }

    fn ms_per_px(&self) -> f64 {
        (self.v.1 - self.v.0) / f64::from((self.x1 - self.x0).max(1.0))
    }
}

fn text_trunc(painter: &egui::Painter, pos: Pos2, align: Align2, text: &str, font: FontId, color: Color32, max_w: f32) {
    if max_w < 8.0 || text.is_empty() {
        return;
    }
    let mut job = LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = TextWrapping::truncate_at_width(max_w);
    let galley = painter.layout_job(job);
    let rect = align.anchor_size(pos, galley.size());
    painter.galley(rect.min, galley, color);
}

/// Paints `text` wrapped to at most `max_rows` rows of width `max_w` and returns the height used.
fn text_wrapped(
    painter: &egui::Painter,
    pos: Pos2,
    text: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
    max_rows: usize,
) -> f32 {
    if max_w < 8.0 || text.is_empty() {
        return 0.0;
    }
    let mut job = LayoutJob::simple(text.to_string(), font, color, max_w);
    job.wrap = TextWrapping { max_width: max_w, max_rows, break_anywhere: false, overflow_character: Some('\u{2026}') };
    let galley = painter.layout_job(job);
    let h = galley.size().y;
    painter.galley(pos, galley, color);
    h
}

fn dashed_vline(painter: &egui::Painter, x: f32, y0: f32, y1: f32, stroke: Stroke) {
    let mut y = y0;
    while y < y1 {
        painter.line_segment([pos2(x, y), pos2(x, (y + 4.0).min(y1))], stroke);
        y += 8.0;
    }
}

/// The row at vertical offset `dy` from the top of the stack.
fn row_at(l: &Layout, dy: f32) -> Option<Row> {
    l.rows.iter().find(|(_, y, h)| dy >= *y && dy < *y + *h + 2.0).map(|(r, _, _)| *r)
}

/// What the pointer is over, as lines for a tooltip.
pub(crate) fn describe_at(tl: &Timeline, row: Row, t: f64, tol_ms: f64, prefs: UnitPrefs) -> Vec<String> {
    let mut out = vec![format!("{} UTC", format_utc_datetime(t as i64))];
    let near = |ms: i64| (ms as f64 - t).abs() <= tol_ms;
    match row {
        Row::Axis => {}
        Row::Recording => {
            if let Some(s) = tl.lanes.recording.iter().find(|s| s.range.contains(t as i64)) {
                out.push(match &s.state {
                    RecordingState::Recording => "Recording".to_string(),
                    RecordingState::Gap { reason } => {
                        format!("Gap: no data recorded here ({})", sanitize_inline(reason, 120))
                    }
                    RecordingState::NotRecorded { why } => format!("Not recorded: {}", sanitize_inline(why, 160)),
                });
                out.push(format!("{} to {} UTC", format_utc_clock(s.range.start_ms), format_utc_clock(s.range.end_ms)));
            }
        }
        Row::Tests => {
            for b in tl.lanes.tests.iter().filter(|b| b.range.contains(t as i64) || near(b.range.start_ms)) {
                out.push(test_line(b));
            }
        }
        Row::Events => {
            let ticks: Vec<&EventTick> = tl.lanes.events.ticks.iter().filter(|e| near(e.at.wall_ms)).collect();
            for e in ticks.iter().take(5) {
                out.push(format!("{}  {}", e.severity.name(), sanitize_inline(&e.title, 110)));
            }
            if ticks.len() > 5 {
                out.push(format!("and {} more", ticks.len() - 5));
            }
            if ticks.is_empty()
                && let Some(b) = tl.lanes.events.density.iter().find(|b| b.range.contains(t as i64))
                && b.total > 0
            {
                out.push(format!(
                    "{} event(s) in {} to {} UTC",
                    b.total,
                    format_utc_clock(b.range.start_ms),
                    format_utc_clock(b.range.end_ms)
                ));
                out.push("Zoom in to see them one by one.".to_string());
            }
        }
        Row::Services => {
            for s in tl.lanes.services.iter().filter(|s| near(s.at.wall_ms)) {
                out.push(format!(
                    "{}: {} to {}",
                    sanitize_inline(&s.unit, 60),
                    sanitize_inline(&s.from, 30),
                    sanitize_inline(&s.to, 30)
                ));
            }
        }
        Row::Notes => {
            for n in tl.lanes.annotations.iter().filter(|n| near(n.at.wall_ms)) {
                out.push(sanitize_inline(&n.text, 200));
            }
        }
        Row::Metric(i) => {
            if let Some(lane) = tl.lanes.metrics.get(i) {
                out.push(lane_label(lane));
                out.push(metric_at_text(&metric_at(lane, t), lane_unit(lane), prefs));
            }
        }
    }
    if let Some(b) = tl.lanes.boots.iter().rev().find(|b| b.at.wall_ms as f64 <= t) {
        out.push(format!("boot ...{}", sanitize_inline(&b.label, 12)));
    }
    out
}

fn test_line(b: &TestBar) -> String {
    let name = b.name.as_deref().map_or_else(|| "test".to_string(), |n| sanitize_inline(n, 60));
    let state = match b.state {
        TestState::Finished => String::new(),
        TestState::Running => " (may still be running)".to_string(),
        TestState::Unfinished => " (no result was recorded)".to_string(),
    };
    let verdict = if b.state == TestState::Running { "running".to_string() } else { verdict_text(&b.verdict) };
    format!("{name}: {verdict}{state}, {} error(s)", b.error_count)
}

/// The item at `t` in `row`, if any is within `tol_ms`.
pub(crate) fn pick_at(tl: &Timeline, row: Row, t: f64, tol_ms: f64) -> Option<Picked> {
    let near = |ms: i64| (ms as f64 - t).abs() <= tol_ms;
    let nearest = |it: Vec<(i64, Picked)>| {
        it.into_iter().min_by(|a, b| (a.0 as f64 - t).abs().total_cmp(&(b.0 as f64 - t).abs())).map(|p| p.1)
    };
    match row {
        Row::Tests => tl
            .lanes
            .tests
            .iter()
            .find(|b| b.range.contains(t as i64) || near(b.range.start_ms))
            .map(|b| Picked::Test(b.clone())),
        Row::Events => nearest(
            tl.lanes
                .events
                .ticks
                .iter()
                .filter(|e| near(e.at.wall_ms))
                .map(|e| (e.at.wall_ms, Picked::Event(e.clone())))
                .collect(),
        ),
        Row::Services => nearest(
            tl.lanes
                .services
                .iter()
                .filter(|s| near(s.at.wall_ms))
                .map(|s| (s.at.wall_ms, Picked::Service(s.clone())))
                .collect(),
        ),
        Row::Notes => nearest(
            tl.lanes
                .annotations
                .iter()
                .filter(|n| near(n.at.wall_ms))
                .map(|n| (n.at.wall_ms, Picked::Note(n.clone())))
                .collect(),
        ),
        Row::Axis => nearest(
            tl.lanes
                .boots
                .iter()
                .filter(|b| near(b.at.wall_ms))
                .map(|b| (b.at.wall_ms, Picked::Boot(b.clone())))
                .collect(),
        ),
        Row::Recording | Row::Metric(_) => None,
    }
}

impl LaneState {
    /// Draws the stack for `tl` and handles the gestures.
    pub(crate) fn show(&mut self, ui: &mut Ui, tl: &Timeline, opts: &LaneOptions<'_>) -> LaneOutput {
        let th = theme::current(ui.ctx());
        let t = th.tokens;
        let mut out = LaneOutput::default();
        let width = ui.available_width().max(200.0);
        let stacked = width < STACKED_BELOW;
        let label_w = if stacked { 0.0 } else { LABEL_W };
        let lay = layout(tl, opts.graph_height, stacked);
        let sense = if opts.interactive { Sense::click_and_drag() } else { Sense::hover() };
        let (rect, resp) = ui.allocate_exact_size(vec2(width, lay.total), sense);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, "Timeline lanes"));
        let mut mapper =
            Mapper { x0: rect.left() + label_w + Y_AXIS_W, x1: rect.right() - RIGHT_PAD, v: self.effective_view(tl) };
        if mapper.x1 - mapper.x0 < 40.0 {
            return out;
        }
        let bounds = (opts.bounds.0.min(tl.range.start_ms as f64), opts.bounds.1.max(tl.range.end_ms as f64));

        // ---- gestures
        if opts.interactive {
            let pointer = resp.hover_pos();
            let in_plot = pointer.is_some_and(|p| p.x >= mapper.x0 && p.x <= mapper.x1);
            if resp.hovered() && in_plot {
                let (zoom, scroll_x, cmd) =
                    ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.x, i.modifiers.command));
                if let Some(p) = pointer {
                    if (zoom - 1.0).abs() > 1e-3 {
                        let at = mapper.tx(p.x);
                        self.view = Some(zoom_view(mapper.v, at, f64::from(zoom), bounds));
                        out.view_changed = true;
                    } else if scroll_x.abs() > 0.0 && !cmd {
                        let dt = -f64::from(scroll_x) * mapper.ms_per_px();
                        self.view = Some(pan_view(mapper.v, dt, bounds));
                        out.view_changed = true;
                    }
                }
            }
            if resp.dragged_by(PointerButton::Secondary) {
                let dt = -f64::from(resp.drag_delta().x) * mapper.ms_per_px();
                self.view = Some(pan_view(mapper.v, dt, bounds));
                out.view_changed = true;
            }
            if resp.double_clicked() {
                self.view = None;
                out.view_changed = true;
                out.reset = true;
            }
            mapper.v = self.effective_view(tl);
            if resp.drag_started_by(PointerButton::Primary) {
                let origin = ui.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos());
                self.anchor =
                    origin.filter(|p| p.x >= mapper.x0 - 1.0 && p.x <= mapper.x1 + 1.0).map(|p| mapper.tx(p.x));
            }
            if resp.drag_stopped_by(PointerButton::Primary) {
                if let (Some(a), Some(p)) = (self.anchor, resp.interact_pointer_pos().or(resp.hover_pos())) {
                    let b = mapper.tx(p.x.clamp(mapper.x0, mapper.x1));
                    let (lo, hi) = (a.min(b).max(bounds.0), a.max(b).min(bounds.1));
                    if (hi - lo) / mapper.ms_per_px() >= 3.0 {
                        out.brushed = Some(TimeRange::new(lo as i64, hi as i64));
                    }
                }
                self.anchor = None;
            }
            if resp.clicked_by(PointerButton::Primary)
                && let Some(p) = resp.interact_pointer_pos()
                && p.x >= mapper.x0 - 4.0
                && p.x <= mapper.x1 + 4.0
            {
                let row = row_at(&lay, p.y - rect.top());
                let tol = PICK_TOLERANCE_PX * mapper.ms_per_px();
                self.picked = row.and_then(|r| pick_at(tl, r, mapper.tx(p.x), tol));
                out.picked = self.picked.is_some();
            }
        }

        // ---- painting
        let painter = ui.painter_at(rect);
        let row_rect = |y: f32, h: f32| {
            Rect::from_min_max(pos2(rect.left(), rect.top() + y), pos2(rect.right(), rect.top() + y + h))
        };
        for (row, y, h) in &lay.rows {
            let rr = row_rect(*y, *h);
            if !matches!(row, Row::Axis) {
                painter.rect_filled(
                    Rect::from_min_max(pos2(mapper.x0, rr.top()), pos2(mapper.x1, rr.bottom())),
                    3.0,
                    Theme::alpha(t.bg_raised, 150),
                );
                let name = match row {
                    Row::Metric(i) => tl.lanes.metrics.get(*i).map(lane_label).unwrap_or_default(),
                    r => row_name(*r).to_string(),
                };
                if stacked {
                    continue;
                }
                let label_rect = Rect::from_min_max(rr.min, pos2(rr.left() + LABEL_W - 6.0, rr.bottom()));
                let lp = painter.with_clip_rect(label_rect);
                let mut used = 0.0;
                if matches!(row, Row::Metric(_)) {
                    used = text_wrapped(
                        &lp,
                        pos2(label_rect.left(), label_rect.top() + 4.0),
                        &name,
                        FontId::proportional(theme::SIZE_BODY),
                        t.text_dim,
                        LABEL_W - 8.0,
                        2,
                    );
                } else {
                    text_trunc(
                        &lp,
                        pos2(label_rect.left(), label_rect.top() + (rr.height() - 14.0) / 2.0),
                        Align2::LEFT_TOP,
                        &name,
                        FontId::proportional(theme::SIZE_BODY),
                        t.text_dim,
                        LABEL_W - 8.0,
                    );
                }
                if let Row::Metric(i) = row
                    && let Some(lane) = tl.lanes.metrics.get(*i)
                {
                    let stats = lane.series.value().and_then(|s| s.stats.clone());
                    let unit = lane_unit(lane);
                    let st = match (lane.series.is_value(), stats.as_ref()) {
                        (true, Some(_)) => stat_text(stats.as_ref(), unit, opts.prefs),
                        (true, None) => "no samples in range".to_string(),
                        _ => String::new(),
                    };
                    for (k, line) in st.split(" \u{b7} ").enumerate() {
                        text_trunc(
                            &lp,
                            pos2(label_rect.left(), label_rect.top() + 8.0 + used + 13.0 * k as f32),
                            Align2::LEFT_TOP,
                            line,
                            FontId::proportional(theme::SIZE_CAPTION),
                            t.text_faint,
                            LABEL_W - 8.0,
                        );
                    }
                }
            }
        }
        self.paint_axis(&painter, &mapper, rect.left(), row_rect(lay.rows[0].1, lay.rows[0].2), &t);
        for (row, y, h) in &lay.rows {
            let lane_rect = Rect::from_min_max(pos2(mapper.x0, rect.top() + *y), pos2(mapper.x1, rect.top() + *y + *h));
            let clipped = painter.with_clip_rect(lane_rect);
            match row {
                Row::Axis => {}
                Row::Recording => paint_recording(&clipped, tl, &mapper, lane_rect, &th),
                Row::Tests => paint_tests(&clipped, tl, &lay.test_rows, &mapper, lane_rect, &th),
                Row::Events => paint_events(&clipped, tl, &mapper, lane_rect, &th, opts.events_empty),
                Row::Services => paint_services(&clipped, tl, &mapper, lane_rect, &th),
                Row::Notes => paint_notes(&clipped, tl, &mapper, lane_rect, &th),
                Row::Metric(i) => {
                    if let Some(lane) = tl.lanes.metrics.get(*i) {
                        let outer = Rect::from_min_max(
                            pos2(rect.left() + label_w, lane_rect.top()),
                            pos2(rect.right(), lane_rect.bottom()),
                        );
                        paint_metric(ui, lane, *i, outer, &mapper, opts, &th);
                    }
                }
            }
        }
        // boot rules, markers, selection and hover cursor go over everything
        for b in &tl.lanes.boots {
            let x = mapper.sx(b.at.wall_ms as f64);
            if x >= mapper.x0 && x <= mapper.x1 {
                dashed_vline(
                    &painter,
                    x,
                    rect.top() + AXIS_H,
                    rect.bottom(),
                    Stroke::new(1.0, Theme::alpha(t.text_dim, 150)),
                );
            }
        }
        for n in &tl.lanes.annotations {
            let x = mapper.sx(n.at.wall_ms as f64);
            if x >= mapper.x0 && x <= mapper.x1 {
                painter.line_segment(
                    [pos2(x, rect.top() + AXIS_H), pos2(x, rect.bottom())],
                    Stroke::new(1.0, Theme::alpha(t.accent, 50)),
                );
            }
        }
        if let Some((ms, label)) = opts.marker {
            let x = mapper.sx(ms as f64);
            if x >= mapper.x0 && x <= mapper.x1 {
                painter.line_segment(
                    [pos2(x, rect.top() + AXIS_H - 4.0), pos2(x, rect.bottom())],
                    Stroke::new(1.5, t.warn),
                );
                let (anchor, al) = if x > mapper.x1 - 150.0 {
                    (pos2(x - 4.0, rect.top() + lay.rows[1].1 + 3.0), Align2::RIGHT_TOP)
                } else {
                    (pos2(x + 4.0, rect.top() + lay.rows[1].1 + 3.0), Align2::LEFT_TOP)
                };
                painter.text(anchor, al, label, FontId::proportional(theme::SIZE_CAPTION), t.text);
            }
        }
        let band = |painter: &egui::Painter, a: f64, b: f64, strong: bool| {
            let (xa, xb) = (mapper.sx(a).clamp(mapper.x0, mapper.x1), mapper.sx(b).clamp(mapper.x0, mapper.x1));
            if xb - xa < 0.5 {
                return;
            }
            let r = Rect::from_min_max(pos2(xa, rect.top() + AXIS_H), pos2(xb, rect.bottom()));
            painter.rect_filled(r, 0.0, Theme::alpha(t.accent, if strong { 46 } else { 30 }));
            painter.line_segment([r.left_top(), r.left_bottom()], Stroke::new(1.0, t.accent));
            painter.line_segment([r.right_top(), r.right_bottom()], Stroke::new(1.0, t.accent));
        };
        if let Some(sel) = opts.selection {
            band(&painter, sel.start_ms as f64, sel.end_ms as f64, false);
        }
        if resp.dragged_by(PointerButton::Primary)
            && let (Some(a), Some(p)) = (self.anchor, resp.interact_pointer_pos())
        {
            band(&painter, a, mapper.tx(p.x.clamp(mapper.x0, mapper.x1)), true);
        }
        if let Some(p) = &self.picked {
            let x = mapper.sx(p.at_ms() as f64);
            if x >= mapper.x0 && x <= mapper.x1 {
                painter.line_segment(
                    [pos2(x, rect.top() + AXIS_H), pos2(x, rect.bottom())],
                    Stroke::new(1.5, Theme::alpha(t.text, 200)),
                );
            }
        }
        if stacked {
            paint_strips(&painter, tl, &lay, rect, opts.prefs, &t);
        }
        if opts.interactive
            && let Some(p) = resp.hover_pos()
            && p.x >= mapper.x0
            && p.x <= mapper.x1
        {
            painter.line_segment(
                [pos2(p.x, rect.top() + AXIS_H), pos2(p.x, rect.bottom())],
                Stroke::new(1.0, Theme::alpha(t.text_dim, 140)),
            );
            let row = row_at(&lay, p.y - rect.top());
            let at = mapper.tx(p.x);
            let tol = PICK_TOLERANCE_PX * mapper.ms_per_px();
            let prefs = opts.prefs;
            if let Some(row) = row {
                resp.clone().on_hover_ui_at_pointer(|ui| {
                    for (i, line) in describe_at(tl, row, at, tol, prefs).iter().enumerate() {
                        if i == 0 {
                            ui.label(egui::RichText::new(line).monospace().color(t.text_dim));
                        } else {
                            ui.label(line);
                        }
                    }
                });
            }
        }
        out
    }

    fn paint_axis(&self, painter: &egui::Painter, m: &Mapper, left: f32, rr: Rect, t: &Tokens) {
        let step = time_tick_step_ms(m.v.1 - m.v.0, (((m.x1 - m.x0) / 110.0) as usize).max(2));
        let mut tick = (m.v.0 / step).ceil() * step;
        let mut n = 0;
        let font = FontId::proportional(theme::SIZE_CAPTION);
        while tick <= m.v.1 && n < 80 {
            let x = m.sx(tick);
            painter.line_segment([pos2(x, rr.bottom() - 4.0), pos2(x, rr.bottom())], Stroke::new(1.0, t.text_faint));
            painter.text(
                // the outermost labels move inwards rather than being cut off
                pos2(x.clamp(left + TICK_HALF_W + 4.0, m.x1 - TICK_HALF_W), rr.bottom() - 6.0),
                Align2::CENTER_BOTTOM,
                format_utc_clock(tick as i64),
                font.clone(),
                t.text_faint,
            );
            tick += step;
            n += 1;
        }
        painter.text(pos2(rr.left(), rr.bottom() - 6.0), Align2::LEFT_BOTTOM, "UTC", font, t.text_faint);
        painter.line_segment([pos2(m.x0, rr.bottom()), pos2(m.x1, rr.bottom())], Stroke::new(1.0, t.line));
    }
}

/// The lane names of the stacked layout, each above its lane, on a patch of the page colour so that the rules
/// crossing the stack do not run through the words.
fn paint_strips(p: &egui::Painter, tl: &Timeline, lay: &Layout, rect: Rect, prefs: UnitPrefs, t: &Tokens) {
    let line = |y: f32, text: &str, font: FontId, color: Color32| {
        let mut job = LayoutJob::simple_singleline(text.to_string(), font, color);
        job.wrap = TextWrapping::truncate_at_width(rect.width());
        let galley = p.layout_job(job);
        let at = pos2(rect.left(), rect.top() + y);
        p.rect_filled(Rect::from_min_size(at, galley.size() + vec2(4.0, 0.0)), 2.0, t.bg_window);
        p.galley(at, galley, color);
    };
    let body = FontId::proportional(theme::SIZE_BODY);
    for (row, y, _) in &lay.rows {
        match row {
            Row::Axis => {}
            Row::Metric(i) => {
                let Some(lane) = tl.lanes.metrics.get(*i) else { continue };
                line(y - GRAPH_STRIP_H + 1.0, &lane_label(lane), body.clone(), t.text_dim);
                if lane.series.is_value() {
                    let stats = lane.series.value().and_then(|s| s.stats.clone());
                    let text = if stats.is_some() {
                        stat_text(stats.as_ref(), lane_unit(lane), prefs)
                    } else {
                        "no samples in range".to_string()
                    };
                    line(y - 13.0, &text, FontId::proportional(theme::SIZE_CAPTION), t.text_faint);
                }
            }
            r => line(y - STRIP_H, row_name(*r), body.clone(), t.text_dim),
        }
    }
}

fn paint_recording(p: &egui::Painter, tl: &Timeline, m: &Mapper, lane: Rect, th: &Theme) {
    let t = th.tokens;
    if tl.lanes.recording.is_empty() {
        p.text(
            lane.left_center() + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            "recording state unknown",
            FontId::proportional(theme::SIZE_CAPTION),
            t.text_faint,
        );
        return;
    }
    for s in &tl.lanes.recording {
        let (xa, xb) = (m.sx(s.range.start_ms as f64).max(m.x0), m.sx(s.range.end_ms as f64).min(m.x1));
        if xb <= xa {
            continue;
        }
        let r = Rect::from_min_max(pos2(xa, lane.top() + 3.0), pos2(xb.max(xa + 1.0), lane.bottom() - 3.0));
        match &s.state {
            RecordingState::Recording => {
                p.rect_filled(r, 2.0, Theme::alpha(t.accent_2, 90));
            }
            RecordingState::Gap { .. } => {
                hatched(p, r.expand2(vec2(0.0, 1.0)), t.warn, 40);
                if r.width() > 40.0 {
                    p.text(
                        r.center(),
                        Align2::CENTER_CENTER,
                        "gap",
                        FontId::proportional(theme::SIZE_CAPTION),
                        t.text_dim,
                    );
                }
            }
            RecordingState::NotRecorded { .. } => {
                hatched(p, r.expand2(vec2(0.0, 1.0)), t.text_faint, 30);
                if r.width() > 80.0 {
                    p.text(
                        r.center(),
                        Align2::CENTER_CENTER,
                        "not recorded",
                        FontId::proportional(theme::SIZE_CAPTION),
                        t.text_dim,
                    );
                }
            }
        }
    }
}

fn hatched(p: &egui::Painter, r: Rect, color: Color32, fill_alpha: u8) {
    p.rect_filled(r, 0.0, Theme::alpha(color, fill_alpha));
    for l in hatch_lines(r, 7.0) {
        p.line_segment(l, Stroke::new(1.0, Theme::alpha(color, 120)));
    }
    p.rect_stroke(r, 0.0, Stroke::new(1.0, Theme::alpha(color, 150)), egui::StrokeKind::Inside);
}

fn paint_tests(p: &egui::Painter, tl: &Timeline, rows: &[usize], m: &Mapper, lane: Rect, th: &Theme) {
    let t = th.tokens;
    if tl.lanes.tests.is_empty() {
        p.text(
            lane.left_center() + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            "no tests in this range",
            FontId::proportional(theme::SIZE_CAPTION),
            t.text_faint,
        );
        return;
    }
    for (b, row) in tl.lanes.tests.iter().zip(rows) {
        let (xa, xb) = (m.sx(b.range.start_ms as f64), m.sx(b.range.end_ms as f64));
        if xb < m.x0 || xa > m.x1 {
            continue;
        }
        let y = lane.top() + 3.0 + TEST_ROW_H * (*row).min(7) as f32;
        let r =
            Rect::from_min_max(pos2(xa.max(m.x0), y), pos2(xb.min(m.x1).max(xa.max(m.x0) + 3.0), y + TEST_ROW_H - 3.0));
        let (color, _) = match b.state {
            TestState::Running => (t.accent, false),
            _ => verdict_style(&b.verdict, th),
        };
        match b.state {
            TestState::Finished => {
                p.rect_filled(r, 3.0, Theme::alpha(color, 70));
                p.rect_stroke(r, 3.0, Stroke::new(1.2, color), egui::StrokeKind::Inside);
            }
            TestState::Running => {
                p.rect_filled(r, 3.0, Theme::alpha(color, 40));
                p.rect_stroke(r, 3.0, Stroke::new(1.2, color), egui::StrokeKind::Inside);
            }
            TestState::Unfinished => {
                hatched(p, r, color, 36);
                // a torn right edge: the recording ended while the test was running
                let x = r.right();
                let mut pts = Vec::new();
                let n = 4;
                for i in 0..=n {
                    let yy = r.top() + r.height() * i as f32 / n as f32;
                    pts.push(pos2(x - if i % 2 == 0 { 3.0 } else { 0.0 }, yy));
                }
                p.add(Shape::line(pts, Stroke::new(1.5, color)));
            }
        }
        if b.error_count > 0 {
            p.circle_filled(pos2(r.right().min(m.x1 - 4.0) - 5.0, r.center().y), 2.5, t.crit);
        }
        if r.width() > 36.0 {
            let name = b.name.as_deref().map_or_else(|| "test".to_string(), |n| sanitize_inline(n, 40));
            text_trunc(
                &p.with_clip_rect(r),
                pos2(r.left() + 5.0, r.center().y),
                Align2::LEFT_CENTER,
                &name,
                FontId::proportional(theme::SIZE_CAPTION),
                t.text,
                r.width() - 14.0,
            );
        }
    }
}

fn severity_height(s: Severity) -> f32 {
    match s {
        Severity::Emergency | Severity::Alert | Severity::Critical | Severity::Error => 28.0,
        Severity::Warning => 20.0,
        Severity::Notice => 14.0,
        Severity::Info => 10.0,
        Severity::Debug => 7.0,
    }
}

fn paint_events(p: &egui::Painter, tl: &Timeline, m: &Mapper, lane: Rect, th: &Theme, empty: &str) {
    let t = th.tokens;
    let ev = &tl.lanes.events;
    let base = lane.bottom() - 4.0;
    let whole = m.v.0 <= tl.range.start_ms as f64 && m.v.1 >= tl.range.end_ms as f64;
    if ev.total == 0 {
        p.text(
            lane.left_center() + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            empty,
            FontId::proportional(theme::SIZE_CAPTION),
            t.text_faint,
        );
        return;
    }
    if ev.mode == EventLaneMode::Density {
        let max = ev.density.iter().map(|b| b.total).max().unwrap_or(1).max(1) as f32;
        for b in &ev.density {
            if b.total == 0 {
                continue;
            }
            let (xa, xb) = (m.sx(b.range.start_ms as f64), m.sx(b.range.end_ms as f64));
            if xb < m.x0 || xa > m.x1 {
                continue;
            }
            let worst = (0..8u8)
                .find(|i| b.by_severity.get(usize::from(*i)).copied().unwrap_or(0) > 0)
                .and_then(Severity::from_syslog)
                .unwrap_or(Severity::Info);
            let h = 3.0 + (b.total as f32 / max).sqrt() * (lane.height() - 10.0);
            let r = Rect::from_min_max(pos2(xa.max(m.x0), base - h), pos2(xb.min(m.x1).max(xa.max(m.x0) + 1.5), base));
            p.rect_filled(r, 1.0, Theme::alpha(severity_color(worst, th), 190));
        }
        // zoomed in, the count of everything that was read would not be what is drawn
        let text = if whole {
            format!("{} events, density view: zoom in for ticks", ev.total)
        } else {
            "density view: zoom in for ticks".to_string()
        };
        corner_note(p, pos2(m.x1 - 4.0, lane.top() + 2.0), text, th);
    }
    for e in &ev.ticks {
        let x = m.sx(e.at.wall_ms as f64);
        if x < m.x0 || x > m.x1 {
            continue;
        }
        let w = if e.severity.is_at_least(Severity::Error) { 2.0 } else { 1.5 };
        p.line_segment(
            [pos2(x, base), pos2(x, base - severity_height(e.severity))],
            Stroke::new(w, severity_color(e.severity, th)),
        );
    }
    if ev.mode == EventLaneMode::Ticks {
        // the number of events in the time on screen, like the headline above the lanes
        let shown = if whole {
            ev.total
        } else {
            ev.ticks.iter().filter(|e| (m.v.0..=m.v.1).contains(&(e.at.wall_ms as f64))).count() as u64
        };
        let noun = if shown == 1 { "event" } else { "events" };
        let text = if ev.truncated {
            format!("{shown} {noun} (stopped at the read limit)")
        } else {
            format!("{shown} {noun}")
        };
        corner_note(p, pos2(m.x1 - 4.0, lane.top() + 2.0), text, th);
    }
}

/// A note in the top right corner of a lane, on a plate of its own so that the marks behind it do not run
/// through the letters.
fn corner_note(p: &egui::Painter, at: egui::Pos2, text: String, th: &Theme) {
    let galley = p.layout_no_wrap(text, FontId::proportional(theme::SIZE_CAPTION), th.tokens.text_dim);
    let rect = Align2::RIGHT_TOP.anchor_size(at, galley.size());
    p.rect_filled(rect.expand2(vec2(3.0, 0.0)), 3.0, th.tokens.bg_panel);
    p.galley(rect.min, galley, th.tokens.text_dim);
}

fn paint_services(p: &egui::Painter, tl: &Timeline, m: &Mapper, lane: Rect, th: &Theme) {
    let t = th.tokens;
    if tl.lanes.services.is_empty() {
        p.text(
            lane.left_center() + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            "no service changes",
            FontId::proportional(theme::SIZE_CAPTION),
            t.text_faint,
        );
        return;
    }
    for s in &tl.lanes.services {
        let x = m.sx(s.at.wall_ms as f64);
        if x < m.x0 || x > m.x1 {
            continue;
        }
        let c = lane.center().y;
        let color = if s.to.to_ascii_lowercase().contains("fail") { t.crit } else { t.info };
        p.add(Shape::convex_polygon(
            vec![pos2(x, c - 5.0), pos2(x + 4.0, c), pos2(x, c + 5.0), pos2(x - 4.0, c)],
            color,
            Stroke::NONE,
        ));
    }
}

fn paint_notes(p: &egui::Painter, tl: &Timeline, m: &Mapper, lane: Rect, th: &Theme) {
    let t = th.tokens;
    if tl.lanes.annotations.is_empty() {
        p.text(
            lane.left_center() + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            "no notes",
            FontId::proportional(theme::SIZE_CAPTION),
            t.text_faint,
        );
        return;
    }
    for n in &tl.lanes.annotations {
        let x = m.sx(n.at.wall_ms as f64);
        if x < m.x0 || x > m.x1 {
            continue;
        }
        let c = lane.center().y;
        p.add(Shape::convex_polygon(
            vec![pos2(x - 4.5, c - 5.0), pos2(x + 4.5, c - 5.0), pos2(x, c + 5.0)],
            t.accent,
            Stroke::NONE,
        ));
        text_trunc(
            p,
            pos2(x + 7.0, c),
            Align2::LEFT_CENTER,
            &sanitize_inline(&n.text, 60),
            FontId::proportional(theme::SIZE_CAPTION),
            t.text_dim,
            (m.x1 - x - 10.0).min(260.0),
        );
    }
}

fn paint_metric(
    ui: &mut Ui,
    lane: &MetricLane,
    idx: usize,
    outer: Rect,
    m: &Mapper,
    opts: &LaneOptions<'_>,
    th: &Theme,
) {
    let t = th.tokens;
    let color = th.series_color(series_kind_of(lane.metric.as_str()));
    match graph_series(lane, color) {
        Some((series, gap_ms)) => {
            let unit = lane_unit(lane);
            let mut child =
                ui.new_child(egui::UiBuilder::new().max_rect(outer).layout(egui::Layout::top_down(egui::Align::Min)));
            child.set_clip_rect(outer.intersect(ui.clip_rect()));
            let label = format!("{} graph", lane_label(lane));
            TimeGraph::new(("timeline-metric", opts.id, idx), &label, &series, m.v)
                .height(outer.height())
                .y_axis(y_axis_for(unit))
                .gap_threshold_ms(gap_ms)
                .interactive(false)
                .x_labels(XLabels::Utc)
                .prefs(opts.prefs)
                .show(&mut child);
        }
        None => {
            let miss = lane_missing(lane);
            let st = describe_missing(&miss, &StateHints::thing(&sanitize_inline(lane.metric.as_str(), 60)));
            let r = Rect::from_min_max(pos2(m.x0, outer.top()), pos2(m.x1, outer.bottom() - 18.0));
            let mut child = ui.new_child(
                egui::UiBuilder::new().max_rect(r.shrink(6.0)).layout(egui::Layout::top_down(egui::Align::Min)),
            );
            child.add_space((r.height() / 2.0 - 16.0).max(0.0));
            state_label(&mut child, &st);
            if !miss.detail.is_empty() {
                child.label(
                    egui::RichText::new(sanitize_inline(&miss.detail, 140))
                        .size(theme::SIZE_CAPTION)
                        .color(t.text_faint),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: (f64, f64) = (0.0, 10_000_000.0);

    #[test]
    fn zooming_keeps_the_anchor_and_stays_inside_the_bounds() {
        let v = (1_000_000.0, 2_000_000.0);
        let z = zoom_view(v, 1_500_000.0, 2.0, B);
        assert!((z.1 - z.0 - 500_000.0).abs() < 1.0);
        assert!(((z.0 + z.1) / 2.0 - 1_500_000.0).abs() < 1.0, "the centre stays put: {z:?}");
        let z = zoom_view((0.0, 1_000_000.0), 0.0, 0.5, B);
        assert_eq!(z.0, 0.0, "zooming out at the left edge does not go before the bounds");
        assert!((z.1 - 2_000_000.0).abs() < 1.0);
        let z = zoom_view(v, 1_500_000.0, 1e-9, B);
        assert!(z.0 >= B.0 && z.1 <= B.1 && z.1 - z.0 <= B.1 - B.0 + 1.0, "never wider than the bounds: {z:?}");
        let z = zoom_view(v, 1_500_000.0, 1e12, B);
        assert!((z.1 - z.0 - MIN_SPAN_MS).abs() < 1.0, "never narrower than the minimum span");
    }

    #[test]
    fn hostile_factors_are_ignored() {
        let v = (1_000.0, 100_000.0);
        for f in [f64::NAN, f64::INFINITY, -3.0, 0.0] {
            let z = zoom_view(v, 5_000.0, f, B);
            assert!(z.0.is_finite() && z.1.is_finite() && z.1 > z.0, "factor {f}: {z:?}");
        }
        assert_eq!(pan_view(v, f64::NAN, B), v);
    }

    #[test]
    fn panning_is_clamped_to_the_bounds() {
        let v = (1_000.0, 101_000.0);
        let p = pan_view(v, -50_000.0, B);
        assert_eq!(p, (0.0, 100_000.0));
        let p = pan_view((9_900_000.0, 9_990_000.0), 500_000.0, B);
        assert_eq!(p.1, B.1);
        assert!((p.1 - p.0 - 90_000.0).abs() < 1.0);
    }

    #[test]
    fn overlapping_bars_get_their_own_rows() {
        let rows = pack_rows(&[(0, 10), (5, 15), (10, 20), (12, 14)]);
        assert_eq!(rows[0], 0);
        assert_eq!(rows[1], 1, "overlaps the first");
        assert_eq!(rows[2], 0, "starts when the first ends");
        assert_eq!(rows[3], 2, "overlaps rows 0 and 1");
        assert!(pack_rows(&[]).is_empty());
        let same = pack_rows(&[(5, 5), (5, 5)]);
        assert_ne!(same[0], same[1], "empty bars at the same instant still do not share a row");
    }

    #[test]
    fn metric_kinds_follow_the_id() {
        use theme::SeriesKind as K;
        assert_eq!(series_kind_of("cpu.total.util"), K::Cpu);
        assert_eq!(series_kind_of("gpu.0.temp"), K::Temperature);
        assert_eq!(series_kind_of("gpu.0.vram.used"), K::Vram);
        assert_eq!(series_kind_of("gpu.0.util"), K::Gpu);
        assert_eq!(series_kind_of("mem.used"), K::Ram);
        assert_eq!(series_kind_of("net.enp5s0.rx_bps"), K::Network);
        assert_eq!(series_kind_of("disk.nvme0n1.util"), K::Disk);
    }
}
