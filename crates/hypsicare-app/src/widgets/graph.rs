//! Time-series graph drawn with the painter.
//!
//! Rules of the design (UI_DESIGN section 3): a gap is a *break*, drawn with a faint hatched band, never a
//! line to zero. A graph never turns a missing sample into a number. The pure geometry ([`segment`],
//! [`line_segments`], [`hatch_lines`], [`value_ticks`]) is separated from drawing so it is unit-tested.
//!
//! Interaction: drag with the primary button to brush a range (the response reports it on release),
//! `Ctrl`+scroll zooms around the pointer, horizontal scroll or a secondary-button drag pans, a double
//! click resets. Graphs that share a `sync` group id share their x-axis view and the hover cursor.

use super::reading::{DataState, StateHints, describe_state};
use crate::theme::{self, Theme};
use crate::units::{UnitPrefs, format_utc_clock, format_value};
use egui::{
    Align2, Color32, FontId, Id, PointerButton, Pos2, Rect, Response, Role, Sense, Shape, Stroke, Ui, WidgetInfo, pos2,
    vec2,
};
use hypsicare_core::{Unavailable, Unit};
use std::ops::Range;

/// One sample position of a series. `v == None` means the sample is missing (for the reason in `why`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GraphPoint {
    /// Time in unix milliseconds.
    pub t: f64,
    /// The value, or `None` when missing.
    pub v: Option<f64>,
    /// Why the value is missing.
    pub why: Option<Unavailable>,
}

impl GraphPoint {
    /// A point with a value.
    #[must_use]
    pub fn value(t: f64, v: f64) -> Self {
        Self { t, v: Some(v), why: None }
    }

    /// A missing sample.
    #[must_use]
    pub fn missing(t: f64, why: Unavailable) -> Self {
        Self { t, v: None, why: Some(why) }
    }
}

/// What caused a gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapCause {
    /// Samples exist for the stretch but carry no value (with the reason).
    Missing(Option<Unavailable>),
    /// No sample at all was recorded for the stretch.
    NoData,
}

/// A stretch of time without values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GapSpan {
    /// Start (the last valid point before the gap, or the first missing sample).
    pub t0: f64,
    /// End (the next valid point after the gap, or the last missing sample).
    pub t1: f64,
    /// Why.
    pub cause: GapCause,
}

/// A series split into continuous runs and gaps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Segmentation {
    /// Index ranges of consecutive valid points that may be joined by a line.
    pub runs: Vec<Range<usize>>,
    /// The breaks between runs.
    pub gaps: Vec<GapSpan>,
}

/// Splits `points` (ascending in time) into runs and gaps.
///
/// A run is a maximal sequence of valid points whose consecutive distance is at most `gap_ms`. A missing
/// sample, or a time jump larger than `gap_ms`, ends the run and creates a [`GapSpan`]. Points with a
/// non-finite time or value are treated as missing. Never panics on hostile input.
#[must_use]
pub fn segment(points: &[GraphPoint], gap_ms: f64) -> Segmentation {
    segment_until(points, gap_ms, None)
}

/// Like [`segment`], and when `end` is given, the stretch between the newest sample and `end` becomes a
/// trailing [`GapCause::NoData`] gap if it is longer than `gap_ms`. A stalled collector therefore shows up as
/// a gap up to "now" instead of a series that silently ends. A series without any point gets no gap (there
/// is nothing to be stale about).
#[must_use]
pub fn segment_until(points: &[GraphPoint], gap_ms: f64, end: Option<f64>) -> Segmentation {
    let mut out = segment_inner(points, gap_ms);
    if let Some(end) = end.filter(|e| e.is_finite()) {
        let last = points.iter().rev().map(|p| p.t).find(|t| t.is_finite());
        if let Some(last) = last
            && end - last > gap_ms
        {
            out.gaps.push(GapSpan { t0: last, t1: end, cause: GapCause::NoData });
        }
    }
    out
}

fn segment_inner(points: &[GraphPoint], gap_ms: f64) -> Segmentation {
    let valid = |p: &GraphPoint| p.t.is_finite() && p.v.is_some_and(f64::is_finite);
    let mut out = Segmentation::default();
    let mut run_start: Option<usize> = None;
    let mut last_valid: Option<f64> = None;
    let mut missing: Option<(f64, Option<Unavailable>)> = None;
    for (i, p) in points.iter().enumerate() {
        if valid(p) {
            match (run_start, missing.take(), last_valid) {
                (Some(s), Some((t0, why)), _) => {
                    out.runs.push(s..i_prev_valid(points, i));
                    out.gaps.push(GapSpan { t0, t1: p.t, cause: GapCause::Missing(why) });
                    run_start = Some(i);
                }
                (None, Some((t0, why)), _) => {
                    out.gaps.push(GapSpan { t0, t1: p.t, cause: GapCause::Missing(why) });
                    run_start = Some(i);
                }
                (Some(s), None, Some(lv)) if p.t - lv > gap_ms => {
                    out.runs.push(s..i);
                    out.gaps.push(GapSpan { t0: lv, t1: p.t, cause: GapCause::NoData });
                    run_start = Some(i);
                }
                (None, None, _) => run_start = Some(i),
                _ => {}
            }
            last_valid = Some(p.t);
        } else if missing.is_none() && p.t.is_finite() {
            missing = Some((last_valid.unwrap_or(p.t), p.why));
        }
    }
    if let Some((t0, why)) = missing {
        if let Some(s) = run_start {
            out.runs.push(s..i_prev_valid(points, points.len()));
        }
        let t1 = points.iter().rev().map(|p| p.t).find(|t| t.is_finite()).unwrap_or(t0);
        out.gaps.push(GapSpan { t0, t1: t1.max(t0), cause: GapCause::Missing(why) });
    } else if let Some(s) = run_start {
        out.runs.push(s..points.len());
    }
    out
}

/// Index just after the last valid point before `end` (the end of the run that a missing stretch cut).
fn i_prev_valid(points: &[GraphPoint], end: usize) -> usize {
    let mut i = end.min(points.len());
    while i > 0 {
        let p = &points[i - 1];
        if p.t.is_finite() && p.v.is_some_and(f64::is_finite) {
            break;
        }
        i -= 1;
    }
    i
}

/// Maps data to screen coordinates.
#[derive(Debug, Clone, Copy)]
pub struct Mapper {
    /// The plot rectangle.
    pub rect: Rect,
    /// Visible time range.
    pub x: (f64, f64),
    /// Visible value range.
    pub y: (f64, f64),
}

impl Mapper {
    /// Screen x of a time.
    #[must_use]
    pub fn sx(&self, t: f64) -> f32 {
        let f = (t - self.x.0) / (self.x.1 - self.x.0).max(1e-9);
        self.rect.left() + (f as f32) * self.rect.width()
    }

