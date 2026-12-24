//! The Timeline: every recorded lane on one shared time axis (UI_DESIGN section 5).
//!
//! * lanes: recording state, tests (unfinished ones included), events, service changes, annotations and
//!   the metrics picked in the metric picker, with boot boundaries through all of them,
//! * zoom (`Ctrl`+scroll, buttons), pan (scroll, secondary drag, buttons), brush a range with the primary
//!   button, double click to fit,
//! * a brushed range enables *Export selection*, *Share selection* and *Create incident report*; they set
//!   the application's selection and navigate,
//! * the session picker works the same for the live session and any stored one,
//! * evidence links from other views arrive through [`crate::state::AppState::focus`].
//!
//! The UI thread does no I/O: sessions, the metric catalogue and the lanes are loaded by background jobs
//! through [`TimelineData`]. The real implementation reads the store with `hypsicare-analyze`; the demo one
//! generates a small synthetic world ([`demo`]) and is used with `--demo` and in the tests.

use super::{View, ViewCtx};
use crate::nav::{EvidenceTarget, ViewId};
use crate::services::jobs::{Async, AsyncStatus};
use crate::state::ExportEntry;
use crate::theme;
use crate::units::{format_hms_short, format_utc_clock, format_utc_datetime};
use crate::widgets::chips::verdict_chip;
use crate::widgets::{
    StateHints, caption, chip, describe_missing, page_header, sanitize_inline, severity_dot, state_label, text_width,
};
use egui::{RichText, Ui};
use hypsicare_analyze::query::{MetricEntry, SessionSummary, TestState};
use hypsicare_analyze::timeline::{EventLaneMode, RecordingState, Timeline, TimelineRequest, build_timeline};
use hypsicare_analyze::{AnalyzeError, Query, Scope};
use hypsicare_core::{
    CancelToken, EventOrigin, MetricId, Missing, Paths, SessionId, Severity, TimeRange, Unavailable, Verdict,
};
use hypsicare_store::{SessionState, Store};
use lanes::{LaneOptions, LaneState, Picked};
use std::sync::Arc;

#[path = "timeline/demo.rs"]
pub(crate) mod demo;
#[path = "timeline/lanes.rs"]
pub(crate) mod lanes;

/// How often a live session is re-read.
const LIVE_REFRESH_SECS: f64 = 5.0;
/// How long the view must rest before a zoomed window is re-queried with finer detail.
const SETTLE_SECS: f64 = 0.3;
/// The most metric graphs shown at once.
const MAX_METRICS: usize = 8;
/// Metrics shown when nothing was chosen, in preference order.
const DEFAULT_METRICS: [&str; 6] =
    ["cpu.total.util", "gpu.0.temp", "cpu.rapl.package_0.power", "gpu.0.fan_rpm", "hwmon.nvme.composite", "mem.used"];

/// Where the Timeline gets its data. Every call runs on a job thread.
pub(crate) trait TimelineData: Send + Sync {
    /// The stored sessions, newest first.
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing>;
    /// The metrics recorded in a session.
    fn catalogue(&self, session: &SessionId, cancel: &CancelToken) -> Result<Vec<MetricEntry>, Missing>;
    /// The lanes of a session.
    fn timeline(&self, req: &TimelineRequest, cancel: &CancelToken) -> Result<Timeline, Missing>;
}

/// The reason an analysis call failed, as a typed missing marker.
pub(crate) fn missing_of(e: &AnalyzeError) -> Missing {
    match e {
        AnalyzeError::UnknownSession(_) | AnalyzeError::UnknownMetric(_) => {
            Missing::with_detail(Unavailable::NotPresent, e.to_string())
        }
        AnalyzeError::OutOfScope { .. } => Missing::with_detail(Unavailable::PermissionDenied, e.to_string()),
        AnalyzeError::Cancelled => Missing::with_detail(Unavailable::NotSampled, "the request was cancelled"),
        AnalyzeError::NotApplicable(_) => Missing::with_detail(Unavailable::NotPresent, e.to_string()),
        other => Missing::with_detail(Unavailable::Error, other.to_string()),
    }
}

/// Lists the sessions newest first (the analysis returns them oldest first).
pub(crate) fn newest_first(mut v: Vec<SessionSummary>) -> Vec<SessionSummary> {
    v.sort_by(|a, b| b.id.cmp(&a.id));
    v
}

/// The real provider: reads the stored recordings through `hypsicare-analyze`.
pub(crate) struct StoreTimelineData {
    paths: Paths,
}

impl StoreTimelineData {
    /// A provider over the recordings under `paths`.
    pub(crate) fn new(paths: Paths) -> Self {
        Self { paths }
    }

    fn query(&self, cancel: &CancelToken) -> Query {
        Query::new(&Store::with_saved_results(&self.paths), Scope::All).with_cancel(cancel.clone())
    }
}

impl TimelineData for StoreTimelineData {
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        self.query(cancel).list_sessions().map(newest_first).map_err(|e| missing_of(&e))
    }

    fn catalogue(&self, session: &SessionId, cancel: &CancelToken) -> Result<Vec<MetricEntry>, Missing> {
        let q = self.query(cancel);
        q.session(session).and_then(|s| s.catalogue()).map_err(|e| missing_of(&e))
    }

    fn timeline(&self, req: &TimelineRequest, cancel: &CancelToken) -> Result<Timeline, Missing> {
        build_timeline(&self.query(cancel), req).map_err(|e| missing_of(&e))
    }
}

