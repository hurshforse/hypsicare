//! Unified, time-aligned lanes for one session and range: tests, events, service changes, recording state,
//! boot boundaries, annotations and selected metric series. The same builder serves the live view (a
//! session that is still being written) and history, so both show the same thing.
//!
//! Everything is read through a scope-bound [`Query`], so a timeline built for a shared view contains
//! nothing outside it.

use crate::error::{AnalyzeError, Result};
use crate::query::{EventHit, Provenance, Query, SeriesResult, TestState};
use hypsicare_core::{
    BootId, EventFilter, EventSource, EventTag, MetricId, Missing, Reading, SessionId, Severity, TestKind, TimeRange,
    Timestamp, Unavailable, Verdict,
};
use serde::{Deserialize, Serialize};

/// `Event::origin.kind` of a user annotation (a note added to the timeline): the recorder stores an
/// annotation as an event with `source == EventSource::Recorder` and this origin kind.
pub use hypsicare_core::ANNOTATION_ORIGIN_KIND;

/// Whether `e` is a user annotation ([`hypsicare_core::Event::is_annotation`]), the one representation every
/// consumer agrees on.
#[must_use]
pub fn is_annotation_event(e: &hypsicare_core::Event) -> bool {
    e.is_annotation()
}

/// Most events a timeline reads from the store; beyond it the event lane is flagged as truncated.
pub const MAX_TIMELINE_EVENTS: usize = 100_000;

/// What to put on the timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineRequest {
    /// The session.
    pub session: SessionId,
    /// The range (default: the session's span, clipped to the scope).
    pub range: Option<TimeRange>,
    /// Number of buckets of the event density summary.
    pub density_buckets: usize,
    /// Events up to this many are shown as individual ticks; more are summarised as density.
    pub max_event_ticks: usize,
    /// Which events to show (its `range` is ignored; use `range`).
    pub event_filter: EventFilter,
    /// Metrics to draw.
    pub metrics: Vec<MetricId>,
    /// Buckets per metric series.
    pub metric_buckets: usize,
}

impl TimelineRequest {
    /// Defaults for a session: whole span, 120 density buckets, 400 ticks, no metrics, 120 buckets.
    #[must_use]
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            range: None,
            density_buckets: 120,
            max_event_ticks: 400,
            event_filter: EventFilter::any(),
            metrics: Vec::new(),
            metric_buckets: 120,
        }
    }
}

/// A test as a bar on the tests lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestBar {
    /// Run id.
    pub run: hypsicare_core::TestRunId,
    /// Kind, if known.
    pub kind: Option<TestKind>,
    /// Name.
    pub name: Option<String>,
    /// Time covered. An unfinished run ends at the last record seen for it.
    pub range: TimeRange,
    /// Finished, running or unfinished.
    pub state: TestState,
    /// Recorded verdict, or `Interrupted` for an unfinished run.
    pub verdict: Verdict,
    /// UI wording of the verdict.
    pub headline: String,
    /// Mismatches seen.
    pub error_count: u64,
    /// Time to first error in ms, if recorded.
    pub time_to_first_error_ms: Option<u64>,
    /// Source.
    pub provenance: Provenance,
}

/// One event as a tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventTick {
    /// Time.
    pub at: Timestamp,
    /// Severity.
    pub severity: Severity,
    /// Where it came from.
    pub source: EventSource,
    /// Classifier tags.
    pub tags: Vec<EventTag>,
    /// The first 160 characters of the message (untrusted text).
    pub title: String,
    /// Source.
    pub provenance: Provenance,
}

/// Event counts in one time bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DensityBucket {
    /// Bucket range.
    pub range: TimeRange,
    /// Counts by syslog severity 0..=7 (index 0 = emergency).
    pub by_severity: Vec<u32>,
    /// Sum of `by_severity`.
    pub total: u32,
}

/// How the event lane is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventLaneMode {
    /// Individual ticks.
    Ticks,
    /// Too many events: density buckets, plus the most severe events as ticks.
    Density,
}

