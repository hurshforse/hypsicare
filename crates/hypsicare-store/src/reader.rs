//! [`SessionReader`]: read-only access to one session, safe against a live writer and against a
//! writer that died mid-frame.
//!
//! A reader is a snapshot taken at [`SessionReader::open`]; [`SessionReader::refresh`] picks up what the
//! writer appended since (incrementally: only the new bytes are scanned). Readers never write, truncate
//! or create anything.
//!
//! Conventions:
//!
//! * Results are in **append order** (the order frames were written), which is what pagination cursors
//!   rely on. Wall-clock time may step backwards; time filters therefore look at every record, using the
//!   index only to skip blocks that provably cannot match.
//! * A [`TimeRange`] filter on records matches a record whose time (or time span, for a gap or a finished
//!   test) overlaps `[start, end)`. Records that carry no time (`MetricTable`, `Inventory`, unknown) are
//!   returned only when no range is given.
//! * Sidecar indexes are hints. Their bytes are not re-read on open (that is the point of an index), so
//!   [`RecoveryReport::unverified_bytes`] says how much a report rests on a hint; damage inside such bytes
//!   is folded into [`SessionReader::recovery`] as soon as a read touches it, and
//!   [`SessionReader::reverify`] replaces the hints by a full scan. The facts the verdicts depend on (the
//!   last frame, the last state-changing frame, the last sample) are re-checked against the data whenever
//!   a sidecar is used.
//! * "Last sample time" is the time of the last `Metrics` record in append order.

use crate::error::{Result, StoreError, check_cancel};
use crate::format::{HEADER_LEN, HeaderStatus, KindSet, RecordKind};
use crate::index::{TailState, record_in_range};
use crate::info::{RecordPos, RecoveryReport, SessionInfo};
use crate::layout::{self, dir_size, list_segments};
use crate::segment::{Segment, SidecarState};
use crate::series::{Series, SeriesBuilder};
use hypsicare_core::{
    BootId, CancelToken, Event, EventFilter, HostIdent, MetricDesc, MetricId, Opaque, Reading, Record, RecorderConfig,
    SessionId, Stats, StatsAccumulator, TestMismatch, TestProgress, TestResult, TestRunId, TestSpec, TimeRange,
    Timestamp,
};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// Largest page an event query returns.
pub const MAX_PAGE: usize = 10_000;
const MAX_RUNS: usize = 10_000;
const MAX_MISMATCHES_PER_RUN: usize = 100;

/// The result of a scan together with how many frames could not be read while producing it. A damaged
/// frame is skipped and counted, never silently absorbed: if `skipped_frames` is not zero, `items` may be
/// missing what those frames held.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scan<T> {
    /// The result.
    pub items: T,
    /// Damaged regions and undecodable frames met while scanning.
    pub skipped_frames: u64,
}

/// A record with its position.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredRecord {
    /// Where the frame lives.
    pub pos: RecordPos,
    /// The record.
    pub record: Record,
}

/// An event with its position (usable as a cursor).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEvent {
    /// Where the frame lives; pass it back as [`EventQuery::cursor`] to continue after this event.
    pub pos: RecordPos,
    /// The event.
    pub event: Event,
}

/// Direction of an event query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Order {
    /// Oldest first (append order).
    #[default]
    Oldest,
    /// Newest first.
    Newest,
}

/// An event query.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventQuery {
    /// Which events.
    pub filter: EventFilter,
    /// Page size (clamped to `1..=`[`MAX_PAGE`]).
    pub limit: usize,
    /// Continue after (for [`Order::Oldest`]) or before (for [`Order::Newest`]) this position.
    pub cursor: Option<RecordPos>,
    /// Direction.
    pub order: Order,
}

/// One page of events.
#[derive(Debug, Clone, PartialEq)]
pub struct EventPage {
    /// The events, in query order.
    pub events: Vec<StoredEvent>,
    /// Cursor for the next page; `None` when this page reached the end of the data seen so far.
    pub next: Option<RecordPos>,
    /// Frames that could not be read while answering.
    pub skipped_frames: u64,
}

/// A recorded gap.
#[derive(Debug, Clone, PartialEq)]
pub struct GapInfo {
    /// Where the record lives.
    pub pos: RecordPos,
    /// Start of the unrecorded interval.
    pub from: Timestamp,
    /// End of the unrecorded interval.
    pub to: Timestamp,
    /// Why.
    pub reason: String,
}

/// An inventory snapshot with an approximate time (the record itself has none).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredInventory {
    /// Where the record lives.
    pub pos: RecordPos,
    /// Lower bound of the snapshot's wall time (see [`SessionReader::inventories`]).
    pub approx_wall_ms: Option<i64>,
    /// The snapshot.
    pub snapshot: Opaque,
}