/// The deterministic demo provider.
pub(crate) struct DemoTimelineData {
    world: demo::World,
}

impl DemoTimelineData {
    /// A demo world at `now_ms`.
    pub(crate) fn new(now_ms: i64) -> Self {
        Self { world: demo::World::new(now_ms) }
    }
}

impl TimelineData for DemoTimelineData {
    fn sessions(&self, _: &CancelToken) -> Result<Vec<SessionSummary>, Missing> {
        Ok(self.world.summaries())
    }

    fn catalogue(&self, session: &SessionId, _: &CancelToken) -> Result<Vec<MetricEntry>, Missing> {
        self.world
            .def(session)
            .map(|d| self.world.catalogue(&d))
            .ok_or_else(|| Missing::not_present(format!("session {session}")))
    }

    fn timeline(&self, req: &TimelineRequest, _: &CancelToken) -> Result<Timeline, Missing> {
        let d = self.world.def(&req.session).ok_or_else(|| Missing::not_present(format!("session {}", req.session)))?;
        Ok(self.world.timeline(
            &d,
            req.range,
            req.event_filter.min_severity,
            &req.metrics,
            req.max_event_ticks,
            req.metric_buckets,
        ))
    }
}

/// The provider for the data source in `ctx`: demo data in `--demo`, the stored recordings otherwise.
pub(crate) fn provider_for(ctx: &ViewCtx<'_>) -> Arc<dyn TimelineData> {
    if ctx.state.synthetic {
        Arc::new(DemoTimelineData::new(ctx.now_ms()))
    } else {
        Arc::new(StoreTimelineData::new(ctx.state.paths.clone()))
    }
}

/// One-line description of a session for the picker and the headers.
pub(crate) fn session_label(s: &SessionSummary) -> String {
    let start = s.start_ms.map_or_else(|| "unknown start".to_string(), format_utc_datetime);
    let state = match s.state {
        Some(SessionState::Active) => "recording now",
        Some(SessionState::EndedCleanly(_)) => "stopped normally",
        Some(SessionState::Unterminated) => "ended without a stop record",
        None => "state unknown",
    };
    format!("{start} UTC · {state}")
}

/// What was asked of the lanes job; a changed ask starts a new job.
#[derive(Debug, Clone, PartialEq)]
struct Ask {
    session: SessionId,
    range: Option<TimeRange>,
    min_severity: Severity,
    metrics: Vec<MetricId>,
}

/// Severity floors the picker offers.
const SEVERITY_CHOICES: [(Severity, &str); 5] = [
    (Severity::Info, "Info and worse"),
    (Severity::Notice, "Notice and worse"),
    (Severity::Warning, "Warning and worse"),
    (Severity::Error, "Error and worse"),
    (Severity::Critical, "Critical and worse"),
];

/// The word for a severity floor, as used in "at Warning or worse".
fn floor_name(floor: Severity) -> &'static str {
    SEVERITY_CHOICES.iter().find(|c| c.0 == floor).map_or("Warning", |c| c.1.trim_end_matches(" and worse"))
}

/// How many events of the loaded lane lie in `window`, in words, and whether that is exactly one. A lane that
/// was binned or cut off only knows bounds, and says so instead of guessing.
fn events_within(tl: &Timeline, window: TimeRange) -> (String, bool) {
    let lane = &tl.lanes.events;
    let inside = |r: TimeRange| window.start_ms <= r.start_ms && window.end_ms >= r.end_ms;
    let (least, most) = if inside(tl.range) {
        (lane.total, lane.total)
    } else if lane.mode == EventLaneMode::Ticks {
        let n = lane.ticks.iter().filter(|e| (window.start_ms..=window.end_ms).contains(&e.at.wall_ms)).count() as u64;
        (n, n)
    } else {
        lane.density.iter().filter(|b| b.range.intersect(&window).is_some()).fold((0, 0), |(a, b), d| {
            (a + if inside(d.range) { u64::from(d.total) } else { 0 }, b + u64::from(d.total))
        })
    };
    if lane.truncated {
        (format!("at least {least}"), false)
    } else if least == most {
        (least.to_string(), least == 1)
    } else {
        (format!("between {least} and {most}"), false)
    }
}

/// The Timeline view.
pub struct TimelineView {
    data: Option<Arc<dyn TimelineData>>,
    sessions: Async<Vec<SessionSummary>>,
    sessions_at: Option<f64>,
    catalogue: Async<Vec<MetricEntry>>,
    catalogue_for: Option<SessionId>,
    /// The loaded lanes with the severity floor they were read with (the picker may already say another).
    timeline: Async<(Severity, Timeline)>,
    asked: Option<Ask>,
    asked_at: f64,
    session: Option<SessionId>,
    synced: Option<SessionId>,
    metrics: Vec<MetricId>,
    metrics_touched: bool,
    metric_filter: String,
    min_severity: Severity,
    lanes: LaneState,
    selection: Option<TimeRange>,
    query_range: Option<TimeRange>,
    view_changed_at: Option<f64>,
    pending_focus: Option<(Option<MetricId>, TimeRange)>,
    /// The event an evidence link pointed at (shown with a link to Events while its window is on screen).
    focus_origin: Option<EventOrigin>,
    /// An evidence link asked for a range the shown recording does not cover: (asked, covered).
    focus_miss: Option<(TimeRange, TimeRange)>,
}