    /// Screen y of a value.
    #[must_use]
    pub fn sy(&self, v: f64) -> f32 {
        let f = (v - self.y.0) / (self.y.1 - self.y.0).max(1e-12);
        self.rect.bottom() - (f as f32) * self.rect.height()
    }

    /// Time at a screen x.
    #[must_use]
    pub fn tx(&self, x: f32) -> f64 {
        let f = f64::from((x - self.rect.left()) / self.rect.width().max(1.0));
        self.x.0 + f * (self.x.1 - self.x.0)
    }
}

/// The line segments a series draws: consecutive valid points of each run. No segment ever crosses a gap.
#[must_use]
pub fn line_segments(points: &[GraphPoint], gap_ms: f64, m: &Mapper) -> Vec<[Pos2; 2]> {
    let seg = segment(points, gap_ms);
    let mut out = Vec::new();
    for r in seg.runs {
        for w in points[r].windows(2) {
            if let (Some(a), Some(b)) = (w[0].v, w[1].v) {
                out.push([pos2(m.sx(w[0].t), m.sy(a)), pos2(m.sx(w[1].t), m.sy(b))]);
            }
        }
    }
    out
}

/// 45-degree hatch lines clipped to `rect`, `spacing` apart.
#[must_use]
pub fn hatch_lines(rect: Rect, spacing: f32) -> Vec<[Pos2; 2]> {
    let mut out = Vec::new();
    if rect.width() <= 0.0 || rect.height() <= 0.0 || spacing < 1.0 {
        return out;
    }
    let h = rect.height();
    let mut k = -h;
    while k < rect.width() {
        let sx = rect.left() + k;
        let t0 = (rect.left() - sx).max(0.0);
        let t1 = (rect.right() - sx).min(h);
        if t0 < t1 {
            out.push([pos2(sx + t0, rect.bottom() - t0), pos2(sx + t1, rect.bottom() - t1)]);
        }
        k += spacing;
    }
    out
}

/// How the values of one axis are written: all its labels share a unit, chosen for its largest value.
#[derive(Debug, Clone, Copy)]
struct AxisUnit {
    /// The value of one shown unit.
    per: f64,
    /// Added to the shown number (degrees Fahrenheit).
    plus: f64,
    suffix: &'static str,
    /// Steps of more than one unit are powers of two.
    binary: bool,
}

/// The unit for an axis whose largest value is `most`.
fn axis_unit(unit: Unit, most: f64, prefs: UnitPrefs) -> AxisUnit {
    const KI: f64 = 1024.0;
    let pick = |units: &[(f64, &'static str)]| {
        let (per, suffix) = units.iter().copied().find(|(per, _)| most >= *per).unwrap_or(units[units.len() - 1]);
        AxisUnit { per, plus: 0.0, suffix, binary: false }
    };
    let one = |suffix| pick(&[(1.0, suffix)]);
    match unit {
        Unit::Percent => one("%"),
        Unit::Hertz => pick(&[(1e9, " GHz"), (1e6, " MHz"), (1e3, " kHz"), (1.0, " Hz")]),
        Unit::Celsius if prefs.fahrenheit => AxisUnit { per: 5.0 / 9.0, plus: 32.0, suffix: " \u{b0}F", binary: false },
        Unit::Celsius => one(" \u{b0}C"),
        Unit::Watts => one(" W"),
        Unit::Volts => one(" V"),
        Unit::Amps => one(" A"),
        Unit::Rpm => one(" RPM"),
        Unit::Bytes => AxisUnit {
            binary: true,
            ..pick(&[(KI.powi(4), " TiB"), (KI.powi(3), " GiB"), (KI.powi(2), " MiB"), (KI, " KiB"), (1.0, " B")])
        },
        Unit::BytesPerSec => AxisUnit {
            binary: true,
            ..pick(&[(KI.powi(3), " GiB/s"), (KI.powi(2), " MiB/s"), (KI, " KiB/s"), (1.0, " B/s")])
        },
        Unit::BitsPerSec => pick(&[(1e9, " Gbit/s"), (1e6, " Mbit/s"), (1e3, " kbit/s"), (1.0, " bit/s")]),
        Unit::CountPerSec if most >= 1e4 => pick(&[(1e6, " M/s"), (1e3, " k/s")]),
        Unit::CountPerSec => one(" /s"),
        Unit::Seconds if most >= 7200.0 => pick(&[(3600.0, " h")]),
        Unit::Seconds if most >= 120.0 => pick(&[(60.0, " min")]),
        Unit::Seconds => pick(&[(1.0, " s"), (1e-3, " ms")]),
        Unit::Millis => one(" ms"),
        Unit::Count | Unit::None | Unit::Unknown if most >= 1e4 => pick(&[(1e6, " M"), (1e3, " k")]),
        Unit::Count | Unit::None | Unit::Unknown | Unit::Ratio => one(""),
    }
}

/// The smallest step of `least` or more that reads well: 1, 2 or 5 times a power of ten (also 25, 250, ... and with
/// `quarters` 2.5 and 0.25), or a power of two for `binary` units from one unit up.
#[must_use]
pub fn nice_step(least: f64, binary: bool, quarters: bool) -> f64 {
    if binary && least > 1.0 {
        return 2f64.powf((least.log2() - 1e-9).ceil());
    }
    let mag = 10f64.powf(least.log10().floor());
    let steps = [1.0, 2.0, if quarters || mag >= 10.0 { 2.5 } else { 5.0 }, 5.0];
    steps.iter().map(|m| m * mag).find(|step| *step >= least * (1.0 - 1e-9)).unwrap_or(10.0 * mag)
}

/// The room a value label gets on the axis at least, in points, before the step between them grows.
const LABEL_PITCH: f32 = 22.0;
/// Where that leaves less than two labels, a step finer: a line of text and a little air. The last one also allows
/// quarters, so that a plot four times as high always gets two.
const TIGHT_PITCHES: [f32; 2] = [17.0, 9.0];

/// The values of the horizontal grid lines from `lo` to `hi` on a plot `height` points high, lowest first, with
/// their labels: round numbers in the unit shown, without decimals that say nothing.
#[must_use]
pub fn value_ticks(unit: Unit, lo: f64, hi: f64, height: f32, prefs: UnitPrefs) -> Vec<(f64, String)> {
    if !(lo.is_finite() && hi.is_finite()) || hi <= lo || height <= 0.0 {
        return Vec::new();
    }
    let u = axis_unit(unit, lo.abs().max(hi.abs()), prefs);
    let (from, to) = (lo / u.per + u.plus, hi / u.per + u.plus);
    let mut out = Vec::new();
    for pitch in [LABEL_PITCH].into_iter().chain(TIGHT_PITCHES) {
        let step = nice_step((to - from) * f64::from((pitch / height).min(1.0)), u.binary, pitch == TIGHT_PITCHES[1]);
        if !(step.is_finite() && step > 0.0) {
            break;
        }
        let decimals = (0..6_i32).find(|d| {
            let whole = step * 10f64.powi(*d);
            (whole - whole.round()).abs() < 1e-6 * whole
        });
        let first = (from / step - 1e-9).ceil();
        out = (0..64)
            .map(|i| (first + f64::from(i)) * step)
            .take_while(|v| *v <= to + step * 1e-9)
            // a rounding error must not write "-0"
            .map(|v| if v.abs() < step * 1e-6 { 0.0 } else { v })
            .map(|v| ((v - u.plus) * u.per, format!("{v:.*}{}", decimals.unwrap_or(6) as usize, u.suffix)))
            .collect();
        if out.len() >= 2 {
            break;
        }
    }
    out
}

/// Time tick step in milliseconds so that about `target` ticks fit into `span_ms`.
#[must_use]
pub fn time_tick_step_ms(span_ms: f64, target: usize) -> f64 {
    const STEPS_S: [f64; 17] = [
        1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1800.0, 3600.0, 7200.0, 21_600.0, 43_200.0,
        86_400.0,
    ];
    let want = span_ms / 1000.0 / target.max(1) as f64;
    STEPS_S.iter().copied().find(|s| *s >= want).unwrap_or(86_400.0) * 1000.0
}

/// Decimates a polyline to at most two points (min and max) per pixel column, keeping first and last.
#[must_use]
pub fn decimate(points: &[Pos2]) -> Vec<Pos2> {
    if points.len() < 4 {
        return points.to_vec();
    }
    let mut out = Vec::with_capacity(points.len() / 2);
    let mut i = 0;
    while i < points.len() {
        let col = points[i].x.floor();
        let mut j = i;
        let (mut lo, mut hi) = (points[i], points[i]);
        while j < points.len() && points[j].x.floor() == col {
            if points[j].y < lo.y {
                lo = points[j];
            }
            if points[j].y > hi.y {
                hi = points[j];
            }
            j += 1;
        }
        if j - i <= 2 {
            out.extend_from_slice(&points[i..j]);
        } else {
            let first = points[i];
            let last = points[j - 1];
            out.push(first);
            let mut mid = [lo, hi];
            mid.sort_by(|a, b| a.x.total_cmp(&b.x));
            out.extend(mid);
            out.push(last);
        }
        i = j;
    }
    out
}

/// One drawn series.
#[derive(Debug, Clone)]
pub struct GraphSeries {
    /// Label for the hover readout.
    pub label: String,
    /// Line colour.
    pub color: Color32,
    /// The samples (ascending in time).
    pub points: Vec<GraphPoint>,
    /// Unit for the readout and the axis.
    pub unit: Unit,
    /// Fill the area under the line.
    pub fill: bool,
}

impl GraphSeries {
    /// A series.
    #[must_use]
    pub fn new(label: impl Into<String>, color: Color32, unit: Unit, points: Vec<GraphPoint>) -> Self {
        Self { label: label.into(), color, points, unit, fill: false }
    }

    /// Builder: fill the area under the line.
    #[must_use]
    pub fn filled(mut self) -> Self {
        self.fill = true;
        self
    }
}

/// Vertical axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum YAxis {
    /// From the data; `zero_based` forces the lower bound to 0.
    Auto {
        /// Start at 0.
        zero_based: bool,
    },
    /// A fixed range, for example 0 to 100 percent.
    Fixed(f64, f64),
}

