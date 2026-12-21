//! [`SessionWriter`]: the single appender of a session.
//!
//! Guarantees:
//!
//! * One writer per session, enforced by an advisory `flock` on `writer.lock` (released by the kernel if
//!   the process dies).
//! * Every [`SessionWriter::append`] reaches the operating system before it returns (one `write` per
//!   frame, no user-space buffering), so a killed process loses nothing. A power cut can lose what was
//!   written after the last checkpoint; readers report that as `unsynced_tail_bytes`.
//! * A failed write is rolled back (`set_len` to the previous frame boundary) so no half frame is left
//!   in the middle of a segment.
//! * Low disk, size caps and I/O errors **degrade** the writer, they never fail it: it drops to
//!   events-only, then to stopped, remembers what it dropped and writes a `Gap` when it can again.
//!   While the disk is failing, essential records wait in a bounded in-memory buffer; when it overflows
//!   the oldest ordinary record goes first (error-or-worse events last) and every eviction is written as
//!   part of a `Gap` once the disk is back.
//! * A failed `fdatasync` poisons the segment: no `Checkpoint` is ever written into it afterwards (a later
//!   successful sync proves nothing about earlier bytes), it gets no sidecar, the writer rotates and an
//!   event records the failure.
//! * Retention at rotation runs on a helper thread, never on the append path.

use crate::error::{Result, StoreError, check_cancel, is_disk_full};
use crate::format::{self, HEADER_LEN, RecordKind};
use crate::index::{FrameMeta, SegmentIndex};
use crate::io::{SegmentFile, StoreIo};
use crate::layout::{META_FILE, SessionMeta, WriterLock, list_segments, segment_name, sidecar_path};
use crate::overhead::{LatencyRing, WriterStats};
use crate::reader::SessionReader;
use crate::store::{RetentionPolicy, Store};
use hypsicare_core::{
    BootId, CancelToken, EndReason, Event, EventOrigin, EventSource, HostIdent, MetricDesc, Record, RecorderConfig,
    SessionId, Severity, Timestamp,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BUFFER_MAX_RECORDS: usize = 2048;
const BUFFER_MAX_BYTES: usize = 4 * 1024 * 1024;
const IO_BACKOFF_START: Duration = Duration::from_millis(250);
const IO_BACKOFF_MAX: Duration = Duration::from_secs(30);
const OTHERS_CHECK_INTERVAL: Duration = Duration::from_secs(10);

/// Why the writer is not writing everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DegradeReason {
    /// Free disk space is below the configured reserve.
    LowDisk,
    /// The session reached its byte cap.
    SessionCap,
    /// The whole store reached its byte cap.
    GlobalCap,
    /// Writes are failing (for example `ENOSPC`); retried with back-off.
    IoError,
}

/// What the writer currently records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WriterMode {
    /// Everything.
    Normal,
    /// Events, test records, service changes and markers only; metrics, progress and inventory are dropped.
    EventsOnly(DegradeReason),
    /// Only `Gap` and `SessionEnd`; everything else is dropped.
    Stopped(DegradeReason),
}

/// What [`SessionWriter::append`] did with a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendOutcome {
    /// Persisted.
    Written,
    /// A metric-table entry that was already known and already written in this segment.
    Redundant,
    /// Not persisted and lost (a `Gap` will say so).
    Dropped(DegradeReason),
    /// Held in memory until the disk recovers (may still be lost if the buffer overflows).
    Buffered(DegradeReason),
}

/// Writer configuration.
#[derive(Debug, Clone)]
pub struct WriterConfig {
    /// Rotate to a new segment when the current one reaches this size. Default 16 MiB.
    pub segment_bytes: u64,
    /// Checkpoint (`fdatasync`) interval. Default 5 s.
    pub checkpoint_interval: Duration,
    /// Per-session cap in bytes.
    pub max_session_bytes: Option<u64>,
    /// Whole-store cap in bytes.
    pub max_total_bytes: Option<u64>,
    /// Always leave this much free disk space; below it the writer drops to events-only.
    pub min_free_bytes: u64,
    /// How often free space is re-read. Default 1 s.
    pub limits_check_interval: Duration,
    /// Span of one index block. Default 64 KiB.
    pub index_block_bytes: u64,
    /// Retention applied at every segment rotation (never touches this session or pinned ones).
    pub retention: Option<RetentionPolicy>,
    /// Allow reopening a session that already has a clean `SessionEnd`.
    pub reopen_ended: bool,
}

impl Default for WriterConfig {
    fn default() -> Self {
        Self {
            segment_bytes: 16 * 1024 * 1024,
            checkpoint_interval: Duration::from_secs(5),
            max_session_bytes: None,
            max_total_bytes: None,
            min_free_bytes: 0,
            limits_check_interval: Duration::from_secs(1),
            index_block_bytes: crate::index::DEFAULT_BLOCK_BYTES,
            retention: None,
            reopen_ended: false,
        }
    }
}

impl WriterConfig {
    /// Derives caps, checkpoint interval, reserve and retention from the recorder configuration.
    #[must_use]
    pub fn from_recorder(c: &RecorderConfig) -> Self {
        let retention = (c.retention_days.is_some() || c.max_total_bytes.is_some()).then(|| RetentionPolicy {
            max_age: c.retention_days.map(|d| Duration::from_secs(u64::from(d) * 86_400)),
            max_total_bytes: c.max_total_bytes,
            keep_latest_unterminated: true,
        });
        Self {
            checkpoint_interval: Duration::from_secs(c.checkpoint_interval_secs.max(1)),
            max_session_bytes: c.max_session_bytes,
            max_total_bytes: c.max_total_bytes,
            min_free_bytes: c.min_free_bytes,
            retention,
            ..Self::default()
        }
    }
}