impl Default for TimelineView {
    fn default() -> Self {
        Self {
            data: None,
            sessions: Async::default(),
            sessions_at: None,
            catalogue: Async::default(),
            catalogue_for: None,
            timeline: Async::default(),
            asked: None,
            asked_at: 0.0,
            session: None,
            synced: None,
            metrics: Vec::new(),
            metrics_touched: false,
            metric_filter: String::new(),
            min_severity: Severity::Warning,
            lanes: LaneState::default(),
            selection: None,
            query_range: None,
            view_changed_at: None,
            pending_focus: None,
            focus_origin: None,
            focus_miss: None,
        }
    }
}

impl TimelineView {
    fn take_focus(&mut self, ctx: &mut ViewCtx<'_>) {
        if !matches!(ctx.state.focus, Some(EvidenceTarget::Metric { .. } | EvidenceTarget::Timeline { .. })) {
            return;
        }
        match ctx.state.focus.take() {
            Some(EvidenceTarget::Metric { metric, range }) => self.pending_focus = Some((Some(metric), range)),
            Some(EvidenceTarget::Timeline { session, range, origin }) => {
                if let Some(s) = session {
                    // `resolve_session` switches to it once the list is loaded
                    ctx.state.selected_session = Some(s);
                }
                self.focus_origin = origin;
                self.pending_focus = Some((None, range));
            }
            _ => {}
        }
    }

    fn provider(&mut self, ctx: &ViewCtx<'_>) -> Arc<dyn TimelineData> {
        Arc::clone(self.data.get_or_insert_with(|| provider_for(ctx)))
    }

    /// Switches session: forgets the window, the selection and the picked item.
    fn choose_session(&mut self, ctx: &mut ViewCtx<'_>, id: SessionId) {
        if self.session.as_ref() == Some(&id) {
            return;
        }
        self.session = Some(id.clone());
        self.synced = Some(id.clone());
        ctx.state.selected_session = Some(id);
        self.lanes = LaneState::default();
        self.selection = None;
        self.query_range = None;
        self.view_changed_at = None;
        self.catalogue.clear();
        self.catalogue_for = None;
        self.timeline.clear();
        self.asked = None;
    }

    fn load_sessions(&mut self, ui: &Ui, ctx: &mut ViewCtx<'_>) {
        let now = ui.input(|i| i.time);
        self.sessions.poll();
        let due = self.sessions_at.is_none_or(|t| now - t >= LIVE_REFRESH_SECS);
        if !self.sessions.is_loading() && due {
            let data = self.provider(ctx);
            self.sessions.start(&ctx.services.jobs, "timeline-sessions", move |c| data.sessions(c));
            self.sessions_at = Some(now);
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(LIVE_REFRESH_SECS));
    }

    /// Picks the session to show: what the shell selected, else the one that is recording, else the newest.
    fn resolve_session(&mut self, ctx: &mut ViewCtx<'_>) {
        let Some(list) = self.sessions.value() else { return };
        if list.is_empty() {
            return;
        }
        let wanted = ctx.state.selected_session.clone().filter(|s| list.iter().any(|x| &x.id == s));
        if let Some(w) = wanted
            && self.synced.as_ref() != Some(&w)
        {
            self.choose_session(ctx, w);
            return;
        }
        if self.session.as_ref().is_some_and(|s| list.iter().any(|x| &x.id == s)) {
            // An evidence link without a recording (a live metric, say) asks for a time range: when the shown
            // recording does not cover it but another does, switch to that one.
            if let Some((_, r)) = self.pending_focus
                && ctx.state.selected_session.is_none()
                && let Some(cur) = list.iter().find(|x| Some(&x.id) == self.session.as_ref())
                && cur.span.is_none_or(|sp| sp.intersect(&r).is_none())
                && let Some(other) = list.iter().find(|s| s.span.is_some_and(|sp| sp.intersect(&r).is_some()))
            {
                let id = other.id.clone();
                self.choose_session(ctx, id);
            }
            return;
        }
        let covering = self
            .pending_focus
            .as_ref()
            .map(|(_, r)| *r)
            .and_then(|r| list.iter().find(|s| s.span.is_some_and(|sp| sp.intersect(&r).is_some())));
        let pick = covering
            .or_else(|| list.iter().find(|s| s.state == Some(SessionState::Active)))
            .or_else(|| list.first())
            .map(|s| s.id.clone());
        if let Some(id) = pick {
            self.choose_session(ctx, id);
        }
    }

    fn load_catalogue(&mut self, ctx: &mut ViewCtx<'_>) {
        self.catalogue.poll();
        let Some(session) = self.session.clone() else { return };
        if self.catalogue_for.as_ref() != Some(&session) {
            let data = self.provider(ctx);
            let s = session.clone();
            self.catalogue.start(&ctx.services.jobs, "timeline-catalogue", move |c| data.catalogue(&s, c));
            self.catalogue_for = Some(session);
        }
        if !self.metrics_touched
            && let Some(cat) = self.catalogue.value()
        {
            let mut chosen: Vec<MetricId> = DEFAULT_METRICS
                .iter()
                .map(|m| MetricId::new(*m))
                .filter(|m| cat.iter().any(|c| &c.id == m))
                .take(5)
                .collect();
            if chosen.is_empty() {
                chosen = cat.iter().take(3).map(|c| c.id.clone()).collect();
            }
            self.metrics = chosen;
        }
    }