/// A `SessionStart` record (a session has one per boot it was written in).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionStartInfo {
    /// Where the record lives.
    pub pos: RecordPos,
    /// Time.
    pub ts: Timestamp,
    /// Boot.
    pub boot_id: BootId,
    /// Recording application version.
    pub app_version: String,
    /// Machine identity.
    pub host: HostIdent,
    /// Recorder configuration.
    pub recorder_config: RecorderConfig,
}

/// A test run reconstructed from the records, including runs that never finished.
#[derive(Debug, Clone, PartialEq)]
pub struct TestRunInfo {
    /// Run id.
    pub run: TestRunId,
    /// Position of the first record of the run.
    pub first_pos: RecordPos,
    /// What was run (`None` if the `TestStarted` record is missing).
    pub spec: Option<TestSpec>,
    /// Start time.
    pub started: Option<Timestamp>,
    /// The last progress report.
    pub last_progress: Option<TestProgress>,
    /// Mismatch records seen (the first few are kept in `mismatches`).
    pub mismatch_count: u64,
    /// The first recorded mismatches (capped).
    pub mismatches: Vec<TestMismatch>,
    /// The final result. `None` means the run is unfinished in this recording: the recorder or the
    /// machine stopped first. Whether that is an interruption is for the analysis layer to say.
    pub result: Option<TestResult>,
}

impl TestRunInfo {
    /// `true` if a `TestFinished` record exists.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.result.is_some()
    }
}

/// The session's metric index table (index to description).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetricTable {
    entries: BTreeMap<u32, MetricDesc>,
    /// Frames that could not be read while collecting the table.
    pub skipped_frames: u64,
}

impl MetricTable {
    /// Description for an index.
    #[must_use]
    pub fn get(&self, index: u32) -> Option<&MetricDesc> {
        self.entries.get(&index)
    }
    /// All indices whose description has this id (normally exactly one).
    #[must_use]
    pub fn indices_of(&self, id: &MetricId) -> Vec<u32> {
        self.entries.iter().filter(|(_, d)| &d.id == id).map(|(i, _)| *i).collect()
    }
    /// Entries in index order.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &MetricDesc)> {
        self.entries.iter().map(|(i, d)| (*i, d))
    }
    /// Number of metrics.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    /// `true` if no metric was ever described.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Read-only view of one session.
pub struct SessionReader {
    id: SessionId,
    dir: PathBuf,
    block_bytes: u64,
    segments: Vec<Segment>,
    table: OnceLock<MetricTable>,
    /// Damage found by reads that the sidecars did not know: `(segment, block start) -> frames skipped`.
    observed: Mutex<BTreeMap<(u32, u64), u64>>,
}

impl std::fmt::Debug for SessionReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionReader").field("id", &self.id).field("segments", &self.segments.len()).finish()
    }
}

impl SessionReader {
    /// Opens the session stored in `dir` (a directory named after its id).
    ///
    /// # Errors
    /// [`StoreError::NotFound`] if the directory does not exist, [`StoreError::Io`] on read failures.
    pub fn open_dir(id: SessionId, dir: &Path) -> Result<Self> {
        Self::open_dir_cancellable(id, dir, &CancelToken::new())
    }

    /// Like [`Self::open_dir`], but the scan of segments that have no usable sidecar (the unindexed tail
    /// of a killed writer can be megabytes) stops with [`StoreError::Cancelled`] when `cancel` fires.
    ///
    /// # Errors
    /// As [`Self::open_dir`], plus [`StoreError::Cancelled`].
    pub fn open_dir_cancellable(id: SessionId, dir: &Path, cancel: &CancelToken) -> Result<Self> {
        Self::open_dir_with(id, dir, crate::index::DEFAULT_BLOCK_BYTES, cancel)
    }

    pub(crate) fn open_dir_with(id: SessionId, dir: &Path, block_bytes: u64, cancel: &CancelToken) -> Result<Self> {
        match std::fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(StoreError::not_found(&id)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(StoreError::not_found(&id)),
            Err(e) => return Err(StoreError::io(dir, e)),
        }
        let mut r = Self {
            id,
            dir: dir.to_path_buf(),
            block_bytes,
            segments: Vec::new(),
            table: OnceLock::new(),
            observed: Mutex::new(BTreeMap::new()),
        };
        r.refresh_with(cancel)?;
        Ok(r)
    }