/// Everything needed to start a new session.
#[derive(Debug, Clone)]
pub struct NewSession {
    /// Id to use; `None` generates one.
    pub session: Option<SessionId>,
    /// Current boot.
    pub boot_id: BootId,
    /// Start time.
    pub ts: Timestamp,
    /// Recording application version.
    pub app_version: String,
    /// Machine identity.
    pub host: HostIdent,
    /// Recorder configuration.
    pub recorder_config: RecorderConfig,
}

struct ActiveSegment {
    seq: u32,
    path: PathBuf,
    file: Box<dyn SegmentFile>,
    /// Length up to the last fully written frame.
    good_len: u64,
    index: SegmentIndex,
    /// A failed write could not be rolled back; rotate before writing again.
    poisoned: bool,
    /// An `fdatasync` of this segment failed: what it holds may not be durable, and a later successful
    /// sync proves nothing about it (Linux reports a writeback error once). Rotate, and say so.
    sync_failed: bool,
    /// Anything but the metric tables was written since the segment started.
    has_data: bool,
}

#[derive(Debug, Clone, Copy)]
struct IoFail {
    until: Instant,
    backoff: Duration,
}

#[derive(Debug, Clone, Copy)]
struct GapTracker {
    from: Timestamp,
    last: Timestamp,
    /// Records that had been accepted into the failure buffer and were evicted from it unwritten.
    evicted: u64,
}

/// A record waiting in memory for the disk to come back.
struct Buffered {
    payload: Vec<u8>,
    meta: FrameMeta,
    ts: Timestamp,
    /// Error-or-worse events: evicted last, because they are the most diagnostic ones.
    precious: bool,
}

struct Counters {
    started: Instant,
    bytes: u64,
    records: u64,
    dropped: u64,
    latency: LatencyRing,
    fsync_count: u64,
    fsync_total: Duration,
    fsync_max: Duration,
    fsync_last: Option<Duration>,
    checkpoints: u64,
    rotations: u64,
    io_errors: u64,
}

/// What [`SessionWriter::finish`] reports.
#[derive(Debug, Clone, PartialEq)]
pub struct FinishReport {
    /// `true` if the `SessionEnd` record reached the disk.
    pub session_end_written: bool,
    /// Final counters.
    pub stats: WriterStats,
}

/// The single appender of one session. See the module docs for guarantees.
pub struct SessionWriter {
    store: Store,
    io: Arc<dyn StoreIo>,
    dir: PathBuf,
    id: SessionId,
    cfg: WriterConfig,
    _lock: WriterLock,
    seg: ActiveSegment,
    sealed_bytes: u64,
    tables: BTreeMap<u32, MetricDesc>,
    pending_tables: BTreeSet<u32>,
    mode: WriterMode,
    io_fail: Option<IoFail>,
    gap: Option<GapTracker>,
    /// Degradation notes that could not be written when the mode changed; retried on drop.
    pending_markers: Vec<String>,
    buffer: VecDeque<Buffered>,
    buffer_bytes: usize,
    ckpt_seq: u64,
    last_ckpt: Instant,
    last_limits: Option<Instant>,
    last_others: Option<Instant>,
    free_bytes: Option<u64>,
    others_bytes: u64,
    scratch: Vec<u8>,
    counters: Counters,
    closed: bool,
    retention_job: Option<RetentionJob>,
}

/// A retention sweep running off the append path.
struct RetentionJob {
    handle: std::thread::JoinHandle<()>,
    cancel: CancelToken,
}

impl std::fmt::Debug for SessionWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionWriter").field("id", &self.id).field("segment", &self.seg.seq).finish()
    }
}

fn invalid(e: StoreError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, e.to_string())
}

/// Start of the note written when the store drops to events-only recording.
pub const DEGRADE_NOTE_EVENTS_ONLY: &str = "recorder store degraded to events-only";
/// Start of the note written when the store stops saving records.
pub const DEGRADE_NOTE_STOPPED: &str = "recorder store stopped saving records";

/// `true` if `e` is one of the notes the writer stores when it degrades ([`DEGRADE_NOTE_EVENTS_ONLY`],
/// [`DEGRADE_NOTE_STOPPED`]): recorder-sourced, origin `recorder/store`.
#[must_use]
pub fn is_degrade_note(e: &Event) -> bool {
    e.source == EventSource::Recorder
        && e.origin.kind == "recorder"
        && e.origin.locator == "store"
        && (e.message.starts_with(DEGRADE_NOTE_EVENTS_ONLY) || e.message.starts_with(DEGRADE_NOTE_STOPPED))
}

fn event_note(message: String) -> Record {
    let mut e = Event::new(
        Timestamp::now(),
        Severity::Warning,
        EventSource::Recorder,
        message,
        EventOrigin::new("recorder", "store"),
    );
    e.component = Some("store".into());
    Record::Event(e)
}

impl SessionWriter {
    /// Creates a new session directory, takes its lock and writes the `SessionStart` record.
    ///
    /// # Errors
    /// [`StoreError::Io`] if the directory or first segment cannot be created.
    pub fn create(store: &Store, new: NewSession, cfg: WriterConfig) -> Result<Self> {
        let sessions = store.sessions_dir().to_path_buf();
        create_private_dir(&sessions)?;
        let (id, dir) = {
            let mut tries = 0;
            loop {
                let id = new.session.clone().unwrap_or_else(SessionId::generate);
                let dir = store.session_dir(&id);
                match create_private_dir_exclusive(&dir) {
                    Ok(()) => break (id, dir),
                    Err(e) if new.session.is_none() && tries < 8 && e.kind() == io::ErrorKind::AlreadyExists => {
                        tries += 1
                    }
                    Err(e) => return Err(StoreError::io(&dir, e)),
                }
            }
        };
        let lock = WriterLock::acquire(&dir, &id)?;
        let meta = SessionMeta {
            schema: 1,
            session: id.clone(),
            boot_id: new.boot_id.clone(),
            started_wall_ms: new.ts.wall_ms,
            app_version: new.app_version.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
            // A hint only: failing to write it must not prevent recording.
            if let Err(e) = store.io().write_atomic(&dir.join(META_FILE), &bytes) {
                tracing::warn!(session = %id.as_str(), error = %e, "cannot write meta.json");
            }
        }
        let (seg, dir_sync) =
            Self::new_segment(store.io().as_ref(), &dir, 1, &cfg).map_err(|e| StoreError::io(&dir, e))?;
        let mut w = Self::assemble(store, dir, id, cfg, lock, seg, 0, BTreeMap::new());
        w.account_sync(dir_sync);
        let start = Record::SessionStart {
            session: w.id.clone(),
            boot_id: new.boot_id,
            ts: new.ts,
            app_version: new.app_version,
            host: new.host,
            recorder_config: new.recorder_config,
        };
        w.write_direct(&start).map_err(|e| StoreError::io(&w.dir, e))?;
        w.checkpoint()?;
        Ok(w)
    }