/// How x labels are written.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum XLabels {
    /// Relative to `now_ms`: `-5 min` ... `now`.
    RelativeToNow(f64),
    /// Time since the start, for a graph whose x runs from 0 to the length of a run in ms: `0 s`, `1 min`, `2 min`.
    SinceStart,
    /// UTC clock time.
    Utc,
}

/// The room left of the plot for the value labels. The lanes of the Timeline line up with it.
const LEFT_PAD: f32 = 54.0;

/// A time-series graph.
pub struct TimeGraph<'a> {
    id: Id,
    series: &'a [GraphSeries],
    x_range: (f64, f64),
    height: f32,
    y: YAxis,
    gap_ms: f64,
    sync: Option<&'a str>,
    axes: bool,
    interactive: bool,
    prefs: UnitPrefs,
    x_labels: XLabels,
    label: &'a str,
}

/// What the graph reports.
#[derive(Debug, Clone)]
pub struct GraphResponse {
    /// The widget response.
    pub response: Response,
    /// A brushed range (unix ms) that was released this frame.
    pub selection: Option<(f64, f64)>,
    /// The time under the pointer.
    pub hover_t: Option<f64>,
    /// The visible time range (after zoom/pan).
    pub view: (f64, f64),
}

#[derive(Clone, Copy, Default)]
struct SyncState {
    view: Option<(f64, f64)>,
    hover_t: Option<f64>,
    hover_frame: u64,
}

impl<'a> TimeGraph<'a> {
    /// A graph with `id` showing `series` over `x_range` (unix ms). `label` is the accessible name.
    #[must_use]
    pub fn new(
        id: impl std::hash::Hash + std::fmt::Debug,
        label: &'a str,
        series: &'a [GraphSeries],
        x_range: (f64, f64),
    ) -> Self {
        Self {
            id: Id::unique(id),
            series,
            x_range,
            height: 160.0,
            y: YAxis::Auto { zero_based: true },
            gap_ms: 5000.0,
            sync: None,
            axes: true,
            interactive: true,
            prefs: UnitPrefs::default(),
            x_labels: XLabels::Utc,
            label,
        }
    }