    /// Re-reads the directory and scans only what changed since the last call: new bytes of known
    /// segments and new segments. Segments deleted by retention disappear.
    ///
    /// # Errors
    /// [`StoreError::Io`] on read failures.
    pub fn refresh(&mut self) -> Result<()> {
        self.refresh_with(&CancelToken::new())
    }

    /// [`Self::refresh`] with cancellation.
    ///
    /// A segment file that was replaced by a new file of the same name (the writer recreates a segment
    /// that a crash left without a header) is detected by its inode and reloaded.
    ///
    /// # Errors
    /// [`StoreError::Io`], [`StoreError::Cancelled`].
    pub fn refresh_with(&mut self, cancel: &CancelToken) -> Result<()> {
        check_cancel(cancel)?;
        let entries = list_segments(&self.dir).map_err(|e| StoreError::io(&self.dir, e))?;
        let mut old: HashMap<u32, Segment> =
            std::mem::take(&mut self.segments).into_iter().map(|s| (s.seq, s)).collect();
        let mut next = Vec::with_capacity(entries.len());
        for e in &entries {
            let seg = match old.remove(&e.seq) {
                Some(mut s) if !s.is_replaced() => match s.refresh(cancel) {
                    Ok(()) => s,
                    Err(err) => return Err(StoreError::scan(&e.path, err)),
                },
                _ => match Segment::load(e, self.block_bytes, cancel) {
                    Ok(s) => s,
                    // Deleted between listing and opening (retention): not an error.
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(StoreError::scan(&e.path, err)),
                },
            };
            next.push(seg);
        }
        self.segments = next;
        self.table = OnceLock::new();
        let live: Vec<u32> = self.segments.iter().map(|s| s.seq).collect();
        self.observed_map().retain(|(seq, _), _| live.contains(seq));
        Ok(())
    }

    /// The session id.
    #[must_use]
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// The session directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// First and last segment sequence numbers present.
    #[must_use]
    pub fn segment_range(&self) -> Option<(u32, u32)> {
        Some((self.segments.first()?.seq, self.segments.last()?.seq))
    }

    pub(crate) fn segments(&self) -> &[Segment] {
        &self.segments
    }

    fn observed_map(&self) -> std::sync::MutexGuard<'_, BTreeMap<(u32, u64), u64>> {
        self.observed.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads one block, remembering damage the index did not know about (see [`RecoveryReport`]).
    fn read_block(
        &self,
        seg: &Segment,
        block: &crate::index::Block,
        want: KindSet,
    ) -> Result<crate::segment::BlockRead> {
        let br = seg.read_block(block, want).map_err(|e| StoreError::scan(&seg.path, e))?;
        if br.new_damage {
            self.observed_map().entry((seg.seq, block.start)).or_insert(br.skipped.max(1));
        }
        Ok(br)
    }

    /// What recovery found, summed over all segments. See [`RecoveryReport`].
    ///
    /// For data covered by a sidecar index the figures are those of the index plus whatever reads of
    /// this reader have found damaged since; [`RecoveryReport::unverified_bytes`] says how much that
    /// is, and [`Self::reverify`] makes it zero.
    #[must_use]
    pub fn recovery(&self) -> RecoveryReport {
        let mut r = RecoveryReport::default();
        for s in &self.segments {
            r.unverified_bytes += s.trusted_bytes;
            r.torn_bytes += s.torn_bytes;
            r.corrupt_regions += s.index.corrupt_regions;
            r.corrupt_bytes += s.index.corrupt_bytes;
            r.undecodable_frames += s.index.undecodable;
            r.unknown_records += s.index.count(RecordKind::Unknown).saturating_sub(s.index.undecodable);
            match s.header {
                HeaderStatus::BadMagic | HeaderStatus::TooShort => r.bad_headers += 1,
                HeaderStatus::UnsupportedVersion(_) => r.unsupported_segments += 1,
                HeaderStatus::Valid { .. } => {}
            }
            match s.sidecar {
                SidecarState::Rejected => r.rejected_sidecars += 1,
                SidecarState::Absent => r.missing_sidecars += 1,
                SidecarState::Used => {}
            }
        }
        let seen = self.observed_map().len();
        r.damaged_blocks_seen = u32::try_from(seen).unwrap_or(u32::MAX);
        r.corrupt_regions += seen as u64;
        r.skipped_frames = r.corrupt_regions + r.undecodable_frames;
        if let Some(last) = self.segments.last() {
            r.newest_segment_torn_bytes = last.torn_bytes;
            let synced_to = last.index.last_checkpoint.map_or(HEADER_LEN, |c| c.end_offset);
            r.unsynced_tail_bytes = last.index.covered_end.saturating_sub(synced_to);
        }
        r
    }

