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
//! No rule is drawn through a text: each one stops above it and goes on below.
//!
//! Gestures: primary drag brushes a range, `Ctrl`+scroll zooms around the pointer, horizontal scroll or a
//! secondary drag pans, a double click resets, a click picks the item under the pointer.

use crate::theme::{self, Theme, Tokens};
use crate::units::{UnitPrefs, format_utc_clock, format_utc_datetime, format_value};
use crate::widgets::chips::{count, severity_color, stat_text, verdict_style, verdict_text};
use crate::widgets::graph::{GraphPoint, GraphSeries, TimeGraph, XLabels, YAxis, hatch_lines, time_tick_step_ms};
use crate::widgets::reading::DataState;
use crate::widgets::reading::describe_state;
use crate::widgets::{StateHints, describe_missing, sanitize_inline, state_label};
use egui::text::{LayoutJob, TextWrapping};
use egui::{Align2, Color32, FontId, Galley, PointerButton, Pos2, Rect, Sense, Shape, Stroke, Ui, pos2, vec2};
use hypsicare_analyze::query::TestState;
use hypsicare_analyze::timeline::{
    AnnotationMark, BootMark, EventLaneMode, EventTick, MetricLane, RecordingSpan, RecordingState, ServiceMark,
    TestBar, Timeline,
};
use hypsicare_core::{EventOrigin, Missing, Reading, Severity, TimeRange, Unavailable, Unit};
use hypsicare_store::{Bucket, BucketStatus};
use std::ops::Range;
use std::sync::Arc;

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
/// Height of a metric lane without a value: two lines of its name, or one line when the name is above it.
const EMPTY_H: f32 = 40.0;
const EMPTY_STACKED_H: f32 = 24.0;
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
    /// Another item was picked this frame, or none any more.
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
    /// Which metric lanes have something to draw.
    drawn: Vec<bool>,
}

/// The most lines of tests; what would go below shares the last one.
const TEST_LINES: usize = 8;

impl Layout {
    /// The tests on the line at `dy` from the top of the stack.
    fn tests_at<'a>(&self, tl: &'a Timeline, dy: f32) -> Vec<&'a TestBar> {
        let top = self.rows.iter().find(|r| r.0 == Row::Tests).map_or(0.0, |r| r.1 + 3.0);
        let line = ((dy - top) / TEST_ROW_H).max(0.0) as usize;
        let on_line = |r: &usize| (*r).min(TEST_LINES - 1) == line;
        tl.lanes.tests.iter().zip(&self.test_rows).filter(|(_, r)| on_line(r)).map(|(b, _)| b).collect()
    }
}

/// `true` when a metric lane holds a value to draw.
fn has_values(lane: &MetricLane) -> bool {
    lane.series
        .value()
        .is_some_and(|s| s.series.buckets.iter().any(|b| b.stats.as_ref().is_some_and(|st| st.avg.is_finite())))
}

/// The height of a graph when the graphs of `tl` share the `room` that its lanes without a value leave.
pub(crate) fn graph_height(tl: &Timeline, room: f32) -> f32 {
    let drawn = tl.lanes.metrics.iter().filter(|m| has_values(m)).count();
    let empty = (tl.lanes.metrics.len() - drawn) as f32 * (EMPTY_H + 2.0);
    ((room - empty) / drawn.max(1) as f32).clamp(88.0, 160.0)
}