    /// A line for the event an evidence link pointed at, with the way to its full detail in Events.
    fn focus_origin_line(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let Some(o) = self.focus_origin.clone() else { return };
        let mut clear = false;
        ui.horizontal_wrapped(|ui| {
            caption(ui, "The window around the event you followed is selected.");
            ctx.evidence_link(ui, "Open the event in Events", &EvidenceTarget::Event(o));
            if ui.button("Hide").clicked() {
                clear = true;
            }
        });
        if clear {
            self.focus_origin = None;
        }
    }

    fn apply_focus(&mut self, ctx: &mut ViewCtx<'_>, span: TimeRange) {
        let Some((metric, range)) = self.pending_focus.take() else { return };
        if let Some(metric) = metric {
            if !self.metrics.contains(&metric) && self.metrics.len() < MAX_METRICS {
                self.metrics.push(metric);
            }
            self.metrics_touched = true;
        }
        self.focus_miss = range.intersect(&span).is_none().then_some((range, span));
        let pad = (range.len_ms() / 2).max(5_000);
        let window = TimeRange::new(range.start_ms.saturating_sub(pad), range.end_ms.saturating_add(pad));
        let window = window.intersect(&span).unwrap_or(span);
        self.lanes.show_range(window, (span.start_ms as f64, span.end_ms as f64));
        self.query_range = Some(window);
        self.selection = range.intersect(&span);
        ctx.state.time_selection = self.selection;
    }

    fn ask(&self) -> Option<Ask> {
        Some(Ask {
            session: self.session.clone()?,
            range: self.query_range,
            min_severity: self.min_severity,
            metrics: self.metrics.clone(),
        })
    }

    fn load_timeline(&mut self, ui: &Ui, ctx: &mut ViewCtx<'_>, live: bool) {
        self.timeline.poll();
        if self.catalogue.status() == AsyncStatus::Loading || self.catalogue.status() == AsyncStatus::Idle {
            return;
        }
        let now = ui.input(|i| i.time);
        let Some(ask) = self.ask() else { return };
        let stale = live && !self.timeline.is_loading() && now - self.asked_at >= LIVE_REFRESH_SECS;
        if self.asked.as_ref() != Some(&ask) || stale {
            let mut req = TimelineRequest::new(ask.session.clone());
            req.range = ask.range;
            req.event_filter.min_severity = Some(ask.min_severity);
            req.metrics = ask.metrics.clone();
            let data = self.provider(ctx);
            let floor = ask.min_severity;
            self.timeline
                .start(&ctx.services.jobs, "timeline-lanes", move |c| data.timeline(&req, c).map(|tl| (floor, tl)));
            self.asked = Some(ask);
            self.asked_at = now;
        }
    }

    /// After the window rested, asks for finer detail when zoomed in, or for the whole session when fitted.
    fn refine(&mut self, ui: &Ui, tl_range: TimeRange, span: TimeRange) {
        let Some(at) = self.view_changed_at else { return };
        let now = ui.input(|i| i.time);
        if now - at < SETTLE_SECS {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
            return;
        }
        self.view_changed_at = None;
        let Some((v0, v1)) = self.lanes.view else {
            self.query_range = None;
            return;
        };
        let width = (v1 - v0).max(1.0);
        let covers = tl_range.start_ms as f64 <= v0 && tl_range.end_ms as f64 >= v1;
        let too_coarse = tl_range.len_ms() as f64 > 6.0 * width;
        if covers && !too_coarse {
            return;
        }
        let pad = width * 0.5;
        let want = TimeRange::new((v0 - pad) as i64, (v1 + pad) as i64);
        let want = want.intersect(&span).unwrap_or(span);
        self.query_range = if want.len_ms() as f64 >= 0.9 * span.len_ms() as f64 { None } else { Some(want) };
    }

