//! Unified events: readers for journald, `/dev/kmsg`, plain log files and pstore, plus the classifier.
//!
//! Every reader implements [`EventSourceReader`] and produces `hypsicare_core::Event` values whose
//! `origin` is a locator that can be fed back to the source (journal cursor, `kmsg` sequence,
//! `path:byte_offset`, pstore file name). Log text is untrusted: it is stored verbatim (capped at
//! [`crate::MAX_MESSAGE_BYTES`]) and only ever *read* by the classifier.

mod classify;
mod filelog;
mod journal;
mod kmsg;
mod pstore;
mod unified;

pub use classify::{
    Classification, Classifier, ClassifyInput, EventClass, PatternSpec, Scope, builtin_specs, classes_of, classify,
    subject_of,
};
pub use filelog::{FileLogReader, LocalZone, LogFormat, LogTimeConfig, parse_log_line, parse_log_line_in_zone};
pub use journal::{
    JournalReader, MESSAGE_ID_RESTART_SCHEDULED, MESSAGE_ID_START_JOB_FAILED, MESSAGE_ID_UNIT_FAILED,
    event_from_journal_json, journal_args,
};
pub use kmsg::{BootClock, KmsgReader, KmsgRecord, parse_kmsg_stream};
pub use pstore::{PstoreReader, parse_pstore_reason};
pub use unified::{SourceStatus, UnifiedEvents, UnifiedResult};

use hypsicare_core::{BootId, CancelToken, Event, Missing, Reading, Severity, TimeRange, Unavailable};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Which boot a query is about.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BootSelector {
    /// Everything the source holds.
    #[default]
    Any,
    /// The current boot.
    Current,
    /// `n` boots before the current one (`Previous(1)` is the boot before this one).
    Previous(u32),
    /// A specific boot id.
    Id(BootId),
}

/// What to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventQuery {
    /// Boot selection.
    pub boot: BootSelector,
    /// Wall-clock window (start inclusive, end exclusive).
    pub range: Option<TimeRange>,
    /// Keep only events at least this severe.
    pub min_severity: Option<Severity>,
    /// Keep only events of these systemd units (empty = any). Names are validated before use.
    pub units: Vec<String>,
    /// Keep only kernel messages.
    pub kernel_only: bool,
    /// Resume after this cursor (journal cursor; other sources ignore it).
    pub after_cursor: Option<String>,
    /// Maximum number of events returned (the newest ones are kept).
    pub limit: usize,
}

impl Default for EventQuery {
    fn default() -> Self {
        Self {
            boot: BootSelector::Any,
            range: None,
            min_severity: None,
            units: Vec::new(),
            kernel_only: false,
            after_cursor: None,
            limit: 10_000,
        }
    }
}

impl EventQuery {
    /// Events of the current boot at least as severe as `min`, newest `limit`.
    #[must_use]
    pub fn current_boot(min: Severity, limit: usize) -> Self {
        Self { boot: BootSelector::Current, min_severity: Some(min), limit, ..Self::default() }
    }

    /// In-process re-check of the parts of a query a source could not apply itself.
    #[must_use]
    pub fn accepts(&self, e: &Event) -> bool {
        self.range.as_ref().is_none_or(|r| r.contains(e.ts.wall_ms))
            && self.min_severity.is_none_or(|m| e.severity.is_at_least(m))
            && (!self.kernel_only || e.source == hypsicare_core::EventSource::Kernel)
            && (self.units.is_empty() || e.unit.as_ref().is_some_and(|u| self.units.contains(u)))
            && match &self.boot {
                BootSelector::Id(id) => e.boot_id.as_ref() == Some(id),
                _ => true,
            }
    }
}

/// Result of one read.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EventBatch {
    /// Events in chronological order.
    pub events: Vec<Event>,
    /// More data existed than was returned (limit hit or the output cap of the tool was reached).
    pub truncated: bool,
    /// Records that could not be parsed and were skipped (counted, never silently lost).
    pub malformed: u64,
    /// Cursor to resume after the last returned event, where the source has one.
    pub next_cursor: Option<String>,
    /// Human-readable remarks about completeness (for example "kmsg records were overwritten").
    pub notes: Vec<String>,
}

/// How a follow ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowSummary {
    /// Events delivered to the callback.
    pub delivered: u64,
    /// Polls performed.
    pub polls: u64,
    /// Last cursor seen.
    pub last_cursor: Option<String>,
    /// `true` if the token cancelled the follow (as opposed to the callback asking to stop).
    pub cancelled: bool,
    /// Records the source returned that could not be parsed and were therefore not delivered.
    /// Follow mode never discards parseable events: bursts are drained across polls by cursor.
    pub malformed: u64,
}

/// A source of events.
pub trait EventSourceReader: Send + Sync {
    /// Short stable name (`"journal"`, `"kmsg"`, `"file"`, `"pstore"`).
    fn name(&self) -> &str;

    /// Reads events matching `query`. `Unavailable` states the reason the source cannot be read
    /// (absent tool, permission, ...); an empty batch means the source was read and had nothing.
    fn read(&self, query: &EventQuery, cancel: &CancelToken) -> Reading<EventBatch>;

    /// Follows the source, calling `sink` for each new event until it returns `false`, the token is
    /// cancelled, or the source fails repeatedly. The default is `Unsupported`.
    fn follow(
        &self,
        _query: &EventQuery,
        _cancel: &CancelToken,
        _poll_interval: Duration,
        _sink: &mut dyn FnMut(Event) -> bool,
    ) -> Reading<FollowSummary> {
        Reading::Unavailable(Missing::unsupported(format!("{} does not support follow mode", self.name())))
    }
}

/// Typical severity of an event of this class, used to rank events that carry no syslog priority
/// (plain log files).
#[must_use]
pub fn class_severity(c: EventClass) -> Severity {
    match c {
        EventClass::KernelOops | EventClass::Mce | EventClass::Lockup | EventClass::FilesystemError => {
            Severity::Critical
        }
        EventClass::OomKill
        | EventClass::GpuReset
        | EventClass::StorageTimeout
        | EventClass::StorageIoError
        | EventClass::Edac
        | EventClass::UnitFailed
        | EventClass::Crash
        | EventClass::Watchdog
        | EventClass::ModuleLoadFailure
        | EventClass::FirmwareLoadFailure => Severity::Error,
        EventClass::Thermal
        | EventClass::PcieAer
        | EventClass::KernelWarn
        | EventClass::DriverReset
        | EventClass::NetLinkDown
        | EventClass::UsbDisconnect
        | EventClass::KernelTaint => Severity::Warning,
        EventClass::NetLinkUp => Severity::Info,
    }
}

pub(crate) fn missing_from_tool(tool: &str, stderr: &str) -> Missing {
    let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let first: String = first.chars().take(4096).collect();
    let low = first.to_ascii_lowercase();
    let kind = if low.contains("permission denied") || low.contains("not allowed") || low.contains("access denied") {
        Unavailable::PermissionDenied
    } else {
        Unavailable::Error
    };
    Missing::with_detail(kind, format!("{tool}: {first}"))
}