fn layout(tl: &Timeline, graph_h: f32, stacked: bool) -> Layout {
    let bars: Vec<(i64, i64)> = tl.lanes.tests.iter().map(|b| (b.range.start_ms, b.range.end_ms)).collect();
    let test_rows = pack_rows(&bars);
    let n_test_rows = test_rows.iter().copied().max().map_or(1, |m| m + 1).min(TEST_LINES);
    let drawn: Vec<bool> = tl.lanes.metrics.iter().map(has_values).collect();
    let mut rows = Vec::new();
    let mut y = 0.0;
    let mut push = |row: Row, h: f32, y: &mut f32| {
        if stacked {
            *y += match row {
                Row::Axis => 0.0,
                Row::Metric(i) if drawn[i] => GRAPH_STRIP_H,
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
    // a lane with nothing to draw stays small, so that it does not push the graphs off the page
    let empty_h = if stacked { EMPTY_STACKED_H } else { EMPTY_H };
    for (i, drawn) in drawn.iter().enumerate() {
        push(Row::Metric(i), if *drawn { graph_h } else { empty_h }, &mut y);
    }
    Layout { rows, total: y, test_rows, drawn }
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
            format!("{} without a value", crate::widgets::chips::count(b.missing, "sample", "samples")),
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

/// The colour kind of a metric lane: by its unit where that says what is measured (a drive's temperature need not
/// have "temp" in its id), else by its id.
fn lane_kind(lane: &MetricLane) -> theme::SeriesKind {
    match lane_unit(lane) {
        Unit::Celsius => theme::SeriesKind::Temperature,
        Unit::Watts => theme::SeriesKind::Power,
        Unit::Rpm => theme::SeriesKind::Fan,
        _ => series_kind_of(lane.metric.as_str()),
    }
}

/// The middle of a bucket, where its value is drawn.
fn bucket_mid(b: &Bucket) -> f64 {
    (b.start_ms as f64 + b.end_ms.max(b.start_ms) as f64) / 2.0
}

/// Mean, smallest and largest sample of a bucket with values.
fn bucket_values(b: &Bucket) -> Option<[f64; 3]> {
    let st = b.stats.as_ref().filter(|st| st.avg.is_finite())?;
    let or_mean = |v: f64| if v.is_finite() { v } else { st.avg };
    Some([st.avg, or_mean(st.min), or_mean(st.max)])
}

/// When the buckets `run`, which hold no value, begin and end. A recorded gap has its own times, those of the
/// recording lane, and what follows the `last_sample` begins there; anything else ends with its buckets. Neither end
/// passes the point of the value beside it.
fn missing_edges(
    buckets: &[Bucket],
    run: &Range<usize>,
    recording: &[RecordingSpan],
    last_sample: Option<i64>,
) -> (f64, f64) {
    let (first, last) = (&buckets[run.start], &buckets[run.end - 1]);
    let gaps = |b: &Bucket| {
        let (from, to) = (b.start_ms, b.end_ms);
        let gap = b.status() == BucketStatus::Gap;
        recording
            .iter()
            .filter(move |s| gap && matches!(s.state, RecordingState::Gap { .. }))
            .map(|s| s.range)
            .filter(move |r| r.start_ms < to && r.end_ms > from)
    };
    let ends_in = run.start.checked_sub(1).map(|i| &buckets[i]);
    let start = last_sample
        .filter(|at| ends_in.is_some_and(|b| (b.start_ms..=b.end_ms).contains(at)))
        .or_else(|| gaps(first).map(|r| r.start_ms).min())
        .unwrap_or(first.start_ms) as f64;
    let end = gaps(last).map(|r| r.end_ms).max().unwrap_or(last.end_ms) as f64;
    let before = ends_in.map_or(first.start_ms as f64, bucket_mid);
    let after = buckets.get(run.end).map_or(last.end_ms as f64, bucket_mid);
    let start = start.max(before).min(after);
    (start, end.min(after).max(start))
}

/// The graph series of a metric lane, or `None` when no bucket holds a value. A value holds to the edge of a missing
/// stretch, so that the hatch begins and ends where the recording lane shows it.
fn graph_series(
    lane: &MetricLane,
    color: Color32,
    recording: &[RecordingSpan],
    last_sample: Option<i64>,
) -> Option<(Vec<GraphSeries>, f64)> {
    let s = lane.series.value()?;
    let buckets = &s.series.buckets;
    let (first, last) = (buckets.first()?, buckets.last()?);
    // the mean, the smallest and the largest value
    let mut lines: [Vec<GraphPoint>; 3] = Default::default();
    let put = |lines: &mut [Vec<GraphPoint>; 3], t: f64, v: Option<[f64; 3]>| {
        for (line, v) in lines.iter_mut().zip(v.into_iter().flatten()) {
            line.push(GraphPoint::value(t, v));
        }
    };
    put(&mut lines, first.start_ms as f64, bucket_values(first));
    let mut before = None;
    let mut i = 0;
    while i < buckets.len() {
        if let Some(v) = bucket_values(&buckets[i]) {
            put(&mut lines, bucket_mid(&buckets[i]), Some(v));
            before = Some(v);
            i += 1;
            continue;
        }
        let len = buckets[i..].iter().take_while(|b| bucket_values(b).is_none()).count();
        let run = i..i + len;
        let (start, end) = missing_edges(buckets, &run, recording, last_sample);
        let why = buckets[run.clone()].iter().find_map(|b| b.unavailable).unwrap_or(Unavailable::NotSampled);
        put(&mut lines, start, before);
        for line in &mut lines {
            line.extend([GraphPoint::missing(start, why), GraphPoint::missing(end, why)]);
        }
        i = run.end;
        put(&mut lines, end, buckets.get(i).and_then(bucket_values));
    }
    before?;
    put(&mut lines, last.end_ms.max(last.start_ms) as f64, bucket_values(last));
    let [avg, lo, hi] = lines;
    let faint = Theme::alpha(color, 90);
    let mut out = vec![GraphSeries::new(lane_label(lane), color, s.unit, avg).filled()];
    if buckets.iter().any(|b| b.stats.as_ref().is_some_and(|st| st.n > 1)) {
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

    /// `true` for an x inside the plot.
    fn shows(&self, x: f32) -> bool {
        x >= self.x0 && x <= self.x1
    }

    /// `true` when the time on screen was read, give or take what a live recording grew since: only then can a lane
    /// without marks say that there are none.
    fn is_read(&self, read: TimeRange) -> bool {
        let slack = (self.v.1 - self.v.0) * 0.02;
        read.start_ms as f64 <= self.v.0 + slack && read.end_ms as f64 >= self.v.1 - slack
    }

    fn ms_per_px(&self) -> f64 {
        (self.v.1 - self.v.0) / f64::from((self.x1 - self.x0).max(1.0))
    }
}

/// `text` on one line, cut with an ellipsis at `max_w`; `None` when there is no room for it.
fn one_line(p: &egui::Painter, text: &str, font: FontId, color: Color32, max_w: f32) -> Option<Arc<Galley>> {
    if max_w < 8.0 || text.is_empty() {
        return None;
    }
    let mut job = LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = TextWrapping::truncate_at_width(max_w);
    Some(p.layout_job(job))
}

fn text_trunc(painter: &egui::Painter, pos: Pos2, align: Align2, text: &str, font: FontId, color: Color32, max_w: f32) {
    if let Some(galley) = one_line(painter, text, font, color, max_w) {
        painter.galley(align.anchor_size(pos, galley.size()).min, galley, color);
    }
}

/// `text` wrapped to at most `max_rows` rows of width `max_w`.
fn wrapped(p: &egui::Painter, text: &str, font: FontId, color: Color32, max_w: f32, max_rows: usize) -> Arc<Galley> {
    let mut job = LayoutJob::simple(text.to_string(), font, color, max_w);
    job.wrap = TextWrapping { max_width: max_w, max_rows, break_anywhere: false, overflow_character: Some('\u{2026}') };
    p.layout_job(job)
}

/// What a lane without marks says, at its left. Returns where it stands, like every text painter of a lane.
fn lane_note(p: &egui::Painter, lane: Rect, text: &str, th: &Theme) -> Option<Rect> {
    let color = th.tokens.text_faint;
    let galley = one_line(p, text, FontId::proportional(theme::SIZE_CAPTION), color, lane.width() - 12.0)?;
    let rect = Align2::LEFT_CENTER.anchor_size(lane.left_center() + vec2(6.0, 0.0), galley.size());
    p.galley(rect.min, galley, color);
    Some(rect)
}

/// Paints a text on a plate of its own, so that the marks and hatches behind it do not run through the letters.
fn plate(p: &egui::Painter, rect: Rect, galley: Arc<Galley>, th: &Theme) {
    p.rect_filled(rect.expand2(vec2(3.0, 0.0)), 3.0, th.tokens.bg_panel);
    p.galley(rect.min, galley, th.tokens.text_dim);
}

/// A caption-sized text for a [`plate`].
fn plate_text(p: &egui::Painter, text: String, th: &Theme) -> Arc<Galley> {
    p.layout_no_wrap(text, FontId::proportional(theme::SIZE_CAPTION), th.tokens.text_dim)
}

/// Where a text of `size` stands beside a rule at `x` in `lane`: at its right, or at its left where the right side
/// has no room or is `taken`; `None` when neither side is free.
fn beside(x: f32, lane: Rect, size: egui::Vec2, taken: &[Rect]) -> Option<Rect> {
    let top = lane.center().y - size.y / 2.0;
    [x + 7.0, x - 7.0 - size.x].into_iter().map(|left| Rect::from_min_size(pos2(left, top), size)).find(|r| {
        r.left() >= lane.left() + 3.0
            && r.right() <= lane.right() - 3.0
            && !taken.iter().any(|t| t.expand2(vec2(6.0, 0.0)).intersects(*r))
    })
}

/// A vertical rule at `x` from `y0` to `y1`, left out where it would run through one of `texts`.
fn rule(p: &egui::Painter, x: f32, (y0, y1): (f32, f32), stroke: Stroke, dashed: bool, texts: &[Rect]) {
    for (mut y, end) in rule_pieces(x, (y0, y1), texts) {
        let (dash, step) = if dashed { (4.0, 8.0) } else { (end - y, end - y) };
        while y < end {
            p.line_segment([pos2(x, y), pos2(x, (y + dash).min(end))], stroke);
            y += step;
        }
    }
}

/// The pieces of a [`rule`]: what is left of `y0..y1` without the heights of the `texts` at `x`.
fn rule_pieces(x: f32, (y0, y1): (f32, f32), texts: &[Rect]) -> Vec<(f32, f32)> {
    let crossed = |r: &&Rect| x >= r.left() - 2.0 && x <= r.right() + 2.0;
    let mut cuts: Vec<(f32, f32)> = texts.iter().filter(crossed).map(|r| (r.top(), r.bottom())).collect();
    cuts.sort_by(|a, b| a.0.total_cmp(&b.0));
    cuts.push((y1, y1));
    let mut out = Vec::new();
    let mut y = y0;
    for (top, bottom) in cuts {
        let end = top.min(y1);
        if end > y {
            out.push((y, end));
        }
        y = y.max(bottom);
    }
    out
}

/// The row at vertical offset `dy` from the top of the stack.
fn row_at(l: &Layout, dy: f32) -> Option<Row> {
    l.rows.iter().find(|(_, y, h)| dy >= *y && dy < *y + *h + 2.0).map(|(r, _, _)| *r)
}

/// What the pointer is over, as lines for a tooltip. `tests` are the ones on the line under it.
fn describe_at(tl: &Timeline, row: Row, tests: &[&TestBar], t: f64, tol_ms: f64, prefs: UnitPrefs) -> Vec<String> {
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
            for b in tests.iter().filter(|b| b.range.contains(t as i64) || near(b.range.start_ms)) {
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
                    "{} in {} to {} UTC",
                    crate::widgets::chips::count(b.total, "event", "events"),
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
        out.push(boot_text(b));
    }
    out
}

/// A boot boundary by the last characters of its id.
fn boot_text(b: &BootMark) -> String {
    format!("boot \u{2026}{}", sanitize_inline(&b.label, 12))
}

/// `true` for a unit that went into a failed state. It is drawn and picked before the changes around it: a unit that
/// is started again at once would hide its failure.
fn is_failure(s: &ServiceMark) -> bool {
    s.to.to_ascii_lowercase().contains("fail")
}

fn test_line(b: &TestBar) -> String {
    let name = b.name.as_deref().map_or_else(|| "test".to_string(), |n| sanitize_inline(n, 60));
    let state = match b.state {
        TestState::Finished => String::new(),
        TestState::Running => " (may still be running)".to_string(),
        TestState::Unfinished => " (no result was recorded)".to_string(),
    };
    let verdict = if b.state == TestState::Running { "running".to_string() } else { verdict_text(&b.verdict) };
    format!("{name}: {verdict}{state}, {}", crate::widgets::chips::count(b.error_count, "error", "errors"))
}

/// The item at `t` in `row`, if any is within `tol_ms`. `tests` are the ones on the line under the pointer.
fn pick_at(tl: &Timeline, row: Row, tests: &[&TestBar], t: f64, tol_ms: f64) -> Option<Picked> {
    let near = |ms: i64| (ms as f64 - t).abs() <= tol_ms;
    let nearest = |it: Vec<(i64, Picked)>| {
        it.into_iter().min_by(|a, b| (a.0 as f64 - t).abs().total_cmp(&(b.0 as f64 - t).abs())).map(|p| p.1)
    };
    match row {
        Row::Tests => tests
            .iter()
            .find(|b| b.range.contains(t as i64))
            .or_else(|| tests.iter().find(|b| near(b.range.start_ms)))
            .map(|b| Picked::Test((*b).clone())),
        Row::Events => nearest(
            tl.lanes
                .events
                .ticks
                .iter()
                .filter(|e| near(e.at.wall_ms))
                .map(|e| (e.at.wall_ms, Picked::Event(e.clone())))
                .collect(),
        ),
        Row::Services => {
            let around = |failed: bool| {
                let changes = tl.lanes.services.iter().filter(|s| near(s.at.wall_ms) && is_failure(s) == failed);
                nearest(changes.map(|s| (s.at.wall_ms, Picked::Service(s.clone()))).collect())
            };
            around(true).or_else(|| around(false))
        }
        Row::Notes => nearest(
            tl.lanes
                .annotations
                .iter()
                .filter(|n| near(n.at.wall_ms))
                .map(|n| (n.at.wall_ms, Picked::Note(n.clone())))
                .collect(),
        ),
        Row::Axis | Row::Recording => nearest(
            tl.lanes
                .boots
                .iter()
                .filter(|b| near(b.at.wall_ms))
                .map(|b| (b.at.wall_ms, Picked::Boot(b.clone())))
                .collect(),
        ),
        Row::Metric(_) => None,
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
                let dy = p.y - rect.top();
                let tol = PICK_TOLERANCE_PX * mapper.ms_per_px();
                let tests = lay.tests_at(tl, dy);
                let picked = row_at(&lay, dy).and_then(|r| pick_at(tl, r, &tests, mapper.tx(p.x), tol));
                out.picked = picked != self.picked;
                self.picked = picked;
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
                if let Row::Metric(i) = row {
                    let font = FontId::proportional(theme::SIZE_BODY);
                    let galley = wrapped(&lp, &name, font, t.text_dim, LABEL_W - 8.0, 2);
                    used = galley.size().y;
                    // beside a graph at the top, with the statistics below; beside a state on its line
                    let above = if lay.drawn[*i] { 4.0 } else { (rr.height() - used) / 2.0 };
                    lp.galley(pos2(label_rect.left(), label_rect.top() + above), galley, t.text_dim);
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
                    && let Some(stats) = lane.series.value().and_then(|s| s.stats.as_ref())
                {
                    let st = stat_text(Some(stats), lane_unit(lane), opts.prefs);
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
        let at = |ms: i64| Some(mapper.sx(ms as f64)).filter(|x| mapper.shows(*x));
        let lane_at = |y: f32, h: f32| row_rect(y, h).with_min_x(mapper.x0).with_max_x(mapper.x1);
        let marker = opts.marker.and_then(|(ms, label)| Some((at(ms)?, label)));
        // everything written in the lanes; no rule is drawn through it
        let mut texts: Vec<Rect> = Vec::new();
        for (row, y, h) in &lay.rows {
            let lane_rect = lane_at(*y, *h);
            let clipped = painter.with_clip_rect(lane_rect);
            match row {
                Row::Axis => {}
                Row::Recording => paint_recording(&clipped, tl, &mapper, lane_rect, &th, marker, &mut texts),
                Row::Tests => paint_tests(&clipped, tl, &lay.test_rows, &mapper, lane_rect, &th, &mut texts),
                Row::Events => {
                    let empty = opts.events_empty;
                    paint_events(&clipped, tl, &mapper, lane_rect, &th, empty, marker.map(|m| m.0), &mut texts);
                }
                Row::Services => paint_services(&clipped, tl, &mapper, lane_rect, &th, &mut texts),
                Row::Notes => paint_notes(&clipped, tl, &mapper, lane_rect, &th, &mut texts),
                Row::Metric(i) => {
                    if let Some(lane) = tl.lanes.metrics.get(*i) {
                        let outer = lane_rect.with_min_x(rect.left() + label_w).with_max_x(rect.right());
                        texts.extend(paint_metric(ui, tl, lane, *i, outer, &mapper, opts, &th));
                    }
                }
            }
        }
        // boot rules, markers, selection and hover cursor go over everything but the texts
        let whole = (rect.top() + AXIS_H, rect.bottom());
        for x in tl.lanes.boots.iter().filter_map(|b| at(b.at.wall_ms)) {
            rule(&painter, x, whole, Stroke::new(1.0, Theme::alpha(t.text_dim, 150)), true, &texts);
        }
        for x in tl.lanes.annotations.iter().filter_map(|n| at(n.at.wall_ms)) {
            rule(&painter, x, whole, Stroke::new(1.0, Theme::alpha(t.accent, 50)), false, &texts);
        }
        if let Some((x, _)) = marker {
            rule(&painter, x, (whole.0 - 4.0, whole.1), Stroke::new(1.5, t.warn), false, &texts);
        }
        let band = |a: f64, b: f64, strong: bool| {
            let (xa, xb) = (mapper.sx(a).clamp(mapper.x0, mapper.x1), mapper.sx(b).clamp(mapper.x0, mapper.x1));
            if xb - xa < 0.5 {
                return;
            }
            let r = Rect::from_min_max(pos2(xa, whole.0), pos2(xb, whole.1));
            painter.rect_filled(r, 0.0, Theme::alpha(t.accent, if strong { 46 } else { 30 }));
            for x in [xa, xb] {
                rule(&painter, x, whole, Stroke::new(1.0, t.accent), false, &texts);
            }
        };
        if let Some(sel) = opts.selection {
            band(sel.start_ms as f64, sel.end_ms as f64, false);
        }
        if resp.dragged_by(PointerButton::Primary)
            && let (Some(a), Some(p)) = (self.anchor, resp.interact_pointer_pos())
        {
            band(a, mapper.tx(p.x.clamp(mapper.x0, mapper.x1)), true);
        }
        if let Some(x) = self.picked.as_ref().and_then(|p| at(p.at_ms())) {
            rule(&painter, x, whole, Stroke::new(1.5, Theme::alpha(t.text, 200)), false, &texts);
        }
        if opts.interactive
            && let Some(p) = resp.hover_pos()
            && mapper.shows(p.x)
        {
            rule(&painter, p.x, whole, Stroke::new(1.0, Theme::alpha(t.text_dim, 140)), false, &texts);
            let row = row_at(&lay, p.y - rect.top());
            let tests = lay.tests_at(tl, p.y - rect.top());
            let at = mapper.tx(p.x);
            let tol = PICK_TOLERANCE_PX * mapper.ms_per_px();
            let prefs = opts.prefs;
            if let Some(row) = row {
                resp.clone().on_hover_ui_at_pointer(|ui| {
                    for (i, line) in describe_at(tl, row, &tests, at, tol, prefs).iter().enumerate() {
                        if i == 0 {
                            ui.label(egui::RichText::new(line).monospace().color(t.text_dim));
                        } else {
                            ui.label(line);
                        }
                    }
                });
            }
        }
        if stacked {
            paint_strips(&painter, tl, &lay, rect, opts.prefs, &t);
        }
        if out.brushed.is_some() || out.view_changed || out.picked {
            // what a view says about them stands above the lanes and is drawn already
            ui.ctx().request_repaint();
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
                let strip = if lay.drawn[*i] { GRAPH_STRIP_H - 1.0 } else { STRIP_H };
                line(y - strip, &lane_label(lane), body.clone(), t.text_dim);
                if let Some(stats) = lane.series.value().and_then(|s| s.stats.as_ref()) {
                    let text = stat_text(Some(stats), lane_unit(lane), prefs);
                    line(y - 13.0, &text, FontId::proportional(theme::SIZE_CAPTION), t.text_faint);
                }
            }
            r => line(y - STRIP_H, row_name(*r), body.clone(), t.text_dim),
        }
    }
}

/// The recording lane with its labels: the gaps by name, the `marker`, and every boot beside its rule, where there
/// is room for it.
fn paint_recording(
    p: &egui::Painter,
    tl: &Timeline,
    m: &Mapper,
    lane: Rect,
    th: &Theme,
    marker: Option<(f32, &str)>,
    texts: &mut Vec<Rect>,
) {
    let t = th.tokens;
    if tl.lanes.recording.is_empty() {
        texts.extend(lane_note(p, lane, "recording state unknown", th));
        return;
    }
    let marker = marker.and_then(|(x, label)| {
        let galley = plate_text(p, label.to_string(), th);
        Some((beside(x, lane, galley.size(), &[])?, galley))
    });
    let mut taken: Vec<Rect> = marker.iter().map(|(r, _)| *r).collect();
    let mut gaps: Vec<Rect> = Vec::new();
    for s in &tl.lanes.recording {
        let (xa, xb) = (m.sx(s.range.start_ms as f64).max(m.x0), m.sx(s.range.end_ms as f64).min(m.x1));
        if xb <= xa {
            continue;
        }
        let r = Rect::from_min_max(pos2(xa, lane.top() + 3.0), pos2(xb.max(xa + 1.0), lane.bottom() - 3.0));
        let (name, color, fill) = match &s.state {
            RecordingState::Recording => {
                p.rect_filled(r, 2.0, Theme::alpha(t.accent_2, 90));
                continue;
            }
            RecordingState::Gap { .. } => ("gap", t.warn, 40),
            RecordingState::NotRecorded { .. } => ("not recorded", t.text_faint, 30),
        };
        hatched(p, r.expand2(vec2(0.0, 1.0)), color, fill);
        gaps.push(r);
        let galley = plate_text(p, name.to_string(), th);
        let at = Align2::CENTER_CENTER.anchor_size(r.center(), galley.size());
        if r.width() > galley.size().x + 16.0 && !taken.iter().any(|t| t.intersects(at)) {
            plate(p, at, galley, th);
            taken.push(at);
        }
    }
    if let Some((r, galley)) = marker {
        plate(p, r, galley, th);
    }
    let boots: Vec<(f32, &BootMark)> =
        tl.lanes.boots.iter().map(|b| (m.sx(b.at.wall_ms as f64), b)).filter(|(x, _)| m.shows(*x)).collect();
    // the label of a boot must not cover a gap or the rule of another boot either
    let mut blocked = gaps;
    blocked.extend(&taken);
    blocked.extend(boots.iter().map(|(x, _)| Rect::from_x_y_ranges(*x..=*x, lane.y_range())));
    for (x, b) in boots {
        let galley = plate_text(p, boot_text(b), th);
        if let Some(r) = beside(x, lane, galley.size(), &blocked) {
            plate(p, r, galley, th);
            blocked.push(r);
            taken.push(r);
        }
    }
    texts.extend(taken);
}

fn hatched(p: &egui::Painter, r: Rect, color: Color32, fill_alpha: u8) {
    p.rect_filled(r, 0.0, Theme::alpha(color, fill_alpha));
    for l in hatch_lines(r, 7.0) {
        p.line_segment(l, Stroke::new(1.0, Theme::alpha(color, 120)));
    }
    p.rect_stroke(r, 0.0, Stroke::new(1.0, Theme::alpha(color, 150)), egui::StrokeKind::Inside);
}

fn paint_tests(
    p: &egui::Painter,
    tl: &Timeline,
    rows: &[usize],
    m: &Mapper,
    lane: Rect,
    th: &Theme,
    texts: &mut Vec<Rect>,
) {
    let t = th.tokens;
    let mut any = false;
    for (b, row) in tl.lanes.tests.iter().zip(rows) {
        let (xa, xb) = (m.sx(b.range.start_ms as f64), m.sx(b.range.end_ms as f64));
        if xb < m.x0 || xa > m.x1 {
            continue;
        }
        any = true;
        let y = lane.top() + 3.0 + TEST_ROW_H * (*row).min(TEST_LINES - 1) as f32;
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
        let name = b.name.as_deref().map_or_else(|| "test".to_string(), |n| sanitize_inline(n, 40));
        let font = FontId::proportional(theme::SIZE_CAPTION);
        if r.width() > 36.0
            && let Some(galley) = one_line(p, &name, font, t.text, r.width() - 14.0)
        {
            let p = p.with_clip_rect(r);
            let at = Align2::LEFT_CENTER.anchor_size(pos2(r.left() + 5.0, r.center().y), galley.size());
            if b.state == TestState::Unfinished {
                p.rect_filled(at.expand2(vec2(3.0, 0.0)), 3.0, t.bg_panel);
            }
            p.galley(at.min, galley, t.text);
            texts.push(at);
        }
    }
    if !any && m.is_read(tl.range) {
        texts.extend(lane_note(p, lane, "no tests here", th));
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

/// The events lane. Its count stands in the top right corner, clear of the rule at `marker`.
#[allow(clippy::too_many_arguments)] // one lane with its place, its words and the texts it adds to
fn paint_events(
    p: &egui::Painter,
    tl: &Timeline,
    m: &Mapper,
    lane: Rect,
    th: &Theme,
    empty: &str,
    marker: Option<f32>,
    texts: &mut Vec<Rect>,
) {
    let ev = &tl.lanes.events;
    let base = lane.bottom() - 4.0;
    let whole = m.v.0 <= tl.range.start_ms as f64 && m.v.1 >= tl.range.end_ms as f64;
    let mut corner_note = |text: String| {
        let galley = plate_text(p, text, th);
        let corner = pos2(m.x1 - 4.0, lane.top() + 2.0);
        let mut r = Align2::RIGHT_TOP.anchor_size(corner, galley.size());
        if let Some(x) = marker.filter(|x| *x > r.left() - 6.0) {
            r = r.translate(vec2(x - 7.0 - r.right(), 0.0));
        }
        plate(p, r, galley, th);
        texts.push(r);
    };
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
        corner_note(text);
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
        if ev.truncated {
            corner_note(format!("{} (stopped at the read limit)", count(shown, "event", "events")));
        } else if shown > 0 {
            corner_note(count(shown, "event", "events"));
        } else if m.is_read(tl.range) {
            texts.extend(lane_note(p, lane, empty, th));
        }
    }
}

fn paint_services(p: &egui::Painter, tl: &Timeline, m: &Mapper, lane: Rect, th: &Theme, texts: &mut Vec<Rect>) {
    let t = th.tokens;
    let on_screen: Vec<(f32, bool)> =
        tl.lanes.services.iter().map(|s| (m.sx(s.at.wall_ms as f64), is_failure(s))).filter(|s| m.shows(s.0)).collect();
    if on_screen.is_empty() && m.is_read(tl.range) {
        texts.extend(lane_note(p, lane, "no service changes here", th));
    }
    let c = lane.center().y;
    // the failures last, on top of the start that follows them
    let changes = on_screen.iter().filter(|s| !s.1).chain(on_screen.iter().filter(|s| s.1));
    for (x, failure) in changes.copied() {
        let color = if failure { t.crit } else { t.info };
        p.add(Shape::convex_polygon(
            vec![pos2(x, c - 5.0), pos2(x + 4.0, c), pos2(x, c + 5.0), pos2(x - 4.0, c)],
            color,
            Stroke::NONE,
        ));
    }
}

fn paint_notes(p: &egui::Painter, tl: &Timeline, m: &Mapper, lane: Rect, th: &Theme, texts: &mut Vec<Rect>) {
    let t = th.tokens;
    let mut notes: Vec<(f32, &AnnotationMark)> =
        tl.lanes.annotations.iter().map(|n| (m.sx(n.at.wall_ms as f64), n)).filter(|(x, _)| m.shows(*x)).collect();
    notes.sort_by(|a, b| a.0.total_cmp(&b.0));
    if notes.is_empty() && m.is_read(tl.range) {
        texts.extend(lane_note(p, lane, "no notes here", th));
    }
    let c = lane.center().y;
    for (i, (x, n)) in notes.iter().enumerate() {
        let x = *x;
        p.add(Shape::convex_polygon(
            vec![pos2(x - 4.5, c - 5.0), pos2(x + 4.5, c - 5.0), pos2(x, c + 5.0)],
            t.accent,
            Stroke::NONE,
        ));
        // up to the next note, never over it
        let room = notes.get(i + 1).map_or(m.x1 - 3.0, |(next, _)| next - 6.0) - (x + 7.0);
        let font = FontId::proportional(theme::SIZE_CAPTION);
        if let Some(galley) = one_line(p, &sanitize_inline(&n.text, 60), font, t.text_dim, room.min(260.0)) {
            let at = Align2::LEFT_CENTER.anchor_size(pos2(x + 7.0, c), galley.size());
            p.galley(at.min, galley, t.text_dim);
            texts.push(at);
        }
    }
}

/// The graph of a metric lane, or its state and the reason on one line (then it returns where that stands).
#[allow(clippy::too_many_arguments)] // one lane with its place and the look of the whole stack
fn paint_metric(
    ui: &mut Ui,
    tl: &Timeline,
    lane: &MetricLane,
    idx: usize,
    outer: Rect,
    m: &Mapper,
    opts: &LaneOptions<'_>,
    th: &Theme,
) -> Option<Rect> {
    let t = th.tokens;
    let color = th.series_color(lane_kind(lane));
    match graph_series(lane, color, &tl.lanes.recording, opts.marker.map(|m| m.0)) {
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
            None
        }
        None => {
            let miss = lane_missing(lane);
            let st = describe_missing(&miss, &StateHints::thing(&sanitize_inline(lane.metric.as_str(), 60)));
            let r = Rect::from_min_max(pos2(m.x0 + 6.0, outer.top()), pos2(m.x1 - 6.0, outer.bottom()));
            let row = egui::Layout::left_to_right(egui::Align::Center);
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r).layout(row));
            // a drag that begins on the words brushes a range, as anywhere else in the lanes
            child.style_mut().interaction.selectable_labels = false;
            state_label(&mut child, &st);
            if !miss.detail.is_empty() {
                let why = egui::RichText::new(sanitize_inline(&miss.detail, 140));
                child.add(egui::Label::new(why.size(theme::SIZE_CAPTION).color(t.text_faint)).truncate());
            }
            // the row is as high as the lane, the words are not
            let line = child.text_style_height(&egui::TextStyle::Body) / 2.0;
            Some(Rect::from_x_y_ranges(child.min_rect().x_range(), r.center().y - line..=r.center().y + line))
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

    const NOW: i64 = 1_797_735_600_000;

    /// The live recording of the demo data with every metric it has.
    fn live() -> Timeline {
        let w = super::super::demo::World::new(NOW);
        let def = &w.defs()[0];
        let ids: Vec<_> = w.catalogue(def).into_iter().map(|c| c.id).collect();
        w.timeline(def, None, Some(Severity::Warning), &ids, 400, 120)
    }

    fn lane<'a>(tl: &'a Timeline, id: &str) -> &'a MetricLane {
        tl.lanes.metrics.iter().find(|l| l.metric.as_str() == id).unwrap_or_else(|| panic!("no lane {id}"))
    }

    #[test]
    fn the_unit_names_the_colour_before_the_id_does() {
        let tl = live();
        let nvme = lane(&tl, "hwmon.nvme.composite");
        assert_eq!(series_kind_of(nvme.metric.as_str()), theme::SeriesKind::Cpu, "the id alone says nothing");
        assert_eq!(lane_kind(nvme), theme::SeriesKind::Temperature);
        assert_eq!(lane_kind(lane(&tl, "cpu.total.util")), theme::SeriesKind::Cpu);
    }

    #[test]
    fn a_graph_breaks_where_the_recording_lane_shows_the_gap() {
        let tl = live();
        let gap = tl.lanes.recording.iter().find(|s| matches!(s.state, RecordingState::Gap { .. }));
        let gap = gap.map(|s| s.range).unwrap_or_else(|| panic!("the demo recording has a gap"));
        let cpu = lane(&tl, "cpu.total.util");
        let edges = |last_sample| {
            let Some((lines, _)) = graph_series(cpu, Color32::WHITE, &tl.lanes.recording, last_sample) else {
                panic!("the lane has values")
            };
            assert_eq!(lines.len(), 3, "the mean, the smallest and the largest value");
            for line in &lines {
                assert!(line.points.windows(2).all(|p| p[0].t <= p[1].t), "{} goes back in time", line.label);
            }
            let missing = lines[0].points.iter().filter(|p| p.v.is_none()).map(|p| p.t);
            missing.collect::<Vec<f64>>()
        };
        assert_eq!(edges(None), [gap.start_ms as f64, gap.end_ms as f64]);
        let buckets = &cpu.series.value().map(|s| s.series.buckets.clone()).unwrap_or_default();
        assert!(!buckets.iter().any(|b| b.start_ms == gap.start_ms), "or the test shows nothing");
    }

    #[test]
    fn what_follows_the_last_sample_begins_there() {
        let b = |start_ms: i64, v: Option<f64>| Bucket {
            start_ms,
            end_ms: start_ms + 10,
            stats: v.map(|v| hypsicare_store::BucketStats { min: v, avg: v, max: v, n: 1 }),
            missing: 0,
            unavailable: None,
            in_gap: false,
        };
        let buckets = [b(0, Some(1.0)), b(10, Some(2.0)), b(20, None), b(30, None)];
        assert_eq!(missing_edges(&buckets, &(2..4), &[], None), (20.0, 40.0));
        assert_eq!(missing_edges(&buckets, &(2..4), &[], Some(17)), (17.0, 40.0));
        assert_eq!(missing_edges(&buckets, &(2..4), &[], Some(12)), (15.0, 40.0), "not before the value drawn");
        assert_eq!(missing_edges(&buckets, &(2..4), &[], Some(7)), (20.0, 40.0), "it lies in another bucket");
    }

    #[test]
    fn a_lane_without_a_value_is_low_and_leaves_its_room_to_the_graphs() {
        let tl = live();
        let lay = layout(&tl, 120.0, false);
        let height = |id: &str| {
            let i = tl.lanes.metrics.iter().position(|l| l.metric.as_str() == id);
            lay.rows.iter().find(|r| i.is_some_and(|i| r.0 == Row::Metric(i))).map(|r| r.2)
        };
        assert_eq!(height("cpu.total.util"), Some(120.0));
        assert_eq!(height("cpu.rapl.package_0.power"), Some(EMPTY_H));
        assert_eq!(height("gpu.0.fan_rpm"), Some(EMPTY_H));
        let drawn = lay.drawn.iter().filter(|d| **d).count() as f32;
        let empty = lay.drawn.len() as f32 - drawn;
        let room = drawn * 100.0 + empty * (EMPTY_H + 2.0);
        assert!((graph_height(&tl, room) - 100.0).abs() < 0.01);
    }

    #[test]
    fn a_failure_is_picked_before_the_start_that_follows_it() {
        let mut tl = live();
        let Some(mark) = tl.lanes.services.first().cloned() else { panic!("the demo has service changes") };
        let change = |ms: i64, to: &str| {
            let mut m = mark.clone();
            m.at.wall_ms = ms;
            m.to = to.to_string();
            m
        };
        tl.lanes.services = vec![change(1000, "failed"), change(1500, "active")];
        let picked = |at: f64, tol: f64| match pick_at(&tl, Row::Services, &[], at, tol) {
            Some(Picked::Service(s)) => s.to,
            other => panic!("{other:?}"),
        };
        assert_eq!(picked(1500.0, 800.0), "failed", "one mark on screen: the failure");
        assert_eq!(picked(1500.0, 100.0), "active", "zoomed in, each on its own");
    }

    #[test]
    fn a_test_is_picked_on_its_own_line() {
        let mut tl = live();
        let Some(bar) = tl.lanes.tests.first().cloned() else { panic!("the demo has tests") };
        let test = |name: &str| {
            let mut b = bar.clone();
            b.name = Some(name.to_string());
            b.range = TimeRange::new(0, 10_000);
            b
        };
        tl.lanes.tests = vec![test("first"), test("second")];
        let lay = layout(&tl, 100.0, false);
        let top = lay.rows.iter().find(|r| r.0 == Row::Tests).map_or(0.0, |r| r.1) + 3.0;
        for (line, name) in [(0.5, "first"), (1.5, "second")] {
            let tests = lay.tests_at(&tl, top + line * TEST_ROW_H);
            match pick_at(&tl, Row::Tests, &tests, 5000.0, 10.0) {
                Some(Picked::Test(b)) => assert_eq!(b.name.as_deref(), Some(name)),
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_label_stands_beside_its_rule_where_there_is_room() {
        let lane = Rect::from_min_max(pos2(100.0, 0.0), pos2(500.0, 20.0));
        let size = vec2(80.0, 14.0);
        let at = |x: f32, taken: &[Rect]| beside(x, lane, size, taken).map(|r| r.left());
        assert_eq!(at(200.0, &[]), Some(207.0), "at the right");
        assert_eq!(at(480.0, &[]), Some(393.0), "at the left near the end");
        let gap = Rect::from_min_max(pos2(230.0, 0.0), pos2(260.0, 20.0));
        assert_eq!(at(200.0, &[gap]), Some(113.0), "at the left of what is written already");
        assert_eq!(at(180.0, &[gap]), None, "nowhere rather than over it");
    }

    #[test]
    fn a_rule_stops_above_a_text_and_goes_on_below() {
        let text = |x0, x1, y0, y1| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
        let texts = [text(0.0, 50.0, 60.0, 70.0), text(0.0, 50.0, 20.0, 30.0), text(80.0, 90.0, 40.0, 50.0)];
        assert_eq!(rule_pieces(25.0, (0.0, 100.0), &texts), [(0.0, 20.0), (30.0, 60.0), (70.0, 100.0)]);
        assert_eq!(rule_pieces(65.0, (0.0, 100.0), &texts), [(0.0, 100.0)], "beside them it runs through");
        assert_eq!(rule_pieces(25.0, (22.0, 28.0), &texts), [], "nothing is left inside a text");
    }
}