    /// Session metadata.
    #[must_use]
    pub fn info(&self) -> SessionInfo {
        let mut counts = [0_u64; crate::format::KIND_COUNT];
        for s in &self.segments {
            for (c, n) in counts.iter_mut().zip(s.index.kind_counts) {
                *c += n;
            }
        }
        let all = [
            RecordKind::SessionStart,
            RecordKind::Metrics,
            RecordKind::MetricTable,
            RecordKind::Event,
            RecordKind::Inventory,
            RecordKind::TestStarted,
            RecordKind::TestProgress,
            RecordKind::TestMismatch,
            RecordKind::TestFinished,
            RecordKind::ServiceChange,
            RecordKind::Checkpoint,
            RecordKind::Gap,
            RecordKind::SessionEnd,
            RecordKind::Unknown,
        ];
        let record_counts = all.iter().map(|k| (*k, counts[k.idx()])).filter(|(_, n)| *n > 0).collect();
        let first = self.segments.iter().find_map(|s| s.index.first_ts);
        SessionInfo {
            id: self.id.clone(),
            boot_ids: self.boot_ids(),
            start_ms: first.map(|t| t.wall_ms).or_else(|| self.id.start_ms()),
            last_record: self.segments.iter().rev().find_map(|s| s.index.last_ts),
            last_sample: self.last_sample_time(),
            end: self.clean_end(),
            writer_active: layout::is_locked(&self.dir),
            size_bytes: dir_size(&self.dir),
            segments: u32::try_from(self.segments.len()).unwrap_or(u32::MAX),
            pinned: layout::is_pinned(&self.dir),
            record_counts,
            recovery: self.recovery(),
        }
    }

    /// Reason of the clean end, if the last state-changing record is a `SessionEnd`.
    #[must_use]
    pub fn clean_end(&self) -> Option<hypsicare_core::EndReason> {
        match self.segments.iter().rev().map(|s| s.index.state).find(|s| *s != TailState::Unchanged) {
            Some(TailState::Ended(r)) => Some(r),
            _ => None,
        }
    }

    /// Time of the last metric sample (last `Metrics` record in append order).
    #[must_use]
    pub fn last_sample_time(&self) -> Option<Timestamp> {
        self.segments.iter().rev().find_map(|s| s.index.last_metric_ts)
    }

    /// Time of the last timestamped record of any kind.
    #[must_use]
    pub fn last_record_time(&self) -> Option<Timestamp> {
        self.segments.iter().rev().find_map(|s| s.index.last_ts)
    }

    /// Boot ids in order of first appearance (from `SessionStart` records and event boot ids).
    #[must_use]
    pub fn boot_ids(&self) -> Vec<BootId> {
        let mut out: Vec<BootId> = Vec::new();
        for s in &self.segments {
            for b in &s.index.boots {
                if !out.iter().any(|o| &o.0 == b) {
                    out.push(BootId(b.clone()));
                }
            }
        }
        out
    }

    /// Visits the blocks that may hold records of `want` in `range`, in append order, with their decoded
    /// frames. The visitor returns `false` to stop.
    fn visit<F>(&self, want: KindSet, range: Option<&TimeRange>, cancel: &CancelToken, mut f: F) -> Result<u64>
    where
        F: FnMut(&Segment, &crate::index::Block, Vec<(u64, Record)>) -> bool,
    {
        let mut skipped = 0;
        for seg in &self.segments {
            for block in &seg.index.blocks {
                check_cancel(cancel)?;
                if !block.may_match(range, want) {
                    continue;
                }
                let br = self.read_block(seg, block, want)?;
                skipped += br.skipped;
                if !f(seg, block, br.frames) {
                    return Ok(skipped);
                }
            }
        }
        Ok(skipped)
    }