/// The events lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventLane {
    /// Events in range matching the filter (excluding annotations).
    pub total: u64,
    /// `true` if reading stopped at [`MAX_TIMELINE_EVENTS`].
    pub truncated: bool,
    /// Ticks or density.
    pub mode: EventLaneMode,
    /// Individual events (all of them in `Ticks` mode, only error-or-worse ones, at most 50, in `Density`).
    pub ticks: Vec<EventTick>,
    /// Always present: counts per bucket.
    pub density: Vec<DensityBucket>,
}

/// A service state change mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceMark {
    /// Time.
    pub at: Timestamp,
    /// Unit (untrusted text).
    pub unit: String,
    /// Previous state.
    pub from: String,
    /// New state.
    pub to: String,
    /// Source.
    pub provenance: Provenance,
}

/// Recording state over a time span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordingState {
    /// Data was being recorded.
    Recording,
    /// The recorder wrote a gap record (drawn hatched).
    Gap {
        /// The recorder's reason.
        reason: String,
    },
    /// Nothing was recorded: the session ended (cleanly or without an end record) before this time.
    NotRecorded {
        /// Why, in plain words.
        why: String,
    },
}

/// A span of the recording lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingSpan {
    /// The span.
    pub range: TimeRange,
    /// What the recorder was doing.
    pub state: RecordingState,
}

/// A boot boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootMark {
    /// The boot starting here.
    pub boot_id: BootId,
    /// Start of the boot as the recorder saw it.
    pub at: Timestamp,
    /// The last 8 characters of the boot id (the label drawn on the rule).
    pub label: String,
    /// Source.
    pub provenance: Provenance,
}

/// A user note on the timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationMark {
    /// Time.
    pub at: Timestamp,
    /// The note (untrusted text).
    pub text: String,
    /// Source.
    pub provenance: Provenance,
}

/// One drawn metric: the series, or why there is none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricLane {
    /// The metric asked for.
    pub metric: MetricId,
    /// The series, or `Unavailable` with the reason (not recorded: `NotPresent`; outside the shared view:
    /// `PermissionDenied`).
    pub series: Reading<SeriesResult>,
}

/// All lanes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lanes {
    /// Tests as bars, unfinished ones included.
    pub tests: Vec<TestBar>,
    /// Events as ticks or density.
    pub events: EventLane,
    /// Service changes.
    pub services: Vec<ServiceMark>,
    /// Recording state including gaps.
    pub recording: Vec<RecordingSpan>,
    /// Boot boundaries.
    pub boots: Vec<BootMark>,
    /// User notes.
    pub annotations: Vec<AnnotationMark>,
    /// Selected metric series.
    pub metrics: Vec<MetricLane>,
}

/// A unified timeline window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    /// The session.
    pub session: SessionId,
    /// The range shown (after clipping to the scope).
    pub range: TimeRange,
    /// The scope shortened the requested range.
    pub clamped: bool,
    /// Lanes.
    pub lanes: Lanes,
    /// What could not be shown and why.
    pub missing: Vec<String>,
    /// Frames that could not be read while building the timeline.
    pub skipped_frames: u64,
}

fn is_annotation(h: &EventHit) -> bool {
    is_annotation_event(&h.event)
}

fn short(text: &str) -> String {
    crate::trust::keep(text)
}

fn label_of(boot: &BootId) -> String {
    let s = boot.as_str();
    s.get(s.len().saturating_sub(8)..).unwrap_or(s).to_string()
}