    fn toolbar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let sessions: Vec<SessionSummary> = self.sessions.value().cloned().unwrap_or_default();
        let current = self.session.clone();
        ui.horizontal_wrapped(|ui| {
            let shown = sessions
                .iter()
                .find(|s| Some(&s.id) == current.as_ref())
                .map_or_else(|| "none".to_string(), session_label);
            let mut picked: Option<SessionId> = None;
            labelled_combo(ui, "Recording", 300.0, shown, |ui| {
                for s in &sessions {
                    let is = Some(&s.id) == current.as_ref();
                    if crate::widgets::selectable_label(ui, is, session_label(s)).clicked() {
                        picked = Some(s.id.clone());
                    }
                }
            });
            if let Some(id) = picked {
                self.choose_session(ctx, id);
            }
            let before = self.min_severity;
            let name = SEVERITY_CHOICES.iter().find(|c| c.0 == self.min_severity).map_or("Warning and worse", |c| c.1);
            labelled_combo(ui, "Events", 150.0, name.to_string(), |ui| {
                for (sev, label) in SEVERITY_CHOICES {
                    crate::widgets::selectable_value(ui, &mut self.min_severity, sev, label);
                }
            });
            if before != self.min_severity {
                self.lanes.picked = None;
            }
            self.metric_picker(ui);
        });
    }

    fn metric_picker(&mut self, ui: &mut Ui) {
        let label = format!("Metrics ({})", self.metrics.len());
        let config =
            egui::containers::menu::MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        let wide = (ui.ctx().content_rect().width() - 40.0).min(340.0);
        let (button, _) = egui::containers::menu::MenuButton::new(label).config(config).ui(ui, |ui| {
            ui.set_min_width(wide);
            ui.add(
                egui::TextEdit::singleline(&mut self.metric_filter)
                    .hint_text("Search metrics")
                    .desired_width(wide - 20.0),
            );
            let needle = self.metric_filter.trim().to_lowercase();
            let cat: Vec<MetricEntry> = self.catalogue.value().cloned().unwrap_or_default();
            let mut toggle: Option<MetricId> = None;
            // Chosen metrics this session does not have stay listed so they can be removed again.
            let absent: Vec<MetricId> =
                self.metrics.iter().filter(|m| !cat.iter().any(|c| &c.id == *m)).cloned().collect();
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for m in &absent {
                    let mut on = true;
                    if ui
                        .checkbox(
                            &mut on,
                            format!("{} (not recorded in this session)", sanitize_inline(m.as_str(), 60)),
                        )
                        .changed()
                    {
                        toggle = Some(m.clone());
                    }
                }
                for c in &cat {
                    let text = format!("{} · {}", sanitize_inline(&c.label, 48), sanitize_inline(c.id.as_str(), 48));
                    if !needle.is_empty() && !text.to_lowercase().contains(&needle) {
                        continue;
                    }
                    let mut on = self.metrics.contains(&c.id);
                    if ui.checkbox(&mut on, text).changed() {
                        toggle = Some(c.id.clone());
                    }
                }
                if cat.is_empty() && absent.is_empty() {
                    caption(ui, "No metrics are listed for this recording.");
                }
            });
            if let Some(m) = toggle {
                self.metrics_touched = true;
                if let Some(i) = self.metrics.iter().position(|x| *x == m) {
                    self.metrics.remove(i);
                } else if self.metrics.len() < MAX_METRICS {
                    self.metrics.push(m);
                }
            }
            if ui.button("Clear all").clicked() {
                self.metrics_touched = true;
                self.metrics.clear();
            }
            if self.metrics.len() >= MAX_METRICS {
                caption(ui, format!("At most {MAX_METRICS} graphs are shown at once."));
            }
        });
        button.on_hover_text("Choose which measurements are drawn as graphs");
    }

    fn zoom_bar(&mut self, ui: &mut Ui, tl: &Timeline, span: TimeRange) {
        let bounds = (span.start_ms as f64, span.end_ms as f64);
        ui.horizontal_wrapped(|ui| {
            let mut changed = false;
            if ui.button("Earlier").on_hover_text("Pan half a window earlier").clicked() {
                self.lanes.pan_by(tl, bounds, -0.5);
                changed = true;
            }
            if ui.button("Later").on_hover_text("Pan half a window later").clicked() {
                self.lanes.pan_by(tl, bounds, 0.5);
                changed = true;
            }
            ui.separator();
            if ui.button("Zoom in").on_hover_text("Show half as much time").clicked() {
                self.lanes.zoom_by(tl, bounds, 2.0);
                changed = true;
            }
            if ui.button("Zoom out").on_hover_text("Show twice as much time").clicked() {
                self.lanes.zoom_by(tl, bounds, 0.5);
                changed = true;
            }
            if ui
                .button("Fit")
                .on_hover_text("Reset the zoom: show the whole recording (double click on the lanes does the same)")
                .clicked()
            {
                self.lanes.view = None;
                self.query_range = None;
                changed = true;
            }
            if changed {
                self.view_changed_at = Some(ui.input(|i| i.time));
            }
        });
        caption(
            ui,
            "Drag across the lanes to select a range. Ctrl+scroll zooms; scroll sideways or drag with the right button to pan; click a mark for its details.",
        );
    }

    /// The plain answer before the lanes: the time on screen and what it holds.
    fn answer(&self, ui: &mut Ui, floor: Severity, tl: &Timeline, span: TimeRange, live: bool) {
        let (v0, v1) = self.lanes.effective_view(tl);
        // a live recording grows between two readings, so its ends never match exactly
        // (never more than a tenth of the time on screen, and only there: elsewhere a few ms of rounding)
        let slack = if live { (2.0 * LIVE_REFRESH_SECS * 1000.0) as i64 } else { 5 };
        let all = TimeRange::new(span.start_ms.min(tl.range.start_ms), span.end_ms.max(tl.range.end_ms));
        let seen = TimeRange::new(v0 as i64, v1 as i64);
        let seen = seen.intersect(&all).unwrap_or(seen);
        let slack = slack.min(seen.len_ms() / 10).max(5);
        let at_end = seen.end_ms >= all.end_ms.saturating_sub(slack);
        let mut text = format!(
            "Showing {} to {} UTC ({})",
            format_utc_clock(seen.start_ms),
            format_utc_clock(seen.end_ms),
            format_hms_short((seen.len_ms() / 1000).max(0) as u64),
        );
        let read = tl.range.start_ms <= seen.start_ms.saturating_add(5)
            && tl.range.end_ms >= seen.end_ms.saturating_sub(if at_end { slack } else { 5 });
        if !read {
            // zoomed out or panned past what was read: counts of the old stretch would be wrong here
            text.push_str(if self.timeline.error().is_some() {
                ". This stretch has not been read, so nothing is counted."
            } else {
                ". Counting what is on screen…"
            });
        } else {
            let (events, one) = events_within(tl, seen);
            let tests = tl.lanes.tests.iter().filter(|b| b.range.intersect(&seen).is_some());
            let (tests, unfinished) =
                tests.fold((0, 0), |(n, u), b| (n + 1, u + usize::from(b.state == TestState::Unfinished)));
            let gaps = tl
                .lanes
                .recording
                .iter()
                .filter(|s| matches!(s.state, RecordingState::Gap { .. } | RecordingState::NotRecorded { .. }))
                .filter(|s| s.range.intersect(&seen).is_some())
                .count();
            text.push_str(&format!(
                ": {events} {} at {} or worse, {tests} {}",
                if one { "event" } else { "events" },
                floor_name(floor),
                if tests == 1 { "test" } else { "tests" },
            ));
            if unfinished > 0 {
                text.push_str(&format!(" ({unfinished} without a result)"));
            }
            let whole = seen.start_ms <= all.start_ms.saturating_add(slack) && at_end;
            text.push_str(&format!(
                ", {gaps} {} in {}.",
                if gaps == 1 { "gap" } else { "gaps" },
                if whole { "the recording" } else { "this range" },
            ));
        }
        crate::widgets::summary_line(ui, text);
    }

    fn selection_bar(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, span: TimeRange) {
        let t = ctx.tokens();
        let Some(sel) = self.selection else {
            caption(ui, "No range selected. Drag across the lanes to select one.");
            return;
        };
        card(ui, &t, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Selected").strong());
                ui.label(format!(
                    "{} to {} UTC ({})",
                    format_utc_clock(sel.start_ms),
                    format_utc_clock(sel.end_ms),
                    format_hms_short((sel.len_ms() / 1000).max(0) as u64)
                ));
                if ui.button("Zoom to selection").clicked() {
                    self.lanes.show_range(sel, (span.start_ms as f64, span.end_ms as f64));
                    self.view_changed_at = Some(ui.input(|i| i.time));
                }
                if ui.button("Clear selection").clicked() {
                    self.selection = None;
                    ctx.state.time_selection = None;
                }
                ui.separator();
                if ui.button("Export selection").on_hover_text("Collect this range for a file export").clicked() {
                    self.hand_off(ctx, sel, ViewId::Export);
                }
                if ui
                    .button("Share selection")
                    .on_hover_text("Collect this range to share with an AI assistant")
                    .clicked()
                {
                    self.hand_off(ctx, sel, ViewId::AiAccess);
                }
                if ui
                    .button("Create incident report")
                    .on_hover_text("Analyse what happened around this range")
                    .clicked()
                {
                    self.hand_off(ctx, sel, ViewId::Incident);
                }
            });
        });
    }

    /// Records the range as the application's selection and goes to `to`.
    fn hand_off(&self, ctx: &mut ViewCtx<'_>, range: TimeRange, to: ViewId) {
        if to != ViewId::Incident {
            let sev = SEVERITY_CHOICES.iter().find(|c| c.0 == self.min_severity).map_or("", |c| c.1);
            let ex = ctx.export();
            ex.clear();
            if let Some(s) = &self.session {
                ex.add(ExportEntry::Session(s.clone()));
            }
            for m in &self.metrics {
                ex.add(ExportEntry::Metric { metric: m.clone(), range });
            }
            ex.filters.push(format!("events: {sev}"));
            ex.event_filter =
                Some(hypsicare_core::EventFilter { min_severity: Some(self.min_severity), ..Default::default() });
        }
        ctx.state.share_range(range, self.session.clone(), to);
    }

    fn body(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        let Some(list) = self.sessions.value() else {
            self.sessions_state(ui);
            return;
        };
        if list.is_empty() {
            let t = ctx.tokens();
            card(ui, &t, |ui| {
                ui.label(RichText::new("No recordings are stored yet").strong());
                caption(
                    ui,
                    "Recordings are written while Hypsicare is running with recording on. Stored sessions then appear here and in the Previous run view.",
                );
                if ui.button("Open recorder settings").clicked() {
                    ctx.navigate(ViewId::Settings);
                }
            });
            return;
        }
        let span = self
            .session
            .as_ref()
            .and_then(|s| list.iter().find(|x| &x.id == s))
            .and_then(|s| s.span)
            .unwrap_or_else(|| TimeRange::new(0, 1));
        let live = self
            .session
            .as_ref()
            .and_then(|s| list.iter().find(|x| &x.id == s))
            .is_some_and(|s| s.state == Some(SessionState::Active));
        self.apply_focus(ctx, span);
        self.load_catalogue(ctx);
        self.load_timeline(ui, ctx, live);
        self.toolbar(ui, ctx);
        self.focus_origin_line(ui, ctx);
        if let Some((asked, covered)) = self.focus_miss {
            ui.colored_label(
                ctx.tokens().warn,
                format!(
                    "The range {} to {} UTC is not in this recording, which covers {} to {} UTC. Choose the recording that covers it in the list above.",
                    format_utc_datetime(asked.start_ms),
                    format_utc_clock(asked.end_ms),
                    format_utc_datetime(covered.start_ms),
                    format_utc_clock(covered.end_ms),
                ),
            );
        }
        ui.add_space(theme::SPACE);
        match (self.timeline.value().cloned(), self.timeline.error().cloned()) {
            (Some((floor, tl)), error) => {
                if let Some(m) = error {
                    state_label(ui, &describe_missing(&m, &StateHints::thing("the timeline")));
                    caption(ui, "The recording could not be read again. The lanes below are from the earlier reading.");
                    if ui.button("Try again").clicked() {
                        self.asked = None;
                    }
                }
                self.answer(ui, floor, &tl, span, live);
                ui.add_space(theme::SPACE / 2.0);
                self.zoom_bar(ui, &tl, span);
                ui.add_space(theme::SPACE / 2.0);
                self.lane_stack(ui, ctx, floor, &tl, span);
                ui.add_space(theme::SPACE);
                self.selection_bar(ui, ctx, span);
                ui.add_space(theme::SPACE / 2.0);
                picked_card(ui, ctx, &mut self.lanes);
                self.notes(ui, &tl);
                self.refine(ui, tl.range, span);
            }
            (None, Some(m)) => {
                state_label(ui, &describe_missing(&m, &StateHints::thing("the timeline")));
                caption(ui, "The recording could not be read.");
                if ui.button("Try again").clicked() {
                    self.asked = None;
                }
            }
            (None, None) => {
                crate::widgets::loading(ui, "Reading the recording…");
            }
        }
    }

    fn lane_stack(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>, floor: Severity, tl: &Timeline, span: TimeRange) {
        let events_empty = format!("No events at {} or worse", floor_name(floor));
        let opts = LaneOptions {
            id: "timeline",
            prefs: ctx.prefs(),
            bounds: (span.start_ms as f64, span.end_ms as f64),
            // taller graphs where the window has the room
            graph_height: ((ui.ctx().content_rect().height() - 520.0) / tl.lanes.metrics.len().max(1) as f32)
                .clamp(88.0, 160.0),
            selection: self.selection,
            interactive: true,
            marker: None,
            events_empty: &events_empty,
        };
        let out = self.lanes.show(ui, tl, &opts);
        if out.view_changed {
            self.view_changed_at = Some(ui.input(|i| i.time));
            if out.reset {
                self.query_range = None;
            }
        }
        if let Some(r) = out.brushed {
            self.selection = Some(r);
            ctx.state.time_selection = Some(r);
        }
    }

    /// What the lanes could not show, stated plainly.
    fn notes(&self, ui: &mut Ui, tl: &Timeline) {
        for m in &tl.missing {
            caption(ui, format!("Missing: {}", sanitize_inline(m, 240)));
        }
        if tl.skipped_frames > 0 {
            caption(ui, format!("{} damaged records were skipped while reading.", tl.skipped_frames));
        }
        if tl.clamped {
            caption(ui, "The requested range was clipped to the recording.");
        }
        if self.timeline.is_loading() {
            caption(ui, "Refreshing…");
        }
    }

    fn sessions_state(&mut self, ui: &mut Ui) {
        if let Some(m) = self.sessions.error().cloned() {
            state_label(ui, &describe_missing(&m, &StateHints::thing("the recordings")));
            caption(ui, "Stored recordings could not be listed.");
            if ui.button("Try again").clicked() {
                self.sessions_at = None;
            }
        } else {
            crate::widgets::loading(ui, "Looking for recordings…");
        }
    }
}