    /// Height in points.
    #[must_use]
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }

    /// Vertical axis.
    #[must_use]
    pub fn y_axis(mut self, y: YAxis) -> Self {
        self.y = y;
        self
    }

    /// A time jump larger than this between two valid samples is drawn as a gap.
    #[must_use]
    pub fn gap_threshold_ms(mut self, ms: f64) -> Self {
        self.gap_ms = ms.max(1.0);
        self
    }

    /// Shares the x view and the hover cursor with every graph that uses the same group name.
    #[must_use]
    pub fn sync_group(mut self, group: &'a str) -> Self {
        self.sync = Some(group);
        self
    }

    /// Draws axes and grid (default) or a bare sparkline.
    #[must_use]
    pub fn axes(mut self, axes: bool) -> Self {
        self.axes = axes;
        self
    }

    /// Enables brushing, zooming and the hover readout (default).
    #[must_use]
    pub fn interactive(mut self, i: bool) -> Self {
        self.interactive = i;
        self
    }

    /// Display preferences for the readout.
    #[must_use]
    pub fn prefs(mut self, p: UnitPrefs) -> Self {
        self.prefs = p;
        self
    }

    /// X label style.
    #[must_use]
    pub fn x_labels(mut self, l: XLabels) -> Self {
        self.x_labels = l;
        self
    }

    fn sync_id(&self) -> Option<Id> {
        self.sync.map(|g| Id::unique(("hypsicare-graph-sync", g)))
    }

    /// Draws the graph.
    pub fn show(self, ui: &mut Ui) -> GraphResponse {
        let th = theme::current(ui.ctx());
        let t = th.tokens;
        let width = ui.available_width().max(40.0);
        let sense = if self.interactive { Sense::click_and_drag() } else { Sense::hover() };
        let (outer, resp) = ui.allocate_exact_size(vec2(width, self.height), sense);
        let label = self.label.to_string();
        resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, label.clone()));

        let sync_id = self.sync_id();
        let mut sync = sync_id.and_then(|id| ui.ctx().data(|d| d.get_temp::<SyncState>(id))).unwrap_or_default();
        let mut view = sync.view.unwrap_or(self.x_range);
        if !(view.0.is_finite() && view.1.is_finite()) || view.1 <= view.0 {
            view = (self.x_range.0, self.x_range.0 + 1000.0);
        }

        let (left_pad, bottom_pad) = if self.axes { (LEFT_PAD, 18.0) } else { (0.0, 0.0) };
        let plot = Rect::from_min_max(
            pos2(outer.left() + left_pad, outer.top() + 2.0),
            pos2(outer.right() - 4.0 * f32::from(u8::from(self.axes)), outer.bottom() - bottom_pad),
        );

        // --- interaction: zoom, pan, reset
        let mut selection = None;
        let brush_id = self.id.with("brush");
        if self.interactive && resp.hovered() {
            let (zoom, scroll_x, ctrl) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta.x, i.modifiers.command));
            if let Some(p) = resp.hover_pos()
                && plot.contains(p)
            {
                let at = Mapper { rect: plot, x: view, y: (0.0, 1.0) }.tx(p.x);
                if (zoom - 1.0).abs() > 1e-3 {
                    let f = f64::from(1.0 / zoom);
                    view = (at - (at - view.0) * f, at + (view.1 - at) * f);
                    sync.view = Some(view);
                } else if scroll_x.abs() > 0.0 && !ctrl {
                    let dt = -f64::from(scroll_x) / f64::from(plot.width()) * (view.1 - view.0);
                    view = (view.0 + dt, view.1 + dt);
                    sync.view = Some(view);
                }
            }
        }
        if self.interactive && resp.dragged_by(PointerButton::Secondary) {
            let dt = -f64::from(resp.drag_delta().x) / f64::from(plot.width()) * (view.1 - view.0);
            view = (view.0 + dt, view.1 + dt);
            sync.view = Some(view);
        }
        if self.interactive && resp.double_clicked() {
            sync.view = None;
            view = self.x_range;
        }
        let mapper_x = Mapper { rect: plot, x: view, y: (0.0, 1.0) };
        if self.interactive {
            if resp.drag_started_by(PointerButton::Primary)
                && let Some(p) = resp.interact_pointer_pos()
            {
                ui.ctx().data_mut(|d| d.insert_temp(brush_id, mapper_x.tx(p.x)));
            }
            if resp.drag_stopped_by(PointerButton::Primary) {
                let start: Option<f64> = ui.ctx().data(|d| d.get_temp(brush_id));
                if let (Some(a), Some(p)) = (start, resp.interact_pointer_pos().or(resp.hover_pos())) {
                    let b = mapper_x.tx(p.x);
                    let (lo, hi) = (a.min(b), a.max(b));
                    if (hi - lo) / (view.1 - view.0) * f64::from(plot.width()) >= 3.0 {
                        selection = Some((lo, hi));
                    }
                }
                ui.ctx().data_mut(|d| d.remove::<f64>(brush_id));
            }
        }

        // --- y range
        let (mut ylo, mut yhi) = (f64::INFINITY, f64::NEG_INFINITY);
        for s in self.series {
            for p in &s.points {
                if let Some(v) = p.v
                    && v.is_finite()
                    && p.t >= view.0
                    && p.t <= view.1
                {
                    ylo = ylo.min(v);
                    yhi = yhi.max(v);
                }
            }
        }
        let has_data = ylo.is_finite();
        let (ylo, yhi) = match self.y {
            YAxis::Fixed(a, b) => (a, b),
            YAxis::Auto { zero_based } => {
                if !has_data {
                    (0.0, 1.0)
                } else {
                    let lo = if zero_based { 0.0f64.min(ylo) } else { ylo };
                    let span = (yhi - lo).max(yhi.abs() * 0.01).max(1e-9);
                    (lo, yhi + span * 0.08)
                }
            }
        };
        let m = Mapper { rect: plot, x: view, y: (ylo, yhi) };

        if ui.is_rect_visible(outer) {
            let painter = ui.painter_at(outer);
            painter.rect_filled(plot, 3.0, Theme::alpha(t.bg_raised, 140));
            if self.axes {
                self.paint_axes(&painter, &m, &th);
            }
            let clipped = ui.painter_at(plot);
            if has_data || self.series.iter().any(|s| !s.points.is_empty()) {
                for s in self.series {
                    self.paint_series(&clipped, s, &m, &th);
                }
            }
            if !has_data {
                let st = describe_state(DataState::Waiting, None, &StateHints::default());
                painter.text(
                    plot.center(),
                    Align2::CENTER_CENTER,
                    st.words,
                    FontId::proportional(theme::SIZE_BODY),
                    t.text_faint,
                );
            }
            // brush rectangle
            if self.interactive
                && resp.dragged_by(PointerButton::Primary)
                && let (Some(a), Some(p)) =
                    (ui.ctx().data(|d| d.get_temp::<f64>(brush_id)), resp.interact_pointer_pos())
            {
                let r = Rect::from_x_y_ranges(
                    m.sx(a).min(p.x).max(plot.left())..=m.sx(a).max(p.x).min(plot.right()),
                    plot.y_range(),
                );
                painter.rect_filled(r, 0.0, Theme::alpha(t.accent, 40));
                painter.rect_stroke(r, 0.0, Stroke::new(1.0, t.accent), egui::StrokeKind::Inside);
            }
            // hover cursor (own or from a synced graph)
            let frame = ui.ctx().cumulative_pass_nr();
            let hover_t = if self.interactive && resp.hovered() {
                resp.hover_pos().filter(|p| plot.contains(*p)).map(|p| m.tx(p.x))
            } else {
                None
            };
            let cursor_t = hover_t.or(if sync.hover_frame + 1 >= frame { sync.hover_t } else { None });
            if let Some(ct) = cursor_t
                && ct >= view.0
                && ct <= view.1
            {
                let x = m.sx(ct);
                painter.line_segment(
                    [pos2(x, plot.top()), pos2(x, plot.bottom())],
                    Stroke::new(1.0, Theme::alpha(t.text_dim, 140)),
                );
            }
            if let Some(ht) = hover_t {
                sync.hover_t = Some(ht);
                sync.hover_frame = frame;
            } else if resp.hovered() || (sync.hover_frame < frame && sync.hover_t.is_some() && !resp.contains_pointer())
            {
                // pointer left: stop publishing the cursor once nobody refreshes it
            }
        }
        let hover_t = if self.interactive && resp.hovered() {
            resp.hover_pos().filter(|p| plot.contains(*p)).map(|p| m.tx(p.x))
        } else {
            None
        };
        if let Some(ht) = hover_t {
            let series = self.series;
            let gap_ms = self.gap_ms;
            let end = self.x_range.1;
            let prefs = self.prefs;
            let xl = self.x_labels;
            resp.clone().on_hover_ui_at_pointer(|ui| readout(ui, series, ht, (gap_ms, end), prefs, xl, &th));
        }
        if let Some(id) = sync_id {
            ui.ctx().data_mut(|d| d.insert_temp(id, sync));
        }
        GraphResponse { response: resp, selection, hover_t, view }
    }

    fn paint_axes(&self, painter: &egui::Painter, m: &Mapper, th: &Theme) {
        let t = th.tokens;
        let font = FontId::proportional(theme::SIZE_CAPTION);
        let unit = self.series.first().map_or(Unit::None, |s| s.unit);
        let ticks = value_ticks(unit, m.y.0, m.y.1, m.rect.height(), self.prefs);
        // labels wider than their margin are written smaller rather than cut off
        let widest = ticks.iter().fold(0.0_f32, |w, (_, text)| {
            w.max(painter.layout_no_wrap(text.clone(), font.clone(), t.text_faint).size().x)
        });
        let fit = ((LEFT_PAD - 4.0) / widest.max(1.0)).min(1.0);
        let small = FontId::proportional(theme::SIZE_CAPTION * fit);
        // From the top down. The labels at the two edges are moved inwards, so that neither is cut off or runs into
        // the row of times; one that is then too close to the last is left out (its line stays).
        let mut above = f32::NEG_INFINITY;
        for (v, text) in ticks.into_iter().rev() {
            let y = m.sy(v);
            painter.line_segment(
                [pos2(m.rect.left(), y), pos2(m.rect.right(), y)],
                Stroke::new(1.0, Theme::alpha(t.line, 160)),
            );
            let label = painter.layout_no_wrap(text, small.clone(), t.text_faint);
            let half = label.size().y / 2.0;
            let centre = y.min(m.rect.bottom() + 2.0 - half).max(m.rect.top() - 2.0 + half);
            if centre - half < above + 4.0 {
                continue;
            }
            above = centre + half;
            let at = Align2::RIGHT_CENTER.anchor_size(pos2(m.rect.left() - 4.0, centre), label.size());
            painter.galley(at.min, label, t.text_faint);
        }
        let step = time_tick_step_ms(m.x.1 - m.x.0, (m.rect.width() / 110.0).max(2.0) as usize);
        let mut labels = Vec::new();
        for tick in time_ticks(m.x.0, m.x.1, step, self.x_labels) {
            let x = m.sx(tick);
            painter.line_segment(
                [pos2(x, m.rect.top()), pos2(x, m.rect.bottom())],
                Stroke::new(1.0, Theme::alpha(t.line, 90)),
            );
            let text = match self.x_labels {
                XLabels::Utc => format_utc_clock(tick as i64),
                XLabels::RelativeToNow(now) => relative_label(tick - now),
                XLabels::SinceStart => since_start_label(tick),
            };
            labels.push((x, painter.layout_no_wrap(text, font.clone(), t.text_faint)));
        }
        // from the newest end: a label at an edge is moved inwards rather than cut off, and one it then
        // covers is left out
        let mut next = f32::INFINITY;
        for (x, label) in labels.into_iter().rev() {
            let w = label.size().x;
            let left = (x - w / 2.0).min(m.rect.right() - w).max(m.rect.left());
            if left + w + 4.0 > next {
                continue;
            }
            next = left;
            painter.galley(pos2(left, m.rect.bottom() + 2.0), label, t.text_faint);
        }
        painter.rect_stroke(m.rect, 3.0, Stroke::new(1.0, t.line), egui::StrokeKind::Inside);
    }

    fn paint_series(&self, painter: &egui::Painter, s: &GraphSeries, m: &Mapper, th: &Theme) {
        let t = th.tokens;
        let seg = segment_until(&s.points, self.gap_ms, Some(self.x_range.1));
        for g in &seg.gaps {
            let x0 = m.sx(g.t0).max(m.rect.left());
            let x1 = m.sx(g.t1).min(m.rect.right());
            if x1 - x0 < 1.0 {
                continue;
            }
            let r = Rect::from_x_y_ranges(x0..=x1, m.rect.y_range());
            painter.rect_filled(r, 0.0, Theme::alpha(t.text_faint, 14));
            for l in hatch_lines(r, 7.0) {
                painter.line_segment(l, Stroke::new(1.0, Theme::alpha(t.text_faint, 70)));
            }
        }
        for run in seg.runs {
            let pts: Vec<Pos2> = s.points[run].iter().filter_map(|p| p.v.map(|v| pos2(m.sx(p.t), m.sy(v)))).collect();
            if pts.len() == 1 {
                painter.circle_filled(pts[0], 2.0, s.color);
                continue;
            }
            let pts = if pts.len() > (m.rect.width() as usize) * 2 { decimate(&pts) } else { pts };
            if s.fill {
                let base = m.rect.bottom();
                let mut mesh = egui::Mesh::default();
                let top = Theme::alpha(s.color, 70);
                let bottom = Theme::alpha(s.color, 0);
                for p in &pts {
                    mesh.colored_vertex(*p, top);
                    mesh.colored_vertex(pos2(p.x, base), bottom);
                }
                for i in 0..pts.len().saturating_sub(1) {
                    let i = (i * 2) as u32;
                    mesh.add_triangle(i, i + 1, i + 2);
                    mesh.add_triangle(i + 1, i + 3, i + 2);
                }
                painter.add(Shape::mesh(mesh));
            }
            painter.add(Shape::line(pts, Stroke::new(1.6, s.color)));
        }
    }
}

