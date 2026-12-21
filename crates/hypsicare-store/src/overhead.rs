//! Writer overhead counters.

use crate::writer::WriterMode;
use serde::{Deserialize, Serialize};
use std::time::Duration;

const RING: usize = 4096;

/// Fixed-size window of the most recent latencies; percentiles are exact over that window.
#[derive(Debug)]
pub(crate) struct LatencyRing {
    ns: Vec<u64>,
    next: usize,
    max_ns: u64,
}

impl LatencyRing {
    pub(crate) fn new() -> Self {
        Self { ns: Vec::with_capacity(RING), next: 0, max_ns: 0 }
    }

    pub(crate) fn record(&mut self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.max_ns = self.max_ns.max(ns);
        if self.ns.len() < RING {
            self.ns.push(ns);
        } else {
            self.ns[self.next] = ns;
            self.next = (self.next + 1) % RING;
        }
    }

    /// `q` in `0..=1`; `None` with no samples.
    pub(crate) fn quantile(&self, q: f64) -> Option<Duration> {
        if self.ns.is_empty() {
            return None;
        }
        let mut v = self.ns.clone();
        v.sort_unstable();
        let idx = ((v.len() as f64 - 1.0) * q.clamp(0.0, 1.0)).round() as usize;
        Some(Duration::from_nanos(v[idx]))
    }

    pub(crate) fn max(&self) -> Duration {
        Duration::from_nanos(self.max_ns)
    }
}

/// Snapshot of a writer's overhead. Rates are averages since the writer was opened.
///
/// Latency percentiles are over the most recent 4096 appends and cover encoding plus the write call
/// (not the periodic `fdatasync`, which is accounted separately). `None` means "nothing measured yet",
/// never zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriterStats {
    /// Time since the writer was opened.
    pub uptime: Duration,
    /// Bytes appended to segments (frames, headers excluded).
    pub bytes_written: u64,
    /// Records written.
    pub records_written: u64,
    /// Records dropped (degraded mode, I/O failure, buffer overflow).
    pub records_dropped: u64,
    /// Records currently held in memory waiting for the disk to recover.
    pub records_buffered: u64,
    /// `bytes_written / uptime`.
    pub bytes_per_sec: f64,
    /// `records_written / uptime`.
    pub records_per_sec: f64,
    /// Median append latency.
    pub write_latency_p50: Option<Duration>,
    /// 99th percentile append latency.
    pub write_latency_p99: Option<Duration>,
    /// Slowest append so far.
    pub write_latency_max: Option<Duration>,
    /// Number of durability syncs: segment `fdatasync`s, sidecar write-and-sync, directory syncs.
    pub fsync_count: u64,
    /// Total time spent in those syncs.
    pub fsync_total: Duration,
    /// Slowest single sync.
    pub fsync_max: Option<Duration>,
    /// Most recent sync.
    pub fsync_last: Option<Duration>,
    /// Checkpoints written.
    pub checkpoints: u64,
    /// Segments rotated.
    pub rotations: u64,
    /// Write/sync failures absorbed.
    pub io_errors: u64,
    /// Current segment sequence number.
    pub segment_seq: u32,
    /// Bytes this session occupies (segments).
    pub session_bytes: u64,
    /// Current mode.
    pub mode: WriterMode,
}
