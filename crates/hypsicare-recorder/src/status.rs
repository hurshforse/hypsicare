//! The [`Status`] a running recorder reports.

use crate::config::{CollectorKind, Settings};
use hypsicare_core::{BootId, Reading, SessionId, Timestamp};
use hypsicare_store::WriterMode;
use serde::{Deserialize, Serialize};

/// Whether a session is being recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonState {
    /// Running, but no session: collectors are stopped. `StartRecording` begins one.
    Idle,
    /// A session is open.
    Recording,
    /// Ending the session and exiting.
    ShuttingDown,
}

/// A session of an earlier run that has no `SessionEnd`.
///
/// This alone does **not** mean the system crashed: the recorder may have been killed, the machine may
/// have lost power, or the user may have pulled the plug. It means only that nobody wrote an end marker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviousSession {
    /// Its id.
    pub id: SessionId,
    /// Unix milliseconds of the last record that could be read.
    pub last_record_ms: Reading<i64>,
    /// Unix milliseconds of the last metric sample that could be read.
    pub last_sample_ms: Reading<i64>,
    /// Boots the session covers.
    pub boot_ids: Vec<BootId>,
    /// `true` if it was recorded in the current boot (the recorder was restarted, not the machine).
    pub same_boot: Reading<bool>,
    /// How many unterminated sessions exist in total (including this one).
    pub unterminated_total: u32,
    /// The wording to show: states the fact and what it does not prove.
    pub note: String,
}

/// The open session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStatus {
    /// Session id.
    pub id: SessionId,
    /// Start time.
    pub started: Timestamp,
    /// Boot it runs in.
    pub boot_id: Reading<BootId>,
    /// What the store is recording right now (degrades on low disk or caps).
    pub writer_mode: WriterMode,
    /// Bytes this session occupies (not sampled until the writer's first publish).
    pub session_bytes: Reading<u64>,
    /// Number of checkpoints written (not sampled until the writer's first publish).
    pub checkpoints: Reading<u64>,
    /// Time of the last checkpoint (everything before it is on disk).
    pub last_checkpoint: Reading<Timestamp>,
    /// Time of the newest metric sample written.
    pub last_sample: Reading<Timestamp>,
    /// Records written, by kind (`metrics`, `event`, ...).
    pub records_by_kind: Vec<(String, u64)>,
    /// Records the store dropped (degraded mode or I/O failure).
    pub records_dropped: Reading<u64>,
    /// Records held in memory waiting for the disk.
    pub records_buffered: Reading<u64>,
    /// Gaps recorded by the recorder (suspend, stalls, queue loss), not counting the store's own.
    pub gaps_recorded: u64,
    /// Human-readable degradations in effect (low disk, caps, failing disk).
    pub degradations: Vec<String>,
}

/// Self-measurement of the recorder process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverheadStatus {
    /// CPU time of this process as a percentage of one core, over the last measuring window.
    pub cpu_percent: Reading<f64>,
    /// CPU time of this process since it started, in seconds.
    pub cpu_seconds_total: Reading<f64>,
    /// Resident set size in bytes.
    pub rss_bytes: Reading<u64>,
    /// Bytes appended to the store per second over the last window.
    pub bytes_per_sec: Reading<f64>,
    /// Records written per second over the last window.
    pub records_per_sec: Reading<f64>,
    /// 99th percentile append latency in milliseconds.
    pub write_latency_p99_ms: Reading<f64>,
    /// Duration of the last `fdatasync` in milliseconds.
    pub last_fsync_ms: Reading<f64>,
}

/// Queue counters between producers and the writer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueStatus {
    /// Items waiting for the writer right now.
    pub depth: Reading<u64>,
    /// Capacity of the queue.
    pub capacity: Reading<u64>,
    /// Sends that had to wait for room (back-pressure) since the session started.
    pub lagged_sends: Reading<u64>,
    /// Batches the collectors' own recorder queue made a collector wait for.
    pub collector_lagged_sends: u64,
    /// Events that were not written individually because of rate limiting (each is counted in a
    /// summary event).
    pub events_suppressed: u64,
    /// Records lost because the writer was gone or a send was cancelled during shutdown.
    pub records_lost: u64,
}

/// One collector's self-measurement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CollectorStatus {
    /// Collector name.
    pub name: String,
    /// Completed cycles.
    pub cycles: u64,
    /// Cycles in which the collector panicked.
    pub panics: u64,
    /// Cycles longer than the interval.
    pub overruns: u64,
    /// Duration of the last cycle in milliseconds.
    pub last_ms: f64,
    /// Mean cycle duration in milliseconds.
    pub mean_ms: f64,
    /// Longest cycle in milliseconds.
    pub max_ms: f64,
}

/// State of one event source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventSourceStatus {
    /// Source name (`journal`, `kmsg`, ...).
    pub name: String,
    /// `true` while it is being followed.
    pub following: bool,
    /// Why it is not being followed (permission, tool missing, ...).
    pub unavailable: Option<String>,
    /// Events written.
    pub recorded: u64,
    /// Events suppressed by rate limiting.
    pub suppressed: u64,
    /// Events below the severity threshold that carried no diagnostic tag (not recorded).
    pub filtered: u64,
    /// Events known to be missing from the recording (ring buffer overwritten, burst beyond one poll); each
    /// loss is also written as an event.
    #[serde(default)]
    pub missed: u64,
}

/// Inventory snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventoryStatus {
    /// Snapshots written this session.
    pub snapshots: u64,
    /// When the last one was taken.
    pub last: Reading<Timestamp>,
    /// Why the last attempt failed, if it did.
    pub last_error: Option<String>,
}

/// Full status of the recorder, as answered to `Status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// Recorder version.
    pub version: String,
    /// Process id.
    pub pid: u32,
    /// When the process started.
    pub started: Timestamp,
    /// Idle, recording or shutting down.
    pub state: DaemonState,
    /// Current settings.
    pub settings: Settings,
    /// The open session.
    pub session: Option<SessionStatus>,
    /// The newest unterminated session of an earlier run, if any.
    pub previous_session: Option<PreviousSession>,
    /// Self-measurement.
    pub overhead: OverheadStatus,
    /// Queue and lag counters; `None` while no session is open (there is no queue to measure).
    pub queue: Option<QueueStatus>,
    /// Per-collector durations.
    pub collectors: Vec<CollectorStatus>,
    /// Event sources.
    pub event_sources: Vec<EventSourceStatus>,
    /// Inventory snapshots.
    pub inventory: InventoryStatus,
    /// Collectors in `settings.collectors` that could not be started, with the reason.
    pub collectors_unavailable: Vec<(CollectorKind, String)>,
    /// Remarks about the recorder's own state (service tracking unavailable, configuration changes that
    /// wait for the next session, ...).
    pub notes: Vec<String>,
}