/// The times of the vertical grid lines from `lo` to `hi`, oldest first. Clock labels sit on round clock times;
/// labels relative to now sit whole steps back from now, so that they read the same whenever they are drawn; those of
/// a run count from its start.
fn time_ticks(lo: f64, hi: f64, step: f64, labels: XLabels) -> Vec<f64> {
    if !(step > 0.0 && lo.is_finite() && hi.is_finite()) {
        return Vec::new();
    }
    let anchor = match labels {
        XLabels::Utc | XLabels::SinceStart => 0.0,
        XLabels::RelativeToNow(now) => now,
    };
    let first = anchor + ((lo - anchor) / step).ceil() * step;
    (0..64).map(|i| first + f64::from(i) * step).take_while(|t| *t <= hi).collect()
}

/// A span of whole seconds in as many units as it takes to be exact: `45 s`, `2 min`, `2 min 30 s`, `1 h 30 min`.
fn span_label(secs: u64) -> String {
    let parts = [(secs / 86_400, "d"), (secs % 86_400 / 3600, "h"), (secs % 3600 / 60, "min"), (secs % 60, "s")];
    let text: Vec<String> = parts.iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n} {unit}")).collect();
    if text.is_empty() { "0 s".to_string() } else { text.join(" ") }
}

fn relative_label(delta_ms: f64) -> String {
    let s = (delta_ms / 1000.0).round();
    if s.abs() < 1.0 {
        return "now".to_string();
    }
    format!("{}{}", if s < 0.0 { "-" } else { "+" }, span_label(s.abs() as u64))
}