    /// Iterates records of the given kinds, optionally restricted to a time range. See the module docs
    /// for how ranges treat time-less records. Items are `Err` only for I/O failures; damaged data is
    /// skipped and counted in [`RecordIter::skipped_frames`].
    #[must_use]
    pub fn records(&self, range: Option<TimeRange>, kinds: KindSet) -> RecordIter<'_> {
        RecordIter { reader: self, range, kinds, seg: 0, block: 0, current: Vec::new().into_iter(), skipped: 0 }
    }

    /// The metric table (union over all segments; later definitions of an index replace earlier ones).
    ///
    /// Cached after the first successful read. If the table cannot be read (I/O failure) an empty table
    /// is returned for this call and the read is retried on the next one; use [`Self::metric_table_with`]
    /// to see the error and to be able to cancel.
    #[must_use]
    pub fn metric_table(&self) -> &MetricTable {
        match self.metric_table_with(&CancelToken::new()) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(session = %self.id.as_str(), error = %e, "metric table unreadable");
                static EMPTY: OnceLock<MetricTable> = OnceLock::new();
                EMPTY.get_or_init(MetricTable::default)
            }
        }
    }

    /// The metric table, cancellable, with errors reported.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn metric_table_with(&self, cancel: &CancelToken) -> Result<&MetricTable> {
        if let Some(t) = self.table.get() {
            return Ok(t);
        }
        let mut t = MetricTable::default();
        let want = KindSet::of(&[RecordKind::MetricTable]);
        t.skipped_frames = self.visit(want, None, cancel, |_, _, frames| {
            for (_, rec) in frames {
                if let Record::MetricTable { index, desc } = rec {
                    t.entries.insert(index, desc);
                }
            }
            true
        })?;
        Ok(self.table.get_or_init(|| t))
    }

    /// Downsamples one metric over `range` into at most `buckets` buckets of min/max/avg.
    ///
    /// Every bucket of the range is present. A bucket without values says why (`BucketStatus`): all
    /// samples unavailable, overlapping a recorded gap, or simply no samples. Nothing is ever
    /// interpolated and a missing bucket is never zero.
    ///
    /// # Errors
    /// [`StoreError::UnknownMetric`], [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn metric_series(
        &self,
        metric: &MetricId,
        range: TimeRange,
        buckets: usize,
        cancel: &CancelToken,
    ) -> Result<Series> {
        let table = self.metric_table_with(cancel)?;
        let indices = table.indices_of(metric);
        let Some(first) = indices.first() else { return Err(StoreError::UnknownMetric(metric.clone())) };
        let unit = table.get(*first).map_or(hypsicare_core::Unit::None, |d| d.unit);
        let mut b = SeriesBuilder::new(range, buckets);
        let gaps = self.gaps_scan(Some(range), cancel)?;
        for g in &gaps.items {
            b.mark_gap(g.from.wall_ms, g.to.wall_ms);
        }
        let skipped = self.for_each_sample(&indices, &range, cancel, |ms, v| b.push(ms, v))?;
        Ok(b.finish(metric.clone(), unit, skipped, gaps.skipped_frames))
    }

    /// Statistics of one metric over `range` (`None` if it has no value there: never zero).
    ///
    /// # Errors
    /// As [`Self::metric_series`].
    pub fn metric_stats(&self, metric: &MetricId, range: TimeRange, cancel: &CancelToken) -> Result<Option<Stats>> {
        let indices = self.metric_table_with(cancel)?.indices_of(metric);
        if indices.is_empty() {
            return Err(StoreError::UnknownMetric(metric.clone()));
        }
        let mut acc = StatsAccumulator::new();
        self.for_each_sample(&indices, &range, cancel, |_, v| acc.push(v))?;
        Ok(acc.finish())
    }

    /// Raw samples of one metric in `range`, in append order, at most `limit` of them.
    ///
    /// # Errors
    /// As [`Self::metric_series`].
    pub fn metric_samples(
        &self,
        metric: &MetricId,
        range: TimeRange,
        limit: usize,
        cancel: &CancelToken,
    ) -> Result<Vec<(Timestamp, Reading<f64>)>> {
        let indices = self.metric_table_with(cancel)?.indices_of(metric);
        if indices.is_empty() {
            return Err(StoreError::UnknownMetric(metric.clone()));
        }
        let mut out = Vec::new();
        let want = KindSet::of(&[RecordKind::Metrics]);
        self.visit(want, Some(&range), cancel, |_, _, frames| {
            for (_, rec) in frames {
                if let Record::Metrics { ts, values } = rec {
                    if !range.contains(ts.wall_ms) {
                        continue;
                    }
                    for (i, v) in values {
                        if indices.contains(&i) {
                            if out.len() >= limit {
                                return false;
                            }
                            out.push((ts, v));
                        }
                    }
                }
            }
            true
        })?;
        Ok(out)
    }

    fn for_each_sample(
        &self,
        indices: &[u32],
        range: &TimeRange,
        cancel: &CancelToken,
        mut f: impl FnMut(i64, &Reading<f64>),
    ) -> Result<u64> {
        let want = KindSet::of(&[RecordKind::Metrics]);
        self.visit(want, Some(range), cancel, |_, _, frames| {
            for (_, rec) in &frames {
                if let Record::Metrics { ts, values } = rec {
                    if !range.contains(ts.wall_ms) {
                        continue;
                    }
                    for (i, v) in values {
                        if indices.contains(i) {
                            f(ts.wall_ms, v);
                        }
                    }
                }
            }
            true
        })
    }

    /// Recorded gaps overlapping `range` (all gaps for `None`).
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn gaps(&self, range: Option<TimeRange>, cancel: &CancelToken) -> Result<Vec<GapInfo>> {
        Ok(self.gaps_scan(range, cancel)?.items)
    }

    /// [`Self::gaps`] plus the number of frames that could not be read (a damaged `Gap` frame is a gap
    /// that is missing from the result).
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn gaps_scan(&self, range: Option<TimeRange>, cancel: &CancelToken) -> Result<Scan<Vec<GapInfo>>> {
        let mut out = Vec::new();
        let want = KindSet::of(&[RecordKind::Gap]);
        let skipped_frames = self.visit(want, range.as_ref(), cancel, |seg, _, frames| {
            for (off, rec) in frames {
                if range.as_ref().is_some_and(|r| !record_in_range(&rec, r)) {
                    continue;
                }
                if let Record::Gap { from, to, reason } = rec {
                    out.push(GapInfo { pos: RecordPos { segment: seg.seq, offset: off }, from, to, reason });
                }
            }
            true
        })?;
        Ok(Scan { items: out, skipped_frames })
    }

    /// All inventory snapshots, oldest first. The record carries no time of its own, so
    /// `approx_wall_ms` is the earliest wall time of any timestamped record in the same index block: a
    /// lower bound, good to within one block (64 KiB of records).
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn inventories(&self, cancel: &CancelToken) -> Result<Vec<StoredInventory>> {
        Ok(self.inventories_scan(cancel)?.items)
    }

    /// [`Self::inventories`] plus the number of frames that could not be read.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn inventories_scan(&self, cancel: &CancelToken) -> Result<Scan<Vec<StoredInventory>>> {
        let mut out = Vec::new();
        let want = KindSet::of(&[RecordKind::Inventory]);
        let skipped_frames = self.visit(want, None, cancel, |seg, block, frames| {
            for (off, rec) in frames {
                if let Record::Inventory(snapshot) = rec {
                    out.push(StoredInventory {
                        pos: RecordPos { segment: seg.seq, offset: off },
                        approx_wall_ms: block.min_ms,
                        snapshot,
                    });
                }
            }
            true
        })?;
        Ok(Scan { items: out, skipped_frames })
    }

    /// Every `SessionStart` record, oldest first.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn session_starts(&self, cancel: &CancelToken) -> Result<Vec<SessionStartInfo>> {
        Ok(self.session_starts_scan(cancel)?.items)
    }

    /// [`Self::session_starts`] plus the number of frames that could not be read.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn session_starts_scan(&self, cancel: &CancelToken) -> Result<Scan<Vec<SessionStartInfo>>> {
        let mut out = Vec::new();
        let want = KindSet::of(&[RecordKind::SessionStart]);
        let skipped_frames = self.visit(want, None, cancel, |seg, _, frames| {
            for (off, rec) in frames {
                if let Record::SessionStart { boot_id, ts, app_version, host, recorder_config, .. } = rec {
                    out.push(SessionStartInfo {
                        pos: RecordPos { segment: seg.seq, offset: off },
                        ts,
                        boot_id,
                        app_version,
                        host,
                        recorder_config,
                    });
                }
            }
            true
        })?;
        Ok(Scan { items: out, skipped_frames })
    }

    /// Test runs in order of first appearance, including runs without a `TestFinished` record.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn tests(&self, cancel: &CancelToken) -> Result<Vec<TestRunInfo>> {
        Ok(self.tests_scan(cancel)?.items)
    }

    /// [`Self::tests`] plus the number of frames that could not be read. A damaged `TestFinished` frame
    /// makes a finished run look unfinished and a damaged `TestMismatch` frame undercounts mismatches;
    /// `skipped_frames` is how a caller knows to say so.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn tests_scan(&self, cancel: &CancelToken) -> Result<Scan<Vec<TestRunInfo>>> {
        let mut runs: Vec<TestRunInfo> = Vec::new();
        let mut by_id: HashMap<TestRunId, usize> = HashMap::new();
        let want = KindSet::of(&[
            RecordKind::TestStarted,
            RecordKind::TestProgress,
            RecordKind::TestMismatch,
            RecordKind::TestFinished,
        ]);
        let skipped_frames = self.visit(want, None, cancel, |seg, _, frames| {
            for (off, rec) in frames {
                let pos = RecordPos { segment: seg.seq, offset: off };
                let run_id = match &rec {
                    Record::TestStarted { run, .. } | Record::TestMismatch { run, .. } => run.clone(),
                    Record::TestProgress(p) => p.run.clone(),
                    Record::TestFinished(r) => r.run.clone(),
                    _ => continue,
                };
                let slot = match by_id.get(&run_id) {
                    Some(i) => *i,
                    None if runs.len() >= MAX_RUNS => continue,
                    None => {
                        runs.push(TestRunInfo {
                            run: run_id.clone(),
                            first_pos: pos,
                            spec: None,
                            started: None,
                            last_progress: None,
                            mismatch_count: 0,
                            mismatches: Vec::new(),
                            result: None,
                        });
                        by_id.insert(run_id, runs.len() - 1);
                        runs.len() - 1
                    }
                };
                let info = &mut runs[slot];
                match rec {
                    Record::TestStarted { spec, ts, .. } => {
                        info.spec = Some(spec);
                        info.started = Some(ts);
                    }
                    Record::TestProgress(p) => info.last_progress = Some(p),
                    Record::TestMismatch { m, .. } => {
                        info.mismatch_count += 1;
                        if info.mismatches.len() < MAX_MISMATCHES_PER_RUN {
                            info.mismatches.push(m);
                        }
                    }
                    Record::TestFinished(r) => info.result = Some(r),
                    _ => {}
                }
            }
            true
        })?;
        Ok(Scan { items: runs, skipped_frames })
    }

    fn validate_cursor(&self, c: RecordPos) -> Result<()> {
        let Some((_, last)) = self.segment_range() else {
            return Err(StoreError::InvalidCursor("session has no data".into()));
        };
        match self.segments.iter().find(|s| s.seq == c.segment) {
            Some(seg) if seg.frame_starts_at(c.offset) => Ok(()),
            Some(_) => Err(StoreError::InvalidCursor(format!("no frame at {c}"))),
            // An older segment removed by retention: the cursor is stale, not forged.
            None if c.segment < last => Ok(()),
            None => Err(StoreError::InvalidCursor(format!("segment {} does not exist", c.segment))),
        }
    }

    /// Queries events with a stable pagination cursor.
    ///
    /// Results come in append order ([`Order::Oldest`]) or reverse ([`Order::Newest`]). A cursor is a
    /// frame position: appending new data, rotating segments or retention of older segments never
    /// changes which events a cursor refers to. A cursor that does not point at a frame is rejected.
    ///
    /// # Errors
    /// [`StoreError::InvalidCursor`], [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn events(&self, q: &EventQuery, cancel: &CancelToken) -> Result<EventPage> {
        let limit = q.limit.clamp(1, MAX_PAGE);
        if let Some(c) = q.cursor {
            self.validate_cursor(c)?;
        }
        let want = KindSet::of(&[RecordKind::Event]);
        let range = q.filter.range;
        let mut events: Vec<StoredEvent> = Vec::new();
        let mut more = false;
        let mut skipped = 0;
        let take = |seg: u32, frames: Vec<(u64, Record)>, events: &mut Vec<StoredEvent>, more: &mut bool| {
            let iter: Box<dyn Iterator<Item = (u64, Record)>> = if q.order == Order::Newest {
                Box::new(frames.into_iter().rev())
            } else {
                Box::new(frames.into_iter())
            };
            for (offset, rec) in iter {
                let pos = RecordPos { segment: seg, offset };
                let past = q.cursor.is_none_or(|c| if q.order == Order::Oldest { pos > c } else { pos < c });
                if !past {
                    continue;
                }
                if let Record::Event(e) = rec
                    && q.filter.matches(&e)
                {
                    if events.len() == limit {
                        *more = true;
                        return false;
                    }
                    events.push(StoredEvent { pos, event: e });
                }
            }
            true
        };
        match q.order {
            Order::Oldest => {
                'outer: for seg in &self.segments {
                    if q.cursor.is_some_and(|c| seg.seq < c.segment) {
                        continue;
                    }
                    for block in &seg.index.blocks {
                        check_cancel(cancel)?;
                        if !block.may_match(range.as_ref(), want)
                            || q.cursor.is_some_and(|c| seg.seq == c.segment && block.end <= c.offset)
                        {
                            continue;
                        }
                        let br = self.read_block(seg, block, want)?;
                        skipped += br.skipped;
                        if !take(seg.seq, br.frames, &mut events, &mut more) {
                            break 'outer;
                        }
                    }
                }
            }
            Order::Newest => {
                'outer: for seg in self.segments.iter().rev() {
                    if q.cursor.is_some_and(|c| seg.seq > c.segment) {
                        continue;
                    }
                    for block in seg.index.blocks.iter().rev() {
                        check_cancel(cancel)?;
                        if !block.may_match(range.as_ref(), want)
                            || q.cursor.is_some_and(|c| seg.seq == c.segment && block.start >= c.offset)
                        {
                            continue;
                        }
                        let br = self.read_block(seg, block, want)?;
                        skipped += br.skipped;
                        if !take(seg.seq, br.frames, &mut events, &mut more) {
                            break 'outer;
                        }
                    }
                }
            }
        }
        let next = if more { events.last().map(|e| e.pos) } else { None };
        Ok(EventPage { events, next, skipped_frames: skipped })
    }

    fn load_unindexed(&self, cancel: &CancelToken) -> Result<Vec<Segment>> {
        let mut fresh = Vec::new();
        for seg in &self.segments {
            check_cancel(cancel)?;
            let entry = layout::SegmentEntry { seq: seg.seq, path: seg.path.clone() };
            fresh.push(
                Segment::load_with(&entry, self.block_bytes, false, cancel)
                    .map_err(|e| StoreError::scan(&seg.path, e))?,
            );
        }
        Ok(fresh)
    }

    /// Re-reads every byte of every segment, ignoring all sidecars and the in-memory index, and returns
    /// the recovery report that a full scan produces. Use it to double-check a session; it reads
    /// everything. This reader's own state is left as it was; see [`Self::reverify`] to adopt the result.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`].
    pub fn verify_full(&self, cancel: &CancelToken) -> Result<RecoveryReport> {
        let probe = Self {
            id: self.id.clone(),
            dir: self.dir.clone(),
            block_bytes: self.block_bytes,
            segments: self.load_unindexed(cancel)?,
            table: OnceLock::new(),
            observed: Mutex::new(BTreeMap::new()),
        };
        let mut report = probe.recovery();
        let live = self.recovery();
        report.missing_sidecars = live.missing_sidecars;
        report.rejected_sidecars = live.rejected_sidecars;
        Ok(report)
    }

    /// Like [`Self::verify_full`], but this reader adopts the result: its index is rebuilt from the data
    /// alone, so [`Self::recovery`], [`Self::info`], [`Self::clean_end`] and every count now describe
    /// what is really in the files, and `unverified_bytes` is zero. Sidecars on disk are not touched.
    ///
    /// # Errors
    /// [`StoreError::Cancelled`], [`StoreError::Io`]; on error the reader is unchanged.
    pub fn reverify(&mut self, cancel: &CancelToken) -> Result<RecoveryReport> {
        let live = self.recovery();
        self.segments = self.load_unindexed(cancel)?;
        self.table = OnceLock::new();
        self.observed_map().clear();
        let mut report = self.recovery();
        report.missing_sidecars = live.missing_sidecars;
        report.rejected_sidecars = live.rejected_sidecars;
        Ok(report)
    }
}