/// The card of the item picked in the lanes, with links to where it lives. Shown under the lane stack.
pub(crate) fn picked_card(ui: &mut Ui, ctx: &mut ViewCtx<'_>, lanes: &mut LaneState) {
    let Some(p) = lanes.picked.clone() else { return };
    let t = ctx.tokens();
    card(ui, &t, |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            if ui.button("Close").clicked() {
                lanes.picked = None;
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Min).with_main_wrap(true), |ui| match &p {
                Picked::Event(e) => {
                    severity_dot(ui, e.severity);
                    ui.label(RichText::new(sanitize_inline(&e.title, 300)).strong());
                }
                Picked::Test(b) => {
                    ui.label(RichText::new(sanitize_inline(b.name.as_deref().unwrap_or("Unnamed test"), 120)).strong());
                    match b.state {
                        TestState::Running => {
                            chip(ui, "Running", t.accent, false);
                        }
                        TestState::Unfinished => {
                            chip(ui, "Interrupted", t.warn, false);
                        }
                        TestState::Finished => {
                            verdict_chip(ui, &b.verdict);
                        }
                    }
                }
                Picked::Service(s) => {
                    ui.label(
                        RichText::new(format!(
                            "{}: {} to {}",
                            sanitize_inline(&s.unit, 80),
                            sanitize_inline(&s.from, 40),
                            sanitize_inline(&s.to, 40)
                        ))
                        .strong(),
                    );
                }
                Picked::Note(n) => {
                    ui.label(RichText::new(sanitize_inline(&n.text, 300)).strong());
                }
                Picked::Boot(b) => {
                    ui.label(RichText::new(format!("Boot {}", sanitize_inline(&b.label, 16))).strong());
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            caption(ui, format!("at {} UTC", format_utc_datetime(p.at_ms())));
            match &p {
                Picked::Event(e) => {
                    caption(ui, format!("source: {}", format!("{:?}", e.source).to_lowercase()));
                    if let Some(o) = p.origin() {
                        ctx.evidence_link(ui, "Open in Events", &EvidenceTarget::Event(o));
                    }
                }
                Picked::Test(b) => {
                    if b.state == TestState::Unfinished {
                        caption(ui, "The recording ended while this test was running.");
                    }
                    if b.state == TestState::Finished && matches!(b.verdict, Verdict::ProblemsDetected { .. }) {
                        caption(ui, format!("{} problems recorded", b.error_count));
                    }
                    ctx.evidence_link(ui, "Open in Results", &EvidenceTarget::TestRun(b.run.clone()));
                }
                Picked::Service(s) => {
                    ctx.evidence_link(ui, "Open in Services", &EvidenceTarget::Unit(s.unit.clone()));
                }
                Picked::Note(_) | Picked::Boot(_) => {}
            }
        });
    });
}

