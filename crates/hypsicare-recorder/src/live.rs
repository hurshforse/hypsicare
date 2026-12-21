//! State shared between the session's threads and the `Status` request.

use crate::config::CollectorKind;
use crate::status::{CollectorStatus, EventSourceStatus, InventoryStatus, OverheadStatus};
use crate::writer::WriterMsg;
use hypsicare_core::{BootId, CancelToken, LagSender, Reading, Record, SendError, SessionId, Timestamp};
use hypsicare_store::{WriterMode, WriterStats};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Numbers the writer thread publishes for `Status`.
#[derive(Debug, Clone)]
pub(crate) struct WriterLive {
    pub mode: WriterMode,
    pub stats: Option<WriterStats>,
    pub last_checkpoint: Reading<Timestamp>,
    pub last_sample: Reading<Timestamp>,
    pub by_kind: BTreeMap<&'static str, u64>,
    pub overhead: OverheadStatus,
    pub degradations: Vec<String>,
    pub append_errors: u64,
    pub last_append_error: Option<String>,
}

impl WriterLive {
    pub(crate) fn new() -> Self {
        Self {
            mode: WriterMode::Normal,
            stats: None,
            last_checkpoint: Reading::not_sampled(),
            last_sample: Reading::not_sampled(),
            by_kind: BTreeMap::new(),
            overhead: OverheadStatus {
                cpu_percent: Reading::not_sampled(),
                cpu_seconds_total: Reading::not_sampled(),
                rss_bytes: Reading::not_sampled(),
                bytes_per_sec: Reading::not_sampled(),
                records_per_sec: Reading::not_sampled(),
                write_latency_p99_ms: Reading::not_sampled(),
                last_fsync_ms: Reading::not_sampled(),
            },
            degradations: Vec::new(),
            append_errors: 0,
            last_append_error: None,
        }
    }
}

/// Everything about the open session that other threads read or update.
pub(crate) struct SessionLive {
    pub id: SessionId,
    pub started: Timestamp,
    pub boot_id: Reading<BootId>,
    pub writer: Mutex<WriterLive>,
    pub collectors: Mutex<Vec<CollectorStatus>>,
    pub collector_lagged: AtomicU64,
    pub collectors_unavailable: Mutex<Vec<(CollectorKind, String)>>,
    pub event_sources: Mutex<Vec<Arc<Mutex<EventSourceStatus>>>>,
    pub inventory: Mutex<InventoryStatus>,
    pub gaps: AtomicU64,
    pub lost: AtomicU64,
    pub suppressed: AtomicU64,
    pub notes: Mutex<Vec<String>>,
    pub tx_stats: Mutex<Option<LagSender<WriterMsg>>>,
    /// Whether user annotations are still admitted. The writer closes it when the session (or the store) is
    /// filled past [`crate::writer::ANNOTATION_BUDGET_FILL`] of a byte cap, so that a flood of annotations
    /// can never use up the room the metrics need.
    pub annotations_open: AtomicBool,
    /// Annotations refused (budget used up or queue busy), cumulative.
    pub annotations_refused: AtomicU64,
}

impl SessionLive {
    pub(crate) fn new(id: SessionId, started: Timestamp, boot_id: Reading<BootId>) -> Self {
        Self {
            id,
            started,
            boot_id,
            writer: Mutex::new(WriterLive::new()),
            collectors: Mutex::new(Vec::new()),
            collector_lagged: AtomicU64::new(0),
            collectors_unavailable: Mutex::new(Vec::new()),
            event_sources: Mutex::new(Vec::new()),
            inventory: Mutex::new(InventoryStatus { snapshots: 0, last: Reading::not_sampled(), last_error: None }),
            gaps: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            suppressed: AtomicU64::new(0),
            notes: Mutex::new(Vec::new()),
            tx_stats: Mutex::new(None),
            annotations_open: AtomicBool::new(true),
            annotations_refused: AtomicU64::new(0),
        }
    }

    pub(crate) fn note(&self, text: impl Into<String>) {
        let mut n = self.notes.lock();
        let text = text.into();
        if !n.contains(&text) && n.len() < 32 {
            n.push(text);
        }
    }
}

/// How producers hand records to the writer: back-pressure with a cancellable wait, loss counted.
#[derive(Clone)]
pub(crate) struct Emitter {
    tx: LagSender<WriterMsg>,
    cancel: CancelToken,
    live: Arc<SessionLive>,
}

impl Emitter {
    pub(crate) fn new(tx: LagSender<WriterMsg>, cancel: CancelToken, live: Arc<SessionLive>) -> Self {
        Self { tx, cancel, live }
    }

    pub(crate) fn live(&self) -> &Arc<SessionLive> {
        &self.live
    }

    pub(crate) fn cancel(&self) -> &CancelToken {
        &self.cancel
    }

    /// Queues a message, waiting while the queue is full. Returns `false` (and counts a loss) if the
    /// session is shutting down or the writer is gone.
    pub(crate) fn send(&self, msg: WriterMsg) -> bool {
        match self.tx.send(msg, &self.cancel) {
            Ok(()) => true,
            Err(_) => {
                self.live.lost.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub(crate) fn record(&self, r: Record) -> bool {
        self.send(WriterMsg::Record(r))
    }

    /// Like [`Emitter::send`] but gives up after `timeout`.
    pub(crate) fn send_within(&self, msg: WriterMsg, timeout: Duration) -> Result<(), SendError> {
        let c = self.cancel.child_with_timeout(timeout);
        self.tx.send(msg, &c)
    }

    /// Queues a control-plane record (a user annotation) **without ever waiting** and only while the queue is
    /// less than half full. The other half is reserved for the sampler's batches, so a flood of annotations
    /// can delay neither a sample nor the writer's housekeeping. `Err` hands the message back (queue busy).
    pub(crate) fn try_send_control(&self, msg: WriterMsg, capacity: usize) -> Result<(), ()> {
        if self.tx.stats().len >= capacity / 2 {
            return Err(());
        }
        self.tx.try_send(msg).map_err(|_| ())
    }

    /// Writes a gap record and counts it.
    pub(crate) fn gap(&self, from: Timestamp, to: Timestamp, reason: String) -> bool {
        self.live.gaps.fetch_add(1, Ordering::Relaxed);
        self.record(Record::Gap { from, to, reason })
    }
}