/// Builds the timeline.
///
/// # Errors
/// [`AnalyzeError::OutOfScope`] for a session or range outside the scope, store failures, cancellation.
pub fn build_timeline(q: &Query, req: &TimelineRequest) -> Result<Timeline> {
    let sq = q.session(&req.session)?;
    let clip = q.scope().clip_range(&req.session, req.range)?;
    let range = match clip.effective.or_else(|| sq.span()) {
        Some(r) => r,
        None => {
            return Err(AnalyzeError::NotApplicable("the session has no recorded time span".into()));
        }
    };
    let mut missing = Vec::new();
    let mut skipped = 0_u64;

    // Tests.
    let tests = sq.tests()?;
    skipped += tests.skipped_frames;
    if tests.skipped_frames > 0 {
        missing.push(format!(
            "{} in the test records: a finished test may be shown as unfinished",
            crate::counted(tests.skipped_frames, "damaged frame", "damaged frames")
        ));
    }
    let tests: Vec<TestBar> = tests
        .tests
        .into_iter()
        .filter_map(|t| {
            let r = t.span()?;
            r.overlaps(&range).then_some(TestBar {
                run: t.run,
                kind: t.kind,
                name: t.name,
                range: r,
                state: t.state,
                verdict: t.verdict,
                headline: t.headline,
                error_count: t.error_count,
                time_to_first_error_ms: t.time_to_first_error_ms,
                provenance: t.provenance,
            })
        })
        .collect();

    // Events and annotations.
    let mut filter = req.event_filter.clone();
    filter.range = Some(range);
    let (hits, truncated) = sq.collect_events(&filter, MAX_TIMELINE_EVENTS)?;
    if truncated {
        missing.push(format!("the event lane stops at {MAX_TIMELINE_EVENTS} events; narrow the range or the filter"));
    }
    let mut ann_filter = EventFilter::any();
    ann_filter.range = Some(range);
    ann_filter.sources = vec![EventSource::Recorder];
    let (ann_hits, _) = sq.collect_events(&ann_filter, 5000)?;
    // Wall-clock steps and a store that stopped saving change how the lanes must be read: say so.
    missing.extend(
        crate::recorder_notes::RecorderNotes::from_events(ann_hits.iter().map(|h| &h.event)).missing_lines("range"),
    );
    let annotations: Vec<AnnotationMark> = ann_hits
        .into_iter()
        .filter(is_annotation)
        .map(|h| AnnotationMark { at: h.event.ts, text: short(&h.event.message), provenance: h.provenance })
        .collect();
    let events: Vec<EventHit> = hits.into_iter().filter(|h| !is_annotation(h)).collect();
    let lane = event_lane(&events, range, req, truncated);

    // Services, boots, recording.
    let services = sq
        .service_changes(Some(range))?
        .into_iter()
        .map(|s| ServiceMark { at: s.at, unit: s.unit, from: s.from, to: s.to, provenance: s.provenance })
        .collect();
    let boots = sq
        .boot_spans()?
        .into_iter()
        .filter(|b| range.contains(b.start.wall_ms))
        .map(|b| BootMark {
            label: label_of(&b.boot_id),
            provenance: Provenance {
                session: req.session.clone(),
                boot: Some(b.boot_id.clone()),
                at: Some(b.start),
                range: None,
                source: "store".into(),
                locator: "session_start".into(),
                store_pos: Some(b.position),
            },
            boot_id: b.boot_id,
            at: b.start,
        })
        .collect();
    let gaps = sq.gaps(Some(range))?;
    skipped += gaps.skipped_frames;
    if gaps.skipped_frames > 0 {
        let damaged = crate::counted(gaps.skipped_frames, "damaged gap record", "damaged gap records");
        missing.push(format!("{damaged}: some unrecorded intervals may not be shown"));
    }
    let recording = recording_lane(&sq, range, &gaps.gaps);

    // Metrics.
    let mut metrics = Vec::new();
    for m in &req.metrics {
        let series = match sq.series(m, Some(range), req.metric_buckets) {
            Ok(s) => {
                skipped += s.series.skipped_frames;
                Reading::Value(s)
            }
            Err(AnalyzeError::UnknownMetric(_)) => {
                Reading::Unavailable(Missing::with_detail(Unavailable::NotPresent, "not recorded in this session"))
            }
            Err(AnalyzeError::OutOfScope { .. }) => {
                Reading::Unavailable(Missing::with_detail(Unavailable::PermissionDenied, "outside the sharing scope"))
            }
            Err(AnalyzeError::NotApplicable(why)) => {
                Reading::Unavailable(Missing::with_detail(Unavailable::NotSampled, why))
            }
            Err(e) => return Err(e),
        };
        metrics.push(MetricLane { metric: m.clone(), series });
    }

    Ok(Timeline {
        session: req.session.clone(),
        range,
        clamped: clip.clamped,
        lanes: Lanes { tests, events: lane, services, recording, boots, annotations, metrics },
        missing,
        skipped_frames: skipped,
    })
}