/// A combo box with its label in front of it (above it when there is little room) and as its accessible name.
/// It is never wider than the page; a longer selection is shortened and shown in full in the tooltip.
pub(crate) fn labelled_combo<R>(
    ui: &mut Ui,
    label: &str,
    width: f32,
    selected: String,
    add: impl FnOnce(&mut Ui) -> R,
) {
    // the whole row, not what is left of it: inside a wrapping row the rest may be a sliver
    let room = ui.max_rect().width();
    let text_w = text_width(ui, label, &egui::TextStyle::Body);
    let padding = 2.0 * ui.spacing().button_padding.x + ui.spacing().icon_width;
    // label and box stay on one row whenever they fit on one
    let need = text_w + ui.spacing().item_spacing.x + width + padding;
    let stacked = need > room;
    if !stacked && need > ui.available_size_before_wrap().x {
        ui.end_row();
    }
    let most = if stacked { room } else { room - text_w - ui.spacing().item_spacing.x } - padding;
    let full = selected.clone();
    let name = label.to_string();
    let combo = |ui: &mut Ui| {
        let r = egui::ComboBox::from_id_salt(("labelled-combo", label))
            .width(width.min(most).max(60.0))
            .truncate()
            .selected_text(selected)
            .show_ui(ui, add);
        r.response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, name.clone()));
        r.response.on_hover_text(full);
    };
    if stacked {
        ui.label(label);
        ui.end_row();
        combo(ui);
        ui.end_row();
    } else {
        // one item of the wrapping row, as high as the box, so that the label is centred on a new row too
        let size = egui::vec2(need, ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(size, egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.label(label);
            combo(ui);
        });
    }
}