fn since_start_label(ms: f64) -> String {
    let s = (ms / 1000.0).round();
    format!("{}{}", if s < 0.0 { "-" } else { "" }, span_label(s.abs() as u64))
}

/// The hover text for one series at time `t`: the nearest value, or the data state if `t` is in a gap.
#[must_use]
pub fn readout_text(s: &GraphSeries, t: f64, gap_ms: f64, prefs: UnitPrefs) -> (String, Option<DataState>) {
    readout_text_until(s, t, gap_ms, None, prefs)
}

/// [`readout_text`] that also knows the graph's right edge `end`, so the trailing stretch after the newest
/// sample reads as a gap (as it is drawn).
#[must_use]
pub fn readout_text_until(
    s: &GraphSeries,
    t: f64,
    gap_ms: f64,
    end: Option<f64>,
    prefs: UnitPrefs,
) -> (String, Option<DataState>) {
    let seg = segment_until(&s.points, gap_ms, end);
    if let Some(g) = seg.gaps.iter().find(|g| t > g.t0 && t < g.t1) {
        let state = match g.cause {
            GapCause::Missing(Some(u)) => DataState::from_unavailable(u),
            GapCause::Missing(None) | GapCause::NoData => DataState::Gap,
        };
        let st =
            describe_state(state, None, &StateHints { gap: Some((g.t0 as i64, g.t1 as i64)), ..Default::default() });
        return (st.words, Some(state));
    }
    let idx = s.points.partition_point(|p| p.t < t);
    let cand = [idx.checked_sub(1), Some(idx)]
        .into_iter()
        .flatten()
        .filter_map(|i| s.points.get(i))
        .filter(|p| p.t.is_finite())
        .min_by(|a, b| (a.t - t).abs().total_cmp(&(b.t - t).abs()));
    match cand {
        Some(p) if (p.t - t).abs() <= gap_ms => match p.v {
            Some(v) if v.is_finite() => (format_value(s.unit, v, prefs), None),
            _ => {
                let state = p.why.map_or(DataState::Waiting, DataState::from_unavailable);
                (describe_state(state, None, &StateHints::default()).words, Some(state))
            }
        },
        _ => ("no sample".to_string(), Some(DataState::Waiting)),
    }
}

fn readout(
    ui: &mut Ui,
    series: &[GraphSeries],
    t: f64,
    (gap_ms, end): (f64, f64),
    prefs: UnitPrefs,
    xl: XLabels,
    th: &Theme,
) {
    let tk = th.tokens;
    let head = match xl {
        XLabels::Utc => format!("{} UTC", format_utc_clock(t as i64)),
        XLabels::RelativeToNow(now) => format!("{} ({} UTC)", relative_label(t - now), format_utc_clock(t as i64)),
        XLabels::SinceStart => format!("{} after the start", since_start_label(t)),
    };
    ui.label(RichText::new(head).color(tk.text_dim).size(theme::SIZE_CAPTION));
    for s in series.iter().take(40) {
        let (text, state) = readout_text_until(s, t, gap_ms, Some(end), prefs);
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().rect_filled(r, 2.0, s.color);
            ui.label(egui::RichText::new(&s.label).color(tk.text_dim));
            let c = state.map_or(tk.text, |st| st.color(&tk));
            ui.label(egui::RichText::new(text).monospace().color(c));
        });
    }
    if series.len() > 40 {
        ui.label(RichText::new(format!("\u{2026} and {} more series", series.len() - 40)).color(tk.text_faint));
    }
}

use egui::RichText;

#[cfg(test)]
mod tests {
    use super::*;

    fn pts(spec: &[(f64, Option<f64>)]) -> Vec<GraphPoint> {
        spec.iter()
            .map(|(t, v)| match v {
                Some(v) => GraphPoint::value(*t, *v),
                None => GraphPoint::missing(*t, Unavailable::NotSampled),
            })
            .collect()
    }

    #[test]
    fn missing_samples_break_the_line_and_leave_a_gap() {
        let p = pts(&[
            (0.0, Some(1.0)),
            (1000.0, Some(2.0)),
            (2000.0, None),
            (3000.0, None),
            (4000.0, Some(3.0)),
            (5000.0, Some(4.0)),
        ]);
        let s = segment(&p, 5000.0);
        assert_eq!(s.runs, vec![0..2, 4..6]);
        assert_eq!(s.gaps.len(), 1);
        assert_eq!((s.gaps[0].t0, s.gaps[0].t1), (1000.0, 4000.0));
        assert_eq!(s.gaps[0].cause, GapCause::Missing(Some(Unavailable::NotSampled)));
    }

    #[test]
    fn a_time_jump_is_a_gap_even_without_missing_samples() {
        let p = pts(&[(0.0, Some(1.0)), (1000.0, Some(2.0)), (60_000.0, Some(3.0)), (61_000.0, Some(4.0))]);
        let s = segment(&p, 5000.0);
        assert_eq!(s.runs, vec![0..2, 2..4]);
        assert_eq!(s.gaps, vec![GapSpan { t0: 1000.0, t1: 60_000.0, cause: GapCause::NoData }]);
    }