fn tick_of(h: &EventHit) -> EventTick {
    EventTick {
        at: h.event.ts,
        severity: h.event.severity,
        source: h.event.source,
        tags: h.event.tags.clone(),
        title: short(&h.event.message),
        provenance: h.provenance.clone(),
    }
}

fn event_lane(events: &[EventHit], range: TimeRange, req: &TimelineRequest, truncated: bool) -> EventLane {
    let n = i64::try_from(req.density_buckets.clamp(1, 2000)).unwrap_or(1);
    let len = i128::from(range.len_ms().max(1));
    let width = i64::try_from((len + i128::from(n) - 1) / i128::from(n)).unwrap_or(i64::MAX).max(1);
    let count = usize::try_from((len + i128::from(width) - 1) / i128::from(width)).unwrap_or(1).max(1);
    let mut density: Vec<DensityBucket> = (0..count)
        .map(|i| {
            let start = range.start_ms.saturating_add(i64::try_from(i).unwrap_or(0).saturating_mul(width));
            DensityBucket {
                range: TimeRange::new(start, start.saturating_add(width).min(range.end_ms)),
                by_severity: vec![0; 8],
                total: 0,
            }
        })
        .collect();
    for h in events {
        let off = (i128::from(h.event.ts.wall_ms) - i128::from(range.start_ms)) / i128::from(width);
        if let Some(b) = usize::try_from(off).ok().and_then(|i| density.get_mut(i)) {
            let sev = usize::from(h.event.severity.as_syslog());
            if let Some(c) = b.by_severity.get_mut(sev) {
                *c += 1;
            }
            b.total += 1;
        }
    }
    let total = events.len() as u64;
    if events.len() <= req.max_event_ticks {
        EventLane { total, truncated, mode: EventLaneMode::Ticks, ticks: events.iter().map(tick_of).collect(), density }
    } else {
        let ticks =
            events.iter().filter(|h| h.event.severity.is_at_least(Severity::Error)).take(50).map(tick_of).collect();
        EventLane { total, truncated, mode: EventLaneMode::Density, ticks, density }
    }
}

fn recording_lane(
    sq: &crate::query::SessionQuery,
    range: TimeRange,
    gaps: &[crate::query::GapItem],
) -> Vec<RecordingSpan> {
    let summary = sq.summary();
    let Some(span) = summary.span else { return Vec::new() };
    let mut out: Vec<RecordingSpan> = Vec::new();
    // Recorded time with the gaps cut out, plus the gaps themselves.
    let mut cuts: Vec<(i64, i64, String)> = gaps
        .iter()
        .map(|g| (g.from_ms.max(span.start_ms), g.to_ms.max(g.from_ms).min(span.end_ms), g.reason.clone()))
        .filter(|(a, b, _)| a <= b)
        .collect();
    cuts.sort();
    let mut cursor = span.start_ms;
    for (a, b, reason) in cuts {
        if a > cursor {
            out.push(RecordingSpan { range: TimeRange::new(cursor, a), state: RecordingState::Recording });
        }
        let end = b.max(a.saturating_add(1)).min(span.end_ms.max(a.saturating_add(1)));
        out.push(RecordingSpan { range: TimeRange::new(a.max(cursor), end), state: RecordingState::Gap { reason } });
        cursor = cursor.max(end);
    }
    if cursor < span.end_ms {
        out.push(RecordingSpan { range: TimeRange::new(cursor, span.end_ms), state: RecordingState::Recording });
    }
    if range.end_ms > span.end_ms && !sq.is_active() {
        let why = match sq.state() {
            Some(hypsicare_store::SessionState::EndedCleanly(r)) => {
                format!("the recording ended with a stop record ({r:?})")
            }
            Some(_) => {
                "the recording ends here without an end record (the recorder stopped or the machine did)".to_string()
            }
            None => "the recording is not shown beyond this point (outside the shared view)".to_string(),
        };
        out.push(RecordingSpan {
            range: TimeRange::new(span.end_ms, range.end_ms),
            state: RecordingState::NotRecorded { why },
        });
    }
    out.into_iter()
        .filter_map(|s| s.range.intersect(&range).map(|r| RecordingSpan { range: r, state: s.state }))
        .collect()
}