    /// Reopens an existing session for appending (after the previous writer exited or died).
    ///
    /// Takes the lock, recovers the session (the torn tail of the newest segment is truncated, mid-file
    /// damage is left alone), continues in a **new** segment, re-emits the metric table, writes a `Gap`
    /// from the last record to now, and - if the boot changed - a fresh `SessionStart`.
    ///
    /// # Errors
    /// [`StoreError::NotFound`], [`StoreError::AlreadyLocked`], [`StoreError::SessionEnded`] (unless
    /// [`WriterConfig::reopen_ended`]), [`StoreError::NoSegments`], [`StoreError::Io`].
    pub fn open_append(store: &Store, id: &SessionId, boot_id: BootId, cfg: WriterConfig) -> Result<Self> {
        Self::open_append_with(store, id, boot_id, cfg, &CancelToken::new())
    }

    /// [`Self::open_append`] whose recovery scan (of the newest, usually unindexed, segment) can be
    /// cancelled. Nothing is modified before the scan has completed.
    ///
    /// # Errors
    /// As [`Self::open_append`], plus [`StoreError::Cancelled`].
    pub fn open_append_with(
        store: &Store,
        id: &SessionId,
        boot_id: BootId,
        cfg: WriterConfig,
        cancel: &CancelToken,
    ) -> Result<Self> {
        let dir = store.session_dir(id);
        if !dir.is_dir() {
            return Err(StoreError::not_found(id));
        }
        let lock = WriterLock::acquire(&dir, id)?;
        let reader = SessionReader::open_dir_with(id.clone(), &dir, cfg.index_block_bytes, cancel)?;
        let never = cancel;
        let Some(last) = reader.segments().last() else { return Err(StoreError::NoSegments(id.as_str().into())) };
        if reader.clean_end().is_some() && !cfg.reopen_ended {
            return Err(StoreError::SessionEnded(id.as_str().into()));
        }
        let (last_seq, last_path, last_len, torn, valid_end, header_short) =
            (last.seq, last.path.clone(), last.len, last.torn_bytes, last.valid_end(), last.len < HEADER_LEN);
        let last_ts = reader.last_record_time();
        let tables: BTreeMap<u32, MetricDesc> =
            reader.metric_table_with(cancel)?.iter().map(|(i, d)| (i, d.clone())).collect();
        let last_start = reader.session_starts(never)?.pop();
        let prior_segments = reader.segments().len();
        let mut sealed: u64 = reader.segments().iter().map(|s| s.len).sum();
        drop(reader);

        let io = store.io().clone();
        let mut removed_torn = torn;
        let next_seq;
        if header_short {
            // A segment created just before a crash, never given a header: it holds nothing.
            if prior_segments == 1 {
                return Err(StoreError::NoSegments(id.as_str().into()));
            }
            std::fs::remove_file(&last_path).map_err(|e| StoreError::io(&last_path, e))?;
            let _ = std::fs::remove_file(sidecar_path(&last_path));
            sealed -= last_len;
            removed_torn = last_len;
            next_seq = last_seq;
        } else {
            if torn > 0 {
                let mut f = io.open_segment(&last_path).map_err(|e| StoreError::io(&last_path, e))?;
                f.truncate(valid_end).map_err(|e| StoreError::io(&last_path, e))?;
                sealed -= torn;
            }
            next_seq = last_seq + 1;
        }
        let (seg, dir_sync) =
            Self::new_segment(io.as_ref(), &dir, next_seq, &cfg).map_err(|e| StoreError::io(&dir, e))?;
        let mut w = Self::assemble(store, dir, id.clone(), cfg, lock, seg, sealed, tables);
        w.account_sync(dir_sync);
        w.pending_tables = w.tables.keys().copied().collect();
        let now = Timestamp::now();
        let result = (|| -> io::Result<()> {
            w.write_pending_tables()?;
            let reason = if removed_torn > 0 {
                format!("writer reopened after an unterminated stop; {removed_torn} torn bytes were removed")
            } else {
                "writer reopened after an unterminated stop".to_string()
            };
            w.write_direct(&Record::Gap { from: last_ts.unwrap_or(now), to: now, reason })?;
            if let Some(s) = last_start
                && s.boot_id != boot_id
            {
                w.write_direct(&Record::SessionStart {
                    session: id.clone(),
                    boot_id,
                    ts: now,
                    app_version: s.app_version,
                    host: s.host,
                    recorder_config: s.recorder_config,
                })?;
            }
            Ok(())
        })();
        result.map_err(|e| StoreError::io(&w.dir, e))?;
        w.checkpoint()?;
        Ok(w)
    }

