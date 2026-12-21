//! Result types of the query layer. All are `Serialize`/`Deserialize`, contain no `HashMap` and no
//! non-finite floats, and carry [`Provenance`] so every item can be traced back to the recording.

use crate::inventory::Change;
use hypsicare_core::{
    BootId, Coverage, EndReason, Event, EventOrigin, Finding, MetricDesc, MetricId, Score, SessionId, Stats, TestKind,
    TestMismatch, TestProgress, TestRunId, TestSpec, TimeRange, Timestamp, Unit, Verdict,
};
use hypsicare_store::{RecoveryReport, Series, SessionState};
use serde::{Deserialize, Serialize};

/// The reason shown for a test that has a `TestStarted` but no `TestFinished` record in a recording that
/// is no longer being written (`docs/ARCHITECTURE.md` section 5).
pub const UNFINISHED_TEST_REASON: &str = "recording ended while test was running";

/// Where an item came from: which session and boot, when, and the locator of the source record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// The recording session.
    pub session: SessionId,
    /// The boot the item belongs to, when known.
    pub boot: Option<BootId>,
    /// Time of the item, when it has one.
    pub at: Option<Timestamp>,
    /// Time span the item covers, when it is an aggregate.
    pub range: Option<TimeRange>,
    /// Kind of source: the event's own origin kind (`journal`, `kmsg`, ...), `"store"`, or the metric's
    /// source path (`/sys/class/hwmon/hwmon2/temp1_input`, `nvml`, ...).
    pub source: String,
    /// Locator inside that source (journal cursor, `path:byte_offset`, metric index, record id).
    pub locator: String,
    /// Position of the record in the session's segments (`segment:offset`), when it is one record.
    pub store_pos: Option<String>,
}

impl Provenance {
    pub(crate) fn store(session: &SessionId, what: &str) -> Self {
        Self {
            session: session.clone(),
            boot: None,
            at: None,
            range: None,
            source: "store".into(),
            locator: what.to_string(),
            store_pos: None,
        }
    }
}

/// How a boot's recording ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootEnd {
    /// A `SessionEnd` record was written.
    Recorded(EndReason),
    /// No end record. This alone does **not** establish that Linux crashed.
    NoEndRecord,
    /// The boot's end lies outside the shared view, so how it ended is not shown.
    NotVisible,
    /// A writer is alive now.
    StillRecording,
}

/// One session in a listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Session id.
    pub id: SessionId,
    /// Boots seen, in order of first appearance.
    pub boot_ids: Vec<BootId>,
    /// Active, cleanly ended, or unterminated. `None` when a view scope ends before the session's last
    /// record: whether and how the recording ended is then outside the scope and is not disclosed.
    pub state: Option<SessionState>,
    /// First record time (unix ms).
    pub start_ms: Option<i64>,
    /// Last timestamped record (unix ms).
    pub last_record_ms: Option<i64>,
    /// Last metric sample (unix ms); `None` if no metric was ever recorded (or, for a restricted view,
    /// none lies in view).
    pub last_sample_ms: Option<i64>,
    /// `start_ms .. last_record_ms + 1`.
    pub span: Option<TimeRange>,
    /// Bytes on disk; `None` when withheld by a view scope.
    pub size_bytes: Option<u64>,
    /// Segment files; `None` when withheld.
    pub segments: Option<u32>,
    /// Pinned against retention.
    pub pinned: bool,
    /// Records per kind (`snake_case` kind name, count), sorted by name; `None` when withheld.
    pub record_counts: Option<Vec<(String, u64)>>,
    /// What recovery found (torn tails, damaged frames). Say so before trusting the newest data. `None`
    /// under the same condition as `state`.
    pub recovery: Option<RecoveryReport>,
    /// `true` when a view scope clipped or withheld some fields.
    pub restricted: bool,
    /// Where this came from.
    pub provenance: Provenance,
}

/// One boot in a listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootSummary {
    /// The boot.
    pub boot_id: BootId,
    /// First time this boot was recorded (unix ms).
    pub first_ms: Option<i64>,
    /// Last time this boot was recorded (unix ms): the next boot's start inside the same session, else
    /// the last record of the session.
    pub last_ms: Option<i64>,
    /// `first_ms .. last_ms + 1`.
    pub span: Option<TimeRange>,
    /// How the recording of this boot ended.
    pub end: BootEnd,
    /// Sessions that recorded this boot, ascending.
    pub sessions: Vec<SessionId>,
    /// Sum of the on-disk sizes of those sessions (a boot has no size of its own); `None` when withheld.
    pub session_bytes: Option<u64>,
    /// Where this came from.
    pub provenance: Provenance,
}