pub(crate) use crate::widgets::card;

impl View for TimelineView {
    fn id(&self) -> ViewId {
        ViewId::Timeline
    }

    fn on_show(&mut self, ctx: &mut ViewCtx<'_>) {
        self.take_focus(ctx);
        self.sessions_at = None;
        self.asked = None;
    }

    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {
        self.timeline.cancel();
        self.catalogue.cancel();
        self.sessions.cancel();
        self.catalogue_for = None;
    }

    fn ui(&mut self, ui: &mut Ui, ctx: &mut ViewCtx<'_>) {
        self.take_focus(ctx);
        self.load_sessions(ui, ctx);
        self.resolve_session(ctx);
        egui::ScrollArea::vertical()
            .id_salt("timeline-page")
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL | egui::scroll_area::ScrollSource::SCROLL_BAR)
            .show(ui, |ui| {
                ui.add_space(theme::SPACE);
                let t = ctx.tokens();
                page_header(ui, &t, "Timeline", "Everything that was recorded, on one time axis.", |_| {});
                ui.add_space(theme::SPACE);
                self.body(ui, ctx);
                ui.add_space(theme::SPACE);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_analyze::timeline::DensityBucket;

    #[test]
    fn a_binned_or_cut_off_event_lane_gives_bounds_never_a_guess() {
        let data = DemoTimelineData::new(1_797_735_600_000);
        let cancel = CancelToken::new();
        let session = data.sessions(&cancel).map(|l| l[0].id.clone()).unwrap_or_else(|m| panic!("{m:?}"));
        let mut tl = data.timeline(&TimelineRequest::new(session), &cancel).unwrap_or_else(|m| panic!("{m:?}"));
        tl.range = TimeRange::new(0, 100);
        let bucket = |a, b, total| DensityBucket { range: TimeRange::new(a, b), by_severity: vec![0; 8], total };
        tl.lanes.events.mode = EventLaneMode::Density;
        tl.lanes.events.total = 12;
        tl.lanes.events.truncated = false;
        tl.lanes.events.density = vec![bucket(0, 50, 5), bucket(50, 100, 7)];
        let say = |tl: &Timeline, a, b| events_within(tl, TimeRange::new(a, b)).0;
        assert_eq!(say(&tl, 0, 100), "12");
        assert_eq!(say(&tl, 0, 75), "between 5 and 12");
        assert_eq!(say(&tl, 0, 50), "5");
        tl.lanes.events.truncated = true;
        assert_eq!(say(&tl, 0, 100), "at least 12");
        assert_eq!(say(&tl, 0, 75), "at least 5");
    }
}