    /// Creates a segment; also returns how long the directory sync took (counted as sync time).
    fn new_segment(
        io: &dyn StoreIo,
        dir: &std::path::Path,
        seq: u32,
        cfg: &WriterConfig,
    ) -> io::Result<(ActiveSegment, Duration)> {
        let path = dir.join(segment_name(seq));
        let _ = std::fs::remove_file(sidecar_path(&path));
        let mut file = io.create_segment(&path)?;
        let mut dir_sync = Duration::ZERO;
        let init = (|| {
            file.append(&format::segment_header())?;
            let t = Instant::now();
            let r = io.sync_dir(dir);
            dir_sync = t.elapsed();
            r
        })();
        if let Err(e) = init {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok((
            ActiveSegment {
                seq,
                path,
                file,
                good_len: HEADER_LEN,
                index: SegmentIndex::new(seq, cfg.index_block_bytes),
                poisoned: false,
                sync_failed: false,
                has_data: false,
            },
            dir_sync,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        store: &Store,
        dir: PathBuf,
        id: SessionId,
        cfg: WriterConfig,
        lock: WriterLock,
        seg: ActiveSegment,
        sealed_bytes: u64,
        tables: BTreeMap<u32, MetricDesc>,
    ) -> Self {
        let now = Instant::now();
        Self {
            store: store.clone(),
            io: store.io().clone(),
            dir,
            id,
            cfg,
            _lock: lock,
            seg,
            sealed_bytes,
            tables,
            pending_tables: BTreeSet::new(),
            mode: WriterMode::Normal,
            io_fail: None,
            gap: None,
            pending_markers: Vec::new(),
            buffer: VecDeque::new(),
            buffer_bytes: 0,
            ckpt_seq: 0,
            last_ckpt: now,
            last_limits: None,
            last_others: None,
            free_bytes: None,
            others_bytes: 0,
            scratch: Vec::new(),
            counters: Counters {
                started: now,
                bytes: 0,
                records: 0,
                dropped: 0,
                latency: LatencyRing::new(),
                fsync_count: 0,
                fsync_total: Duration::ZERO,
                fsync_max: Duration::ZERO,
                fsync_last: None,
                checkpoints: 0,
                rotations: 0,
                io_errors: 0,
            },
            closed: false,
            retention_job: None,
        }
    }

    /// The session id.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// The session directory.
    #[must_use]
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// What is being recorded right now.
    #[must_use]
    pub fn mode(&self) -> WriterMode {
        match (self.io_fail, self.mode) {
            (Some(_), WriterMode::Normal) => WriterMode::EventsOnly(DegradeReason::IoError),
            (_, m) => m,
        }
    }

    /// Time until the next checkpoint is due (zero if overdue).
    #[must_use]
    pub fn next_checkpoint_in(&self) -> Duration {
        self.cfg.checkpoint_interval.saturating_sub(self.last_ckpt.elapsed())
    }

    /// Counters and latency percentiles.
    #[must_use]
    pub fn stats(&self) -> WriterStats {
        let c = &self.counters;
        let up = c.started.elapsed();
        let secs = up.as_secs_f64().max(1e-9);
        WriterStats {
            uptime: up,
            bytes_written: c.bytes,
            records_written: c.records,
            records_dropped: c.dropped,
            records_buffered: self.buffer.len() as u64,
            bytes_per_sec: c.bytes as f64 / secs,
            records_per_sec: c.records as f64 / secs,
            write_latency_p50: c.latency.quantile(0.5),
            write_latency_p99: c.latency.quantile(0.99),
            write_latency_max: (c.records > 0).then(|| c.latency.max()),
            fsync_count: c.fsync_count,
            fsync_total: c.fsync_total,
            fsync_max: (c.fsync_count > 0).then_some(c.fsync_max),
            fsync_last: c.fsync_last,
            checkpoints: c.checkpoints,
            rotations: c.rotations,
            io_errors: c.io_errors,
            segment_seq: self.seg.seq,
            session_bytes: self.session_bytes(),
            mode: self.mode(),
        }
    }

    /// Bytes of this session on disk right now (sealed segments plus the good part of the open one).
    #[must_use]
    pub fn session_bytes(&self) -> u64 {
        self.sealed_bytes + self.seg.good_len
    }

    /// How full the tightest configured byte cap is, as a fraction of that cap (`0.0` empty, `1.0` the cap
    /// is reached): the session's own bytes against the per-session cap, the whole store (other sessions as
    /// last measured plus this one) against the whole-store cap. `None` when no cap is configured. Exact
    /// arithmetic on counters, so it is cheap and may be asked after every append.
    #[must_use]
    pub fn cap_fill(&self) -> Option<f64> {
        let own = self.session_bytes();
        let frac = |used: u64, cap: u64| used as f64 / cap.max(1) as f64;
        let session = self.cfg.max_session_bytes.map(|cap| frac(own, cap));
        let total = self.cfg.max_total_bytes.map(|cap| frac(self.others_bytes.saturating_add(own), cap));
        match (session, total) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    // ---- raw frame writing ---------------------------------------------------------------------

    fn write_frame(&mut self, payload: &[u8], meta: &FrameMeta) -> io::Result<()> {
        let mut buf = std::mem::take(&mut self.scratch);
        buf.clear();
        let framed = format::append_frame(&mut buf, payload).map_err(invalid);
        let result = framed.and_then(|()| {
            if self.seg.poisoned {
                return Err(io::Error::other("segment tail could not be rolled back"));
            }
            match self.seg.file.append(&buf) {
                Ok(()) => Ok(()),
                Err(e) => {
                    if self.seg.file.truncate(self.seg.good_len).is_err() {
                        self.seg.poisoned = true;
                    }
                    Err(e)
                }
            }
        });
        if result.is_ok() {
            let crc = crc_of(&buf);
            let offset = self.seg.good_len;
            self.seg.good_len += buf.len() as u64;
            self.seg.index.push_frame(offset, u32::try_from(payload.len()).unwrap_or(u32::MAX), crc, meta);
            self.counters.bytes += buf.len() as u64;
            self.counters.records += 1;
            if !matches!(meta.kind, RecordKind::MetricTable) {
                self.seg.has_data = true;
            }
        }
        self.scratch = buf;
        result
    }

    /// Encodes and writes one record, rotating first if the segment is full. No mode checks.
    fn write_direct(&mut self, rec: &Record) -> io::Result<()> {
        let payload = format::encode_record(rec).map_err(invalid)?;
        let meta = FrameMeta::of(rec);
        self.write_payload(&payload, &meta)
    }

    fn write_payload(&mut self, payload: &[u8], meta: &FrameMeta) -> io::Result<()> {
        self.rotate_if_needed(payload.len() as u64 + 8)?;
        if meta.kind == RecordKind::Metrics && !self.pending_tables.is_empty() {
            self.write_pending_tables()?;
        }
        self.write_frame(payload, meta)
    }

    fn write_pending_tables(&mut self) -> io::Result<()> {
        let pending: Vec<u32> = self.pending_tables.iter().copied().collect();
        for index in pending {
            let Some(desc) = self.tables.get(&index).cloned() else {
                self.pending_tables.remove(&index);
                continue;
            };
            let rec = Record::MetricTable { index, desc };
            let payload = format::encode_record(&rec).map_err(invalid)?;
            self.write_frame(&payload, &FrameMeta::of(&rec))?;
            self.pending_tables.remove(&index);
        }
        Ok(())
    }

    fn rotate_if_needed(&mut self, incoming: u64) -> io::Result<()> {
        let full = self.seg.has_data && self.seg.good_len + incoming > self.cfg.segment_bytes;
        if full || self.seg.poisoned || self.seg.sync_failed {
            self.rotate()?;
        }
        Ok(())
    }

    fn account_sync(&mut self, d: Duration) {
        let c = &mut self.counters;
        c.fsync_count += 1;
        c.fsync_total += d;
        c.fsync_max = c.fsync_max.max(d);
        c.fsync_last = Some(d);
    }

    /// `fdatasync` of the active segment. A failure marks the segment (see [`ActiveSegment::sync_failed`]).
    fn timed_sync(&mut self) -> io::Result<()> {
        let t = Instant::now();
        let r = self.seg.file.sync_data();
        self.account_sync(t.elapsed());
        if r.is_err() {
            self.seg.sync_failed = true;
        }
        r
    }

    /// Writes a sidecar (temp file, `fdatasync`, rename); the time counts as sync time.
    fn persist_index(&mut self, index: &SegmentIndex, path: &std::path::Path) {
        let t = Instant::now();
        let r = self.io.write_atomic(&sidecar_path(path), &index.to_bytes());
        self.account_sync(t.elapsed());
        if let Err(e) = r {
            tracing::debug!(error = %e, "sidecar index not written (it is rebuildable)");
        }
    }

    fn rotate(&mut self) -> io::Result<()> {
        // After a failed sync, syncing again would only prove the kernel forgot the error.
        if !self.seg.sync_failed {
            self.timed_sync()?;
        }
        let (next, dir_sync) = Self::new_segment(self.io.as_ref(), &self.dir, self.seg.seq + 1, &self.cfg)?;
        let mut old = std::mem::replace(&mut self.seg, next);
        self.account_sync(dir_sync);
        self.sealed_bytes += old.good_len;
        let index = std::mem::replace(&mut old.index, SegmentIndex::new(old.seq, self.cfg.index_block_bytes));
        let lost_sync = old.sync_failed.then_some((old.seq, old.good_len));
        // A segment whose sync failed gets no sidecar: it would vouch for data that may not be there.
        if lost_sync.is_none() {
            self.persist_index(&index, &old.path);
        }
        drop(old);
        self.counters.rotations += 1;
        self.pending_tables = self.tables.keys().copied().collect();
        self.write_pending_tables()?;
        if let Some((seq, bytes)) = lost_sync {
            let note = event_note(format!(
                "fdatasync failed on segment {seq}; its {bytes} bytes are not known to be durable and a power cut may lose them"
            ));
            self.write_direct(&note)?;
        }
        self.spawn_retention();
        Ok(())
    }

    /// Applies the retention policy on a helper thread so recording never waits for it. At most one
    /// sweep runs at a time; the sweep is cancelled and joined when the writer ends.
    fn spawn_retention(&mut self) {
        let Some(policy) = self.cfg.retention.clone() else { return };
        if self.retention_job.as_ref().is_some_and(|j| !j.handle.is_finished()) {
            return;
        }
        self.reap_retention();
        let store = self.store.clone();
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let spawned = std::thread::Builder::new().name("hypsicare-retention".into()).spawn(move || {
            if let Err(e) = store.retention_sweep(&policy, &token)
                && !matches!(e, StoreError::Cancelled(_))
            {
                tracing::warn!(error = %e, "retention sweep failed");
            }
        });
        match spawned {
            Ok(handle) => self.retention_job = Some(RetentionJob { handle, cancel }),
            Err(e) => tracing::warn!(error = %e, "cannot start the retention thread"),
        }
    }

    /// Writes the sidecar of the active segment (unless a failed sync makes its data suspect).
    fn persist_active(&mut self) {
        if self.seg.sync_failed {
            return;
        }
        let path = self.seg.path.clone();
        let blank = SegmentIndex::new(self.seg.seq, self.cfg.index_block_bytes);
        let idx = std::mem::replace(&mut self.seg.index, blank);
        self.persist_index(&idx, &path);
        self.seg.index = idx;
    }

    fn reap_retention(&mut self) {
        if let Some(job) = self.retention_job.take() {
            let _ = job.handle.join();
        }
    }

    /// Waits for a retention sweep started by a segment rotation, if one is running (tests, orderly
    /// shutdown). Never needed for correctness.
    pub fn wait_for_retention(&mut self) {
        self.reap_retention();
    }

    fn stop_retention(&mut self) {
        if let Some(job) = &self.retention_job {
            job.cancel.cancel();
        }
        self.reap_retention();
    }

    // ---- limits and degradation ----------------------------------------------------------------

    fn maintain(&mut self, now: Instant) {
        if self.last_limits.is_none_or(|t| now.duration_since(t) >= self.cfg.limits_check_interval) {
            self.last_limits = Some(now);
            self.free_bytes = self.io.free_bytes(&self.dir).ok();
            if self.cfg.max_total_bytes.is_some()
                && self.last_others.is_none_or(|t| now.duration_since(t) >= OTHERS_CHECK_INTERVAL)
            {
                self.last_others = Some(now);
                self.others_bytes = self.store.total_bytes_except(&self.id);
            }
        }
        // Byte caps are plain arithmetic on counters, so they are evaluated on every append and are exact;
        // only the system calls above are rate limited.
        let desired = self.desired_mode();
        self.set_mode(desired);
    }

    fn desired_mode(&self) -> WriterMode {
        let cur = self.mode;
        let active = |r: DegradeReason| match cur {
            WriterMode::EventsOnly(x) | WriterMode::Stopped(x) => x == r,
            WriterMode::Normal => false,
        };
        // `limit` with 1/16 hysteresis once the condition is active.
        let reached = |value: u64, limit: u64, r: DegradeReason| {
            let eff = if active(r) { limit - limit / 16 } else { limit };
            value >= eff
        };
        let margin = |cap: u64| cap / 8 + 4096;
        let mut worst = WriterMode::Normal;
        let mut consider = |m: WriterMode| {
            let rank = |m: WriterMode| match m {
                WriterMode::Normal => 0,
                WriterMode::EventsOnly(_) => 1,
                WriterMode::Stopped(_) => 2,
            };
            if rank(m) > rank(worst) {
                worst = m;
            }
        };
        let own = self.session_bytes();
        if let Some(cap) = self.cfg.max_session_bytes {
            if reached(own, cap.saturating_add(margin(cap)), DegradeReason::SessionCap) {
                consider(WriterMode::Stopped(DegradeReason::SessionCap));
            } else if reached(own, cap, DegradeReason::SessionCap) {
                consider(WriterMode::EventsOnly(DegradeReason::SessionCap));
            }
        }
        if let Some(cap) = self.cfg.max_total_bytes {
            let total = self.others_bytes.saturating_add(own);
            if reached(total, cap.saturating_add(margin(cap)), DegradeReason::GlobalCap) {
                consider(WriterMode::Stopped(DegradeReason::GlobalCap));
            } else if reached(total, cap, DegradeReason::GlobalCap) {
                consider(WriterMode::EventsOnly(DegradeReason::GlobalCap));
            }
        }
        if let Some(free) = self.free_bytes {
            let reserve = self.cfg.min_free_bytes;
            if reserve > 0 || free == 0 {
                let thr = if active(DegradeReason::LowDisk) {
                    reserve.saturating_add(reserve / 8).saturating_add(1)
                } else {
                    reserve
                };
                if free < reserve / 4 || free == 0 {
                    consider(WriterMode::Stopped(DegradeReason::LowDisk));
                } else if free < thr {
                    consider(WriterMode::EventsOnly(DegradeReason::LowDisk));
                }
            }
        }
        worst
    }

    fn set_mode(&mut self, new: WriterMode) {
        let old = self.mode;
        if old == new {
            return;
        }
        self.mode = new;
        tracing::warn!(session = %self.id.as_str(), from = ?old, to = ?new, "store writer mode changed");
        // Every step down is written to the recording itself, durably, before records are refused: a
        // recording that simply stops saving (a quarter of the free-space reserve left, a size cap) must say so
        // even if the machine dies while it is stopped. The dropped interval is only a `Gap` once recording
        // resumes (or the writer is closed), so this note is what a reader of a dead recording finds.
        let note = match (old, new) {
            (WriterMode::Normal, WriterMode::EventsOnly(r)) => {
                Some(format!("{DEGRADE_NOTE_EVENTS_ONLY}: {r:?}; metrics are not being recorded"))
            }
            (WriterMode::Normal | WriterMode::EventsOnly(_), WriterMode::Stopped(r)) => Some(format!(
                "{DEGRADE_NOTE_STOPPED}: {r:?}; no further records are being saved until the condition clears"
            )),
            _ => None,
        };
        if let Some(message) = note {
            self.write_marker(message);
        }
    }

    /// Writes a degradation note, syncs it and writes a `Checkpoint`, so the note is durable. A note that cannot
    /// be written now is kept and tried again when the writer is dropped.
    fn write_marker(&mut self, message: String) {
        let result = self.write_direct(&event_note(message.clone())).and_then(|()| self.timed_sync()).and_then(|()| {
            self.ckpt_seq += 1;
            self.write_direct(&Record::Checkpoint { ts: Timestamp::now(), seq: self.ckpt_seq })
        });
        match result {
            Ok(()) => {
                self.counters.checkpoints += 1;
                self.persist_active();
            }
            Err(_) => {
                if self.pending_markers.len() < 8 {
                    self.pending_markers.push(message);
                }
            }
        }
    }

    /// The `Gap` that closes the dropped interval `g`, ending at `to`.
    fn gap_record(g: &GapTracker, to: Timestamp, unwritten: u64) -> Record {
        let mut reason =
            String::from("records dropped while the store was degraded (low disk, size cap or write failures)");
        let lost = g.evicted + unwritten;
        if lost > 0 {
            reason.push_str(&format!(
                "; {lost} events that had been held in memory were lost because they were never written"
            ));
        }
        Record::Gap { from: g.from, to, reason }
    }

    fn note_drop(&mut self, rec: &Record) {
        self.counters.dropped += 1;
        self.extend_gap(rec.timestamp().unwrap_or_else(Timestamp::now), 0);
    }

    /// Records that something at `ts` was lost; `evicted` of the lost records had been promised to the
    /// caller as buffered.
    fn extend_gap(&mut self, ts: Timestamp, evicted: u64) {
        match &mut self.gap {
            Some(g) => {
                g.from = g.from.min(ts);
                g.last = g.last.max(ts);
                g.evicted += evicted;
            }
            None => self.gap = Some(GapTracker { from: ts, last: ts, evicted }),
        }
    }

    fn on_io_error(&mut self, e: &io::Error) {
        self.counters.io_errors += 1;
        let backoff = self.io_fail.map_or(IO_BACKOFF_START, |f| (f.backoff * 2).min(IO_BACKOFF_MAX));
        self.io_fail = Some(IoFail { until: Instant::now() + backoff, backoff });
        tracing::warn!(session = %self.id.as_str(), error = %e, disk_full = is_disk_full(e), ?backoff, "store write failed");
    }

    fn droppable_when_degraded(kind: RecordKind) -> bool {
        matches!(kind, RecordKind::Metrics | RecordKind::Inventory | RecordKind::TestProgress)
    }

    /// Holds a record in memory while the disk fails. When the buffer is full the oldest *ordinary*
    /// record is evicted first (error-or-worse events last), and every eviction is added to the pending
    /// `Gap`, so the loss is on disk as soon as writing resumes.
    fn buffer_push(&mut self, rec: &Record, payload: Vec<u8>) {
        let precious = matches!(rec, Record::Event(e) if e.severity.is_at_least(Severity::Error));
        let ts = rec.timestamp().unwrap_or_else(Timestamp::now);
        self.buffer_bytes += payload.len();
        self.buffer.push_back(Buffered { payload, meta: FrameMeta::of(rec), ts, precious });
        while self.buffer.len() > BUFFER_MAX_RECORDS || self.buffer_bytes > BUFFER_MAX_BYTES {
            let at = self.buffer.iter().position(|b| !b.precious).unwrap_or(0);
            let Some(gone) = self.buffer.remove(at) else { break };
            self.buffer_bytes = self.buffer_bytes.saturating_sub(gone.payload.len());
            self.counters.dropped += 1;
            self.extend_gap(gone.ts, 1);
        }
    }

    /// Writes buffered records, then the closing `Gap` if one is pending. Stops at the first failure.
    fn recover_pending(&mut self, up_to: Timestamp) -> io::Result<()> {
        while let Some(b) = self.buffer.pop_front() {
            if let Err(e) = self.write_payload(&b.payload, &b.meta) {
                self.buffer.push_front(b);
                return Err(e);
            }
            self.buffer_bytes = self.buffer_bytes.saturating_sub(b.payload.len());
        }
        if self.mode == WriterMode::Normal
            && let Some(g) = self.gap
        {
            let to = up_to.max(g.last);
            let rec = Self::gap_record(&g, to, 0);
            self.write_direct(&rec)?;
            self.gap = None;
        }
        Ok(())
    }

    // ---- public write API ----------------------------------------------------------------------

    /// Appends one record.
    ///
    /// Returns what happened to it; I/O failures and full disks are absorbed (see [`AppendOutcome`]).
    /// `MetricTable` records are indexed by the writer: redefining an index with a different
    /// description is an error, repeating an identical definition is a no-op, and the whole table is
    /// re-emitted at the start of every segment.
    ///
    /// # Errors
    /// [`StoreError::Closed`], [`StoreError::RecordTooLarge`], [`StoreError::Encode`] and
    /// [`StoreError::MetricConflict`]. Nothing is written or changed when an error is returned.
    pub fn append(&mut self, rec: &Record) -> Result<AppendOutcome> {
        if self.closed {
            return Err(StoreError::Closed);
        }
        let started = Instant::now();
        let kind = RecordKind::of(rec);
        let mut table_new = false;
        if let Record::MetricTable { index, desc } = rec {
            match self.tables.get(index) {
                Some(d) if d != desc => return Err(StoreError::MetricConflict { index: *index }),
                Some(_) if !self.pending_tables.contains(index) => return Ok(AppendOutcome::Redundant),
                Some(_) => {}
                None => table_new = true,
            }
        }
        let payload = if kind == RecordKind::MetricTable { Vec::new() } else { format::encode_record(rec)? };
        if table_new && let Record::MetricTable { index, desc } = rec {
            self.tables.insert(*index, desc.clone());
            self.pending_tables.insert(*index);
        }
        self.maintain(started);
        let outcome = self.dispatch(rec, kind, payload, started);
        self.counters.latency.record(started.elapsed());
        if self.last_ckpt.elapsed() >= self.cfg.checkpoint_interval {
            self.checkpoint()?;
        }
        Ok(outcome)
    }

    fn dispatch(&mut self, rec: &Record, kind: RecordKind, payload: Vec<u8>, now: Instant) -> AppendOutcome {
        let mode = self.mode;
        let failing = self.io_fail.is_some_and(|f| now < f.until);
        let allowed = match mode {
            WriterMode::Normal => true,
            WriterMode::EventsOnly(_) => !Self::droppable_when_degraded(kind),
            WriterMode::Stopped(_) => matches!(kind, RecordKind::Gap | RecordKind::SessionEnd),
        };
        let reason = match mode {
            WriterMode::EventsOnly(r) | WriterMode::Stopped(r) => r,
            WriterMode::Normal => DegradeReason::IoError,
        };
        if !allowed {
            if kind != RecordKind::MetricTable {
                self.note_drop(rec);
            }
            return if kind == RecordKind::MetricTable {
                AppendOutcome::Buffered(reason)
            } else {
                AppendOutcome::Dropped(reason)
            };
        }
        if failing {
            if kind == RecordKind::MetricTable {
                return AppendOutcome::Buffered(DegradeReason::IoError);
            }
            if Self::droppable_when_degraded(kind) {
                self.note_drop(rec);
                return AppendOutcome::Dropped(DegradeReason::IoError);
            }
            self.buffer_push(rec, payload);
            return AppendOutcome::Buffered(DegradeReason::IoError);
        }
        let ts = rec.timestamp().unwrap_or_else(Timestamp::now);
        // Records that come first when writing resumes: buffered ones, then the gap that closes.
        let result = self.recover_pending(ts).and_then(|()| {
            if kind == RecordKind::MetricTable {
                self.write_pending_tables()
            } else {
                self.write_payload(&payload, &FrameMeta::of(rec))
            }
        });
        match result {
            Ok(()) => {
                self.io_fail = None;
                AppendOutcome::Written
            }
            Err(e) => {
                self.on_io_error(&e);
                if kind == RecordKind::MetricTable {
                    AppendOutcome::Buffered(DegradeReason::IoError)
                } else if Self::droppable_when_degraded(kind) {
                    self.note_drop(rec);
                    AppendOutcome::Dropped(DegradeReason::IoError)
                } else {
                    self.buffer_push(rec, payload);
                    AppendOutcome::Buffered(DegradeReason::IoError)
                }
            }
        }
    }

    /// Writes a checkpoint: `fdatasync`, then a `Checkpoint` record (so everything before it is durable),
    /// then refreshes the sidecar index. Does nothing while the writer is stopped or the disk is failing.
    ///
    /// # Errors
    /// [`StoreError::Closed`]. I/O failures degrade the writer instead of failing the call.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.closed {
            return Err(StoreError::Closed);
        }
        self.last_ckpt = Instant::now();
        if matches!(self.mode, WriterMode::Stopped(_)) || self.io_fail.is_some_and(|f| self.last_ckpt < f.until) {
            return Ok(());
        }
        if self.seg.sync_failed
            && let Err(e) = self.rotate()
        {
            self.on_io_error(&e);
            return Ok(());
        }
        let result = self.timed_sync().and_then(|()| {
            self.ckpt_seq += 1;
            self.write_direct(&Record::Checkpoint { ts: Timestamp::now(), seq: self.ckpt_seq })
        });
        match result {
            Ok(()) => {
                self.counters.checkpoints += 1;
                self.persist_active();
            }
            Err(e) => self.on_io_error(&e),
        }
        Ok(())
    }

    /// Call from the owning loop when idle: writes the checkpoint if one is due and re-evaluates limits.
    ///
    /// # Errors
    /// [`StoreError::Closed`].
    pub fn tick(&mut self) -> Result<()> {
        if self.closed {
            return Err(StoreError::Closed);
        }
        self.maintain(Instant::now());
        if self.last_ckpt.elapsed() >= self.cfg.checkpoint_interval {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Ends the session cleanly: closes any pending `Gap`, writes `SessionEnd` and a final checkpoint,
    /// syncs, writes the sidecar and releases the lock. Best effort when the disk is failing; the report
    /// says whether `SessionEnd` made it.
    ///
    /// # Errors
    /// [`StoreError::Closed`] if already finished.
    pub fn finish(mut self, reason: EndReason) -> Result<FinishReport> {
        if self.closed {
            return Err(StoreError::Closed);
        }
        self.closed = true;
        let now = Timestamp::now();
        self.mode = WriterMode::Normal;
        self.io_fail = None;
        let mut end_written = false;
        let _ = (|| -> io::Result<()> {
            self.recover_pending(now)?;
            self.write_direct(&Record::SessionEnd { ts: now, reason })?;
            end_written = true;
            self.timed_sync()?;
            self.ckpt_seq += 1;
            self.write_direct(&Record::Checkpoint { ts: Timestamp::now(), seq: self.ckpt_seq })?;
            self.counters.checkpoints += 1;
            self.timed_sync()
        })();
        self.persist_active();
        self.stop_retention();
        Ok(FinishReport { session_end_written: end_written, stats: self.stats() })
    }

    /// Runs a cancellable consistency self-check of what has been written (a full re-scan).
    ///
    /// # Errors
    /// As [`SessionReader::verify_full`].
    pub fn verify(&self, cancel: &CancelToken) -> Result<crate::RecoveryReport> {
        check_cancel(cancel)?;
        SessionReader::open_dir_with(self.id.clone(), &self.dir, self.cfg.index_block_bytes, cancel)?
            .verify_full(cancel)
    }

    /// Lists the segment files currently on disk (diagnostics).
    ///
    /// # Errors
    /// [`StoreError::Io`].
    pub fn segment_paths(&self) -> Result<Vec<PathBuf>> {
        Ok(list_segments(&self.dir).map_err(|e| StoreError::io(&self.dir, e))?.into_iter().map(|e| e.path).collect())
    }
}

impl Drop for SessionWriter {
    fn drop(&mut self) {
        if !self.closed {
            // Dropped without `finish` (panic unwinding, cancellation): keep what was written durable.
            // No `SessionEnd`: the session is honestly unterminated. Best effort first: degradation notes that
            // could not be written, and the pending `Gap` of an interval that was dropped (the mode may still be
            // degraded, which `recover_pending` would refuse to close).
            self.io_fail = None;
            for m in std::mem::take(&mut self.pending_markers) {
                let _ = self.write_direct(&event_note(m));
            }
            while let Some(b) = self.buffer.pop_front() {
                if self.write_payload(&b.payload, &b.meta).is_err() {
                    self.buffer.push_front(b);
                    break;
                }
            }
            if let Some(g) = self.gap {
                let to = Timestamp::now().max(g.last);
                let unwritten = self.buffer.len() as u64;
                let rec = Self::gap_record(&g, to, unwritten);
                if self.write_direct(&rec).is_ok() {
                    self.gap = None;
                }
            }
            if self.seg.file.sync_data().is_err() {
                self.seg.sync_failed = true;
            }
            self.persist_active();
        }
        self.stop_retention();
    }
}

fn crc_of(frame: &[u8]) -> u32 {
    frame.get(4..8).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn create_private_dir(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(|e| StoreError::io(path, e))
}

fn create_private_dir_exclusive(path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}