/// A metric in the catalogue of a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricEntry {
    /// Id.
    pub id: MetricId,
    /// Unit.
    pub unit: Unit,
    /// Human label.
    pub label: String,
    /// Source (`/sys/...`, `nvml`, ...).
    pub source: String,
    /// How sure the id-to-hardware mapping is.
    pub mapping_confidence: hypsicare_core::Confidence,
    /// Where this came from.
    pub provenance: Provenance,
}

impl MetricEntry {
    pub(crate) fn from_desc(session: &SessionId, index: u32, d: &MetricDesc) -> Self {
        Self {
            id: d.id.clone(),
            unit: d.unit,
            label: d.label.clone(),
            source: d.source.clone(),
            mapping_confidence: d.mapping_confidence,
            provenance: Provenance {
                session: session.clone(),
                boot: None,
                at: None,
                range: None,
                source: d.source.clone(),
                locator: format!("metric_table:{index}"),
                store_pos: None,
            },
        }
    }
}

/// A downsampled metric with its overall statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeriesResult {
    /// Id.
    pub metric: MetricId,
    /// Unit.
    pub unit: Unit,
    /// Human label.
    pub label: String,
    /// Source of the readings.
    pub source: String,
    /// The range that was read (after clipping to the scope).
    pub range: TimeRange,
    /// The scope shortened the requested range.
    pub clamped: bool,
    /// Buckets covering `range` without holes. A bucket without numbers says why (all unavailable, gap,
    /// no samples); nothing is interpolated and a missing bucket is never zero.
    pub series: Series,
    /// Number of buckets that hold no value.
    pub missing_buckets: u64,
    /// Overall statistics over `range` (values only); `None` when there is no value at all.
    pub stats: Option<Stats>,
    /// Where this came from.
    pub provenance: Provenance,
}

/// One event with its provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventHit {
    /// The event (message text is untrusted).
    pub event: Event,
    /// Where it came from.
    pub provenance: Provenance,
}

/// An opaque pagination cursor. It is bound to the scope, the session, the filter and the order it was
/// issued for; presenting it to a different query is an error. A client cannot use it to read outside
/// its scope: the scope is enforced on every page whatever the cursor says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventCursor(pub String);

impl EventCursor {
    /// The cursor text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A page of events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventSearch {
    /// The session searched.
    pub session: SessionId,
    /// The events of this page, in query order (append order, or reverse).
    pub events: Vec<EventHit>,
    /// Number of events matching the filter in the whole range (not only this page). `None` when not
    /// requested.
    pub total: Option<u64>,
    /// `true` if counting stopped at its cap, so `total` is a lower bound.
    pub total_is_lower_bound: bool,
    /// More matching events exist after this page.
    pub has_more: bool,
    /// Pass this to get the next page.
    pub next: Option<EventCursor>,
    /// The range that was searched after clipping to the scope.
    pub effective_range: Option<TimeRange>,
    /// The scope shortened the requested range.
    pub range_clamped: bool,
    /// Frames that could not be read while answering (damaged or undecodable).
    pub skipped_frames: u64,
}

/// Lifecycle of a recorded test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TestState {
    /// A `TestFinished` record exists.
    Finished,
    /// No result yet and a writer is alive: the test may still be running.
    Running,
    /// No result, and the recording is over: reported as `Interrupted`
    /// ([`UNFINISHED_TEST_REASON`]).
    Unfinished,
}

/// A test run as recorded, finished or not.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestEntry {
    /// Run id.
    pub run: TestRunId,
    /// Kind, if the `TestStarted` record survived.
    pub kind: Option<TestKind>,
    /// Name given to the run.
    pub name: Option<String>,
    /// The spec, if the `TestStarted` record survived.
    pub spec: Option<TestSpec>,
    /// Start.
    pub started: Option<Timestamp>,
    /// End of a finished run; for an unfinished one `None` (see `last_seen`).
    pub ended: Option<Timestamp>,
    /// Latest time any record of this run was seen (progress, mismatch, result).
    pub last_seen: Option<Timestamp>,
    /// Finished, running or unfinished.
    pub state: TestState,
    /// The recorded verdict, or for an unfinished run in a closed recording
    /// `Interrupted { reason: UNFINISHED_TEST_REASON }`. For a run that may still be running the verdict
    /// is `Interrupted` too but `state` is [`TestState::Running`]; do not present it as final.
    pub verdict: Verdict,
    /// `false` when `verdict` was synthesised because no result was recorded.
    pub verdict_recorded: bool,
    /// Wording for the UI ("Problems detected — 3", ...), never "pass".
    pub headline: String,
    /// Mismatches recorded (the stored list is capped; this is the largest of the count seen, the verdict's
    /// count and, for a run without a result, the running total of its last progress record). It can exceed
    /// `mismatches.len()`.
    pub error_count: u64,
    /// The first recorded mismatches.
    pub mismatches: Vec<TestMismatch>,
    /// Time to first error in milliseconds, if recorded.
    pub time_to_first_error_ms: Option<u64>,
    /// Scores of the result.
    pub scores: Vec<Score>,
    /// Coverage of the result.
    pub coverage: Option<Coverage>,
    /// Notes of the result.
    pub notes: Vec<String>,
    /// Structured findings of the result.
    pub findings: Vec<Finding>,
    /// Last progress report.
    pub last_progress: Option<TestProgress>,
    /// Where this came from.
    pub provenance: Provenance,
}