    #[test]
    fn no_line_segment_crosses_a_gap_and_none_goes_to_zero() {
        let p = pts(&[
            (0.0, Some(50.0)),
            (1000.0, Some(60.0)),
            (2000.0, None),
            (3000.0, Some(70.0)),
            (4000.0, Some(80.0)),
            (90_000.0, Some(10.0)),
        ]);
        let m = Mapper {
            rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 100.0)),
            x: (0.0, 90_000.0),
            y: (0.0, 100.0),
        };
        let segs = line_segments(&p, 5000.0, &m);
        let seg = segment(&p, 5000.0);
        assert!(!seg.gaps.is_empty());
        for s in &segs {
            let (x0, x1) = (s[0].x.min(s[1].x), s[0].x.max(s[1].x));
            for g in &seg.gaps {
                let (gx0, gx1) = (m.sx(g.t0), m.sx(g.t1));
                assert!(x1 <= gx0 + 1e-3 || x0 >= gx1 - 1e-3, "segment {s:?} crosses gap {g:?}");
            }
            // every drawn vertex is a real value: none sits on the baseline unless the value is 0
            for p in s {
                assert!(p.y < m.sy(0.0) - 1.0, "a segment reaches the zero line");
            }
        }
        assert_eq!(segs.len(), 2);
    }

    #[test]
    fn all_missing_series_draws_nothing() {
        let p = pts(&[(0.0, None), (1000.0, None), (2000.0, None)]);
        let s = segment(&p, 5000.0);
        assert!(s.runs.is_empty());
        assert_eq!(s.gaps.len(), 1);
        let m =
            Mapper { rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)), x: (0.0, 2000.0), y: (0.0, 1.0) };
        assert!(line_segments(&p, 5000.0, &m).is_empty());
    }

    #[test]
    fn hostile_points_never_panic() {
        let p = vec![
            GraphPoint::value(f64::NAN, 1.0),
            GraphPoint::value(1.0, f64::INFINITY),
            GraphPoint::value(f64::INFINITY, 1.0),
            GraphPoint::value(2.0, 1.0),
            GraphPoint::missing(f64::NAN, Unavailable::Error),
            GraphPoint::value(0.0, 1.0),
        ];
        let _ = segment(&p, 10.0);
        let _ = segment(&[], 10.0);
        let _ = segment(&p, f64::NAN);
        let m = Mapper { rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(10.0, 10.0)), x: (0.0, 0.0), y: (1.0, 1.0) };
        let _ = line_segments(&p, 10.0, &m);
    }

    #[test]
    fn hatch_lines_stay_inside_the_rectangle() {
        let r = Rect::from_min_size(pos2(10.0, 20.0), vec2(60.0, 30.0));
        let lines = hatch_lines(r, 7.0);
        assert!(lines.len() > 8);
        for l in lines {
            for p in l {
                assert!(r.expand(0.01).contains(p), "{p:?} outside {r:?}");
            }
            assert!(l[0].distance(l[1]) > 0.0);
        }
        assert!(hatch_lines(Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 5.0)), 4.0).is_empty());
    }

    #[test]
    fn ticks_are_nice() {
        let labels = |unit, lo, hi, height| -> Vec<String> {
            value_ticks(unit, lo, hi, height, UnitPrefs::default()).into_iter().map(|t| t.1).collect()
        };
        assert_eq!(labels(Unit::Percent, 0.0, 100.0, 120.0), ["0%", "20%", "40%", "60%", "80%", "100%"]);
        assert_eq!(labels(Unit::Percent, 0.0, 100.0, 95.0), ["0%", "25%", "50%", "75%", "100%"]);
        assert_eq!(labels(Unit::Percent, 0.0, 100.0, 60.0), ["0%", "50%", "100%"]);
        assert_eq!(labels(Unit::Percent, 0.0, 100.0, 34.0), ["0%", "100%"]);
        assert_eq!(labels(Unit::Percent, 0.0, 0.5, 60.0), ["0.0%", "0.2%", "0.4%"], "small shares keep decimals");
        assert_eq!(labels(Unit::Celsius, 69.0, 92.0, 80.0), ["70 \u{b0}C", "80 \u{b0}C", "90 \u{b0}C"]);
        assert_eq!(labels(Unit::Celsius, 54.0, 57.5, 34.0).len(), 2, "never one label alone");
        assert_eq!(labels(Unit::Watts, 0.0, 311.0, 80.0), ["0 W", "100 W", "200 W", "300 W"]);
        assert_eq!(labels(Unit::Hertz, 0.0, 4.9e9, 60.0), ["0 GHz", "2 GHz", "4 GHz"]);
        assert_eq!(labels(Unit::Volts, 1.18, 1.23, 60.0), ["1.18 V", "1.20 V", "1.22 V"]);
        assert!(labels(Unit::Percent, 5.0, 5.0, 60.0).is_empty() && labels(Unit::None, f64::NAN, 1.0, 60.0).is_empty());
        assert_eq!(time_tick_step_ms(300_000.0, 3), 120_000.0);
    }

    #[test]
    fn byte_axes_step_in_powers_of_two_and_share_one_unit() {
        let gib = 1024f64.powi(3);
        let labels = |unit, hi, height| -> Vec<String> {
            value_ticks(unit, 0.0, hi, height, UnitPrefs::default()).into_iter().map(|t| t.1).collect()
        };
        assert_eq!(labels(Unit::Bytes, 32.0 * gib, 100.0), ["0 GiB", "8 GiB", "16 GiB", "24 GiB", "32 GiB"]);
        assert_eq!(labels(Unit::Bytes, 10.0 * gib, 80.0), ["0 GiB", "4 GiB", "8 GiB"]);
        assert_eq!(labels(Unit::Bytes, 1.6 * gib, 80.0), ["0.0 GiB", "0.5 GiB", "1.0 GiB", "1.5 GiB"]);
        assert_eq!(labels(Unit::BytesPerSec, 900.0 * 1024.0, 80.0), ["0 KiB/s", "256 KiB/s", "512 KiB/s", "768 KiB/s"]);
    }

    #[test]
    fn a_fahrenheit_axis_has_round_fahrenheit_numbers() {
        let ticks = value_ticks(Unit::Celsius, 20.0, 60.0, 80.0, UnitPrefs { fahrenheit: true });
        assert_eq!(
            ticks.iter().map(|t| t.1.as_str()).collect::<Vec<_>>(),
            ["80 \u{b0}F", "100 \u{b0}F", "120 \u{b0}F", "140 \u{b0}F"]
        );
        assert!((ticks[1].0 - 37.777).abs() < 0.01, "drawn where 100 degrees are");
    }

    #[test]
    fn value_labels_are_distinct_and_apart_on_every_axis() {
        let units = [
            Unit::Percent,
            Unit::Hertz,
            Unit::Celsius,
            Unit::Watts,
            Unit::Volts,
            Unit::Bytes,
            Unit::BytesPerSec,
            Unit::BitsPerSec,
            Unit::Count,
            Unit::CountPerSec,
            Unit::Seconds,
        ];
        for unit in units {
            // the lowest plot with an axis is about 36 points high (Hypsi Bench); under that, one label will do
            for (height, least) in [(24.0, 1), (36.0, 2), (60.0, 2), (90.0, 2), (140.0, 2), (300.0, 2)] {
                for k in 0..60 {
                    let hi = 0.013 * 1.9f64.powi(k);
                    for lo in [0.0, hi * 0.31, hi * 0.93] {
                        let ticks = value_ticks(unit, lo, hi, height, UnitPrefs::default());
                        let what = format!("{unit:?} {lo}..{hi} on {height}: {ticks:?}");
                        assert!(ticks.len() >= least && ticks.len() <= 15, "{what}");
                        assert!(ticks.windows(2).all(|w| w[0].1 != w[1].1 && w[0].0 < w[1].0), "{what}");
                        assert!(ticks.iter().all(|t| t.0 >= lo - hi * 1e-6 && t.0 <= hi * (1.0 + 1e-6)), "{what}");
                    }
                }
            }
        }
    }

    #[test]
    fn decimation_keeps_extremes() {
        let pts: Vec<Pos2> = (0..1000).map(|i| pos2(i as f32 * 0.1, if i == 500 { 99.0 } else { 1.0 })).collect();
        let d = decimate(&pts);
        assert!(d.len() < pts.len() / 2);
        assert!(d.iter().any(|p| p.y == 99.0));
    }

    #[test]
    fn readout_in_a_gap_is_a_state_not_a_number() {
        let mut s = GraphSeries::new(
            "CPU",
            Color32::WHITE,
            Unit::Percent,
            pts(&[(0.0, Some(10.0)), (1000.0, None), (2000.0, None), (3000.0, Some(30.0))]),
        );
        let (text, st) = readout_text(&s, 1500.0, 5000.0, UnitPrefs::default());
        assert_eq!(text, "waiting");
        assert_eq!(st, Some(DataState::Waiting));
        let (text, st) = readout_text(&s, 3000.0, 5000.0, UnitPrefs::default());
        assert_eq!(text, "30.0 %");
        assert_eq!(st, None);
        s.points = pts(&[(0.0, Some(1.0)), (100_000.0, Some(2.0))]);
        let (text, st) = readout_text(&s, 50_000.0, 5000.0, UnitPrefs::default());
        assert_eq!(text, "gap");
        assert_eq!(st, Some(DataState::Gap));
    }

    #[test]
    fn the_stretch_after_the_newest_sample_is_a_trailing_gap() {
        let p = pts(&[(0.0, Some(1.0)), (1000.0, Some(2.0))]);
        // a fresh series: nothing trailing
        assert!(segment_until(&p, 3000.0, Some(2500.0)).gaps.is_empty());
        // a stalled one: the newest sample is 60 s before "now"
        let seg = segment_until(&p, 3000.0, Some(61_000.0));
        assert_eq!(seg.gaps.len(), 1);
        assert_eq!((seg.gaps[0].t0, seg.gaps[0].t1, seg.gaps[0].cause), (1000.0, 61_000.0, GapCause::NoData));
        assert_eq!(seg.runs, vec![0..2], "the line itself still ends at the newest sample");
        let s = GraphSeries::new("m", Color32::WHITE, Unit::Percent, p);
        let (text, st) = readout_text_until(&s, 30_000.0, 3000.0, Some(61_000.0), UnitPrefs::default());
        assert_eq!((text.as_str(), st), ("gap", Some(DataState::Gap)));
        assert!(segment_until(&[], 3000.0, Some(9.0)).gaps.is_empty());
    }

    #[test]
    fn relative_ticks_are_whole_steps_back_from_now() {
        let now = 1_700_000_037_413.0;
        let ticks = time_ticks(now - 300_000.0, now, 60_000.0, XLabels::RelativeToNow(now));
        let text: Vec<String> = ticks.iter().map(|t| relative_label(t - now)).collect();
        assert_eq!(text, ["-5 min", "-4 min", "-3 min", "-2 min", "-1 min", "now"]);
        // clock labels stay on round clock times
        let utc = time_ticks(now - 300_000.0, now, 60_000.0, XLabels::Utc);
        assert!(utc.iter().all(|t| t % 60_000.0 == 0.0), "{utc:?}");
    }

    #[test]
    fn time_labels_are_exact_and_distinct_for_every_step() {
        for target in 1..=20 {
            for span in [5e3, 6e4, 3e5, 3.6e6, 7.2e6, 8.64e7, 1e9] {
                let step = time_tick_step_ms(span, target);
                for labels in [XLabels::RelativeToNow(1e12), XLabels::SinceStart] {
                    let hi = if labels == XLabels::SinceStart { span } else { 1e12 };
                    let text: Vec<String> = time_ticks(hi - span, hi, step, labels)
                        .iter()
                        .map(|t| {
                            if labels == XLabels::SinceStart { since_start_label(*t) } else { relative_label(t - 1e12) }
                        })
                        .collect();
                    let unique: std::collections::BTreeSet<&String> = text.iter().collect();
                    assert_eq!(unique.len(), text.len(), "{step}: {text:?}");
                }
            }
        }
        assert_eq!(relative_label(-150_000.0), "-2 min 30 s");
        assert_eq!(relative_label(-5_400_000.0), "-1 h 30 min");
    }

    #[test]
    fn a_finished_run_counts_from_its_start() {
        let ticks = time_ticks(0.0, 130_000.0, 60_000.0, XLabels::SinceStart);
        let text: Vec<String> = ticks.iter().map(|t| since_start_label(*t)).collect();
        assert_eq!(text, ["0 s", "1 min", "2 min"]);
    }

    #[test]
    fn the_newest_time_label_is_drawn_whole_inside_the_graph() {
        let series =
            [GraphSeries::new("m", Color32::WHITE, Unit::Percent, pts(&[(0.0, Some(1.0)), (60_000.0, Some(2.0))]))];
        let ctx = egui::Context::default();
        let mut area = egui::Rect::NOTHING;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(400.0);
            let graph = TimeGraph::new("g", "g", &series, (0.0, 60_000.0)).x_labels(XLabels::RelativeToNow(60_000.0));
            area = graph.show(ui).response.rect;
        });
        out.textures_delta.clear();
        let now = out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == "now" => Some(t.visual_bounding_rect()),
            _ => None,
        });
        let now = now.expect("a label for now");
        assert!(now.max.x <= area.max.x + 0.5 && now.min.x >= area.min.x, "{now:?} in {area:?}");
    }
}