/// Iterator returned by [`SessionReader::records`].
pub struct RecordIter<'a> {
    reader: &'a SessionReader,
    range: Option<TimeRange>,
    kinds: KindSet,
    seg: usize,
    block: usize,
    current: std::vec::IntoIter<StoredRecord>,
    skipped: u64,
}

impl RecordIter<'_> {
    /// Damaged regions and undecodable frames met so far.
    #[must_use]
    pub fn skipped_frames(&self) -> u64 {
        self.skipped
    }
}

impl Iterator for RecordIter<'_> {
    type Item = Result<StoredRecord>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(r) = self.current.next() {
                return Some(Ok(r));
            }
            let seg = self.reader.segments.get(self.seg)?;
            let Some(block) = seg.index.blocks.get(self.block) else {
                self.seg += 1;
                self.block = 0;
                continue;
            };
            self.block += 1;
            if !block.may_match(self.range.as_ref(), self.kinds) {
                continue;
            }
            match self.reader.read_block(seg, block, self.kinds) {
                Ok(br) => {
                    self.skipped += br.skipped;
                    let range = self.range;
                    let seq = seg.seq;
                    let items: Vec<StoredRecord> = br
                        .frames
                        .into_iter()
                        .filter(|(_, rec)| range.as_ref().is_none_or(|r| record_in_range(rec, r)))
                        .map(|(offset, record)| StoredRecord { pos: RecordPos { segment: seq, offset }, record })
                        .collect();
                    self.current = items.into_iter();
                }
                Err(e) => {
                    self.seg = usize::MAX / 2;
                    return Some(Err(e));
                }
            }
        }
    }
}