impl TestEntry {
    /// The time span the run covers: start to end, or start to the last time it was seen (plus 1 ms).
    #[must_use]
    pub fn span(&self) -> Option<TimeRange> {
        let start = self.started.or(self.last_seen)?.wall_ms;
        let end = self.ended.or(self.last_seen).map_or(start, |t| t.wall_ms);
        Some(TimeRange::new(start, end.max(start).saturating_add(1)))
    }

    /// `true` if a `TestFinished` record exists.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.state == TestState::Finished
    }

    /// The origin to cite as evidence about this run.
    #[must_use]
    pub fn origin(&self) -> EventOrigin {
        EventOrigin::new("test", self.run.0.clone())
    }
}

/// All test runs of a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestsResult {
    /// The session.
    pub session: SessionId,
    /// Runs in order of first appearance.
    pub tests: Vec<TestEntry>,
    /// Frames that could not be read: a damaged `TestFinished` makes a finished run look unfinished.
    pub skipped_frames: u64,
    /// Runs left out because a view scope does not contain the whole run (their verdict, scores and
    /// findings would come from records outside the view).
    pub withheld: u64,
}

/// A recorded gap in the recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GapItem {
    /// Start (unix ms).
    pub from_ms: i64,
    /// End (unix ms).
    pub to_ms: i64,
    /// Length in milliseconds (`to - from`, never negative).
    pub duration_ms: i64,
    /// Why the recorder wrote it.
    pub reason: String,
    /// Where this came from.
    pub provenance: Provenance,
}

/// Gaps of a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GapsResult {
    /// The session.
    pub session: SessionId,
    /// Gaps in append order.
    pub gaps: Vec<GapItem>,
    /// Damaged `Gap` frames: a gap may be missing from the list.
    pub skipped_frames: u64,
}

/// A service state change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceChangeItem {
    /// Time.
    pub at: Timestamp,
    /// Unit name (untrusted text).
    pub unit: String,
    /// Previous state.
    pub from: String,
    /// New state.
    pub to: String,
    /// Where this came from.
    pub provenance: Provenance,
}

/// An inventory snapshot of a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventoryEntry {
    /// Schema id of the payload.
    pub schema: String,
    /// Time the snapshot says it was taken.
    pub taken_at: Option<Timestamp>,
    /// Lower bound of the record's wall time, good to one index block.
    pub approx_wall_ms: Option<i64>,
    /// The snapshot JSON (as stored, schema-checked); `None` when it could not be decoded (see `decode_error`).
    pub snapshot: Option<serde_json::Value>,
    /// Why decoding failed.
    pub decode_error: Option<String>,
    /// Where this came from.
    pub provenance: Provenance,
}

/// Which snapshot of a session to use when diffing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotPick {
    /// The oldest snapshot of the session.
    First,
    /// The newest snapshot of the session.
    Last,
    /// The newest snapshot taken at or before this wall time (unix ms): the configuration in force at that
    /// moment, e.g. when a test started. If every snapshot is later, the oldest one is used and the diff
    /// says so under `missing`.
    AtOrBefore {
        /// Wall time, unix ms.
        ms: i64,
    },
}

/// Difference between two inventory snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventoryDiff {
    /// Older side.
    pub from: Option<Provenance>,
    /// Newer side.
    pub to: Option<Provenance>,
    /// Changes (volatile fields already ignored by the inventory crate), sorted by path.
    pub changes: Vec<Change>,
    /// Number of changes the inventory crate classes as notable (driver, kernel, BIOS, microcode, memory,
    /// PCIe link, firmware).
    pub notable: u64,
    /// What could not be compared and why.
    pub missing: Vec<String>,
}
