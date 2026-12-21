//! Per-segment sidecar index: a rebuildable summary that lets range queries skip most of a segment.
//!
//! The index is a *hint*. It is validated against the segment before use (length, its own CRC, and the
//! frames its summary rests on: the last frame, the last state-changing frame and the last metrics
//! frame) and is never trusted over the data: a missing, stale or damaged sidecar just means the segment
//! is scanned. What a sidecar cannot vouch for is damage *inside* the covered region (bit rot after it was
//! written); that is found when blocks are read, folded into the reader's recovery report, and can be
//! forced with a full re-verification (see `SessionReader::reverify`). Readers never write sidecars; only the writer does.

use crate::format::{HEADER_LEN, KIND_COUNT, KindSet, RecordKind};
use hypsicare_core::{EndReason, Record, Timestamp};
use serde::{Deserialize, Serialize};

/// Sidecar magic.
pub(crate) const INDEX_MAGIC: [u8; 8] = *b"HYPSIDX1";
/// Sidecar schema version.
pub(crate) const INDEX_VERSION: u32 = 2;
/// Default span of a block in bytes.
pub(crate) const DEFAULT_BLOCK_BYTES: u64 = 64 * 1024;
const MAX_CORRUPT_SPANS: usize = 256;
const MAX_BOOTS: usize = 64;

/// What a record does to the "is the session open or ended" state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum StateEffect {
    None,
    Open,
    Ended(EndReason),
}

/// Session state at the end of a segment, given everything in it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) enum TailState {
    /// No record in the segment changed the state.
    Unchanged,
    /// The last state-changing record was ordinary data.
    Open,
    /// The last state-changing record was `SessionEnd`.
    Ended(EndReason),
}

/// Everything the index needs to know about one frame.
#[derive(Debug, Clone)]
pub(crate) struct FrameMeta {
    pub kind: RecordKind,
    /// Time of the record for "last record" purposes.
    pub ts: Option<Timestamp>,
    /// Wall-time span covered, for block skipping.
    pub span: Option<(i64, i64)>,
    pub boot: Option<String>,
    pub checkpoint_seq: Option<u64>,
    pub effect: StateEffect,
}

fn ordered(a: i64, b: i64) -> (i64, i64) {
    if a <= b { (a, b) } else { (b, a) }
}

/// Wall-time span a record covers: a point for most, `from..to` for a gap, `started..ended` for a
/// finished test. `None` for records without a time (metric table, inventory, unknown).
pub(crate) fn record_span(record: &Record) -> Option<(i64, i64)> {
    match record {
        Record::Gap { from, to, .. } => Some(ordered(from.wall_ms, to.wall_ms)),
        Record::TestFinished(r) => Some(ordered(r.started.wall_ms, r.ended.wall_ms)),
        other => other.timestamp().map(|t| (t.wall_ms, t.wall_ms)),
    }
}

/// `true` if `record` overlaps `range` (`[start, end)`).
pub(crate) fn record_in_range(record: &Record, range: &hypsicare_core::TimeRange) -> bool {
    record_span(record).is_some_and(|(lo, hi)| lo < range.end_ms && hi >= range.start_ms)
}

impl FrameMeta {
    /// Meta for a frame whose payload could not be decoded: counted as `Unknown`.
    pub(crate) fn undecodable() -> Self {
        Self {
            kind: RecordKind::Unknown,
            ts: None,
            span: None,
            boot: None,
            checkpoint_seq: None,
            effect: StateEffect::None,
        }
    }

    pub(crate) fn of(record: &Record) -> Self {
        let kind = RecordKind::of(record);
        let mut ts = record.timestamp();
        let span = record_span(record);
        let mut boot = None;
        let mut checkpoint_seq = None;
        let mut effect = StateEffect::Open;
        match record {
            Record::Gap { to, .. } => {
                ts = Some(*to);
                effect = StateEffect::None;
            }
            Record::SessionStart { boot_id, .. } => boot = Some(boot_id.0.clone()),
            Record::Event(e) => boot = e.boot_id.as_ref().map(|b| b.0.clone()),
            Record::Checkpoint { seq, .. } => {
                checkpoint_seq = Some(*seq);
                effect = StateEffect::None;
            }
            Record::SessionEnd { reason, .. } => effect = StateEffect::Ended(*reason),
            Record::MetricTable { .. } | Record::Unknown { .. } => effect = StateEffect::None,
            _ => {}
        }
        Self { kind, ts, span, boot, checkpoint_seq, effect }
    }
}

/// A run of frames, the unit of skipping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Block {
    /// Offset of the first frame.
    pub start: u64,
    /// Offset one past the last frame.
    pub end: u64,
    /// Smallest wall time of any timestamped record in the block.
    pub min_ms: Option<i64>,
    /// Largest wall time.
    pub max_ms: Option<i64>,
    /// Bit set of [`RecordKind`]s present.
    pub kinds: u32,
    /// Number of frames.
    pub frames: u32,
}

impl Block {
    /// Could this block hold a record in `range` of the kinds in `want`?
    pub(crate) fn may_match(&self, range: Option<&hypsicare_core::TimeRange>, want: KindSet) -> bool {
        if !KindSet::from_bits(self.kinds).intersects(want) {
            return false;
        }
        match (range, self.min_ms, self.max_ms) {
            (Some(r), Some(lo), Some(hi)) => hi >= r.start_ms && lo < r.end_ms,
            _ => true,
        }
    }
}

/// The last frame the index covers, used to check that the data still matches.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Anchor {
    pub offset: u64,
    pub len: u32,
    pub crc: u32,
}

/// The newest checkpoint seen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct CheckpointMark {
    /// Offset one past the checkpoint frame (everything before it was `fdatasync`ed).
    pub end_offset: u64,
    pub seq: u64,
    pub ts: Timestamp,
}

/// A damaged byte range inside the covered part of a segment.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct Span {
    pub offset: u64,
    pub len: u64,
}

/// The summary of one segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SegmentIndex {
    pub version: u32,
    pub seq: u32,
    pub block_bytes: u64,
    /// Offset one past the last indexed frame (initially [`HEADER_LEN`]).
    pub covered_end: u64,
    pub anchor: Option<Anchor>,
    pub frames: u64,
    pub kind_counts: [u64; KIND_COUNT],
    pub blocks: Vec<Block>,
    pub first_ts: Option<Timestamp>,
    pub last_ts: Option<Timestamp>,
    pub last_metric_ts: Option<Timestamp>,
    /// The last frame that changed the session state (`SessionEnd` or ordinary data). Verified against
    /// the data whenever the sidecar is used, so the termination verdict never rests on the hint alone.
    pub state_anchor: Option<Anchor>,
    /// The last `Metrics` frame (verified like `state_anchor`; it backs "last sample time").
    pub last_metric_anchor: Option<Anchor>,
    pub boots: Vec<String>,
    pub state: TailState,
    pub last_checkpoint: Option<CheckpointMark>,
    pub corrupt: Vec<Span>,
    pub corrupt_regions: u64,
    pub corrupt_bytes: u64,
    pub undecodable: u64,
}

impl SegmentIndex {
    pub(crate) fn new(seq: u32, block_bytes: u64) -> Self {
        Self {
            version: INDEX_VERSION,
            seq,
            block_bytes: block_bytes.max(1024),
            covered_end: HEADER_LEN,
            anchor: None,
            frames: 0,
            kind_counts: [0; KIND_COUNT],
            blocks: Vec::new(),
            first_ts: None,
            last_ts: None,
            last_metric_ts: None,
            state_anchor: None,
            last_metric_anchor: None,
            boots: Vec::new(),
            state: TailState::Unchanged,
            last_checkpoint: None,
            corrupt: Vec::new(),
            corrupt_regions: 0,
            corrupt_bytes: 0,
            undecodable: 0,
        }
    }

    /// Records one intact frame that starts at `offset` (>= `covered_end`).
    pub(crate) fn push_frame(&mut self, offset: u64, payload_len: u32, crc: u32, meta: &FrameMeta) {
        let end = offset + crate::format::FRAME_HEADER_LEN + u64::from(payload_len);
        let need_new = self.blocks.last().is_none_or(|b| b.end - b.start >= self.block_bytes);
        if need_new {
            self.blocks.push(Block { start: offset, end, min_ms: None, max_ms: None, kinds: 0, frames: 0 });
        }
        if let Some(b) = self.blocks.last_mut() {
            b.end = end;
            b.kinds |= KindSet::bit(meta.kind);
            b.frames = b.frames.saturating_add(1);
            if let Some((lo, hi)) = meta.span {
                b.min_ms = Some(b.min_ms.map_or(lo, |m| m.min(lo)));
                b.max_ms = Some(b.max_ms.map_or(hi, |m| m.max(hi)));
            }
        }
        self.covered_end = end;
        let here = Anchor { offset, len: payload_len, crc };
        self.anchor = Some(here);
        self.frames += 1;
        self.kind_counts[meta.kind.idx()] += 1;
        if let Some(ts) = meta.ts {
            self.first_ts.get_or_insert(ts);
            self.last_ts = Some(ts);
            if meta.kind == RecordKind::Metrics {
                self.last_metric_ts = Some(ts);
            }
        }
        if meta.kind == RecordKind::Metrics {
            self.last_metric_anchor = Some(here);
        }
        if meta.effect != StateEffect::None {
            self.state_anchor = Some(here);
        }
        if let Some(b) = &meta.boot
            && !self.boots.contains(b)
            && self.boots.len() < MAX_BOOTS
        {
            self.boots.push(b.clone());
        }
        if let (Some(seq), Some(ts)) = (meta.checkpoint_seq, meta.ts) {
            self.last_checkpoint = Some(CheckpointMark { end_offset: end, seq, ts });
        }
        match meta.effect {
            StateEffect::None => {}
            StateEffect::Open => self.state = TailState::Open,
            StateEffect::Ended(r) => self.state = TailState::Ended(r),
        }
    }

    pub(crate) fn push_corrupt(&mut self, offset: u64, len: u64) {
        self.corrupt_regions += 1;
        self.corrupt_bytes += len;
        if self.corrupt.len() < MAX_CORRUPT_SPANS {
            self.corrupt.push(Span { offset, len });
        }
    }

    pub(crate) fn count(&self, kind: RecordKind) -> u64 {
        self.kind_counts[kind.idx()]
    }

    /// Serialises as `magic | crc32c(body) | body`.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let body = serde_json::to_vec(self).unwrap_or_default();
        let mut out = Vec::with_capacity(body.len() + 12);
        out.extend_from_slice(&INDEX_MAGIC);
        out.extend_from_slice(&crc32c::crc32c(&body).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    /// Parses and structurally validates a sidecar for segment `seq` of `file_len` bytes. The data is
    /// *not* consulted here; the caller still verifies the anchor against the segment.
    pub(crate) fn from_bytes(bytes: &[u8], seq: u32, file_len: u64) -> Option<Self> {
        let rest = bytes.strip_prefix(&INDEX_MAGIC)?;
        let (crc, body) = rest.split_at_checked(4)?;
        if u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]]) != crc32c::crc32c(body) {
            return None;
        }
        let idx: Self = serde_json::from_slice(body).ok()?;
        if idx.version != INDEX_VERSION || idx.seq != seq || idx.covered_end < HEADER_LEN || idx.covered_end > file_len
        {
            return None;
        }
        let mut prev_end = HEADER_LEN;
        for b in &idx.blocks {
            if b.start < prev_end || b.end <= b.start || b.end > idx.covered_end {
                return None;
            }
            prev_end = b.end;
        }
        let in_range = |a: &Anchor| {
            a.offset >= HEADER_LEN && a.offset + crate::format::FRAME_HEADER_LEN + u64::from(a.len) <= idx.covered_end
        };
        if !idx.anchor.iter().chain(&idx.state_anchor).chain(&idx.last_metric_anchor).all(in_range) {
            return None;
        }
        let anchored = idx.anchor.is_some();
        if anchored == idx.blocks.is_empty() || (anchored != (idx.frames > 0)) {
            return None;
        }
        Some(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::Reading;

    fn metrics_meta(ms: i64) -> FrameMeta {
        FrameMeta::of(&Record::Metrics { ts: Timestamp::new(ms, 0), values: vec![(0, Reading::Value(1.0))] })
    }

    #[test]
    fn blocks_split_by_size_and_track_time_span() {
        let mut idx = SegmentIndex::new(1, 1024);
        let mut off = HEADER_LEN;
        for i in 0..100 {
            idx.push_frame(off, 100, 7, &metrics_meta(1000 + i64::from(i)));
            off += 108;
        }
        assert!(idx.blocks.len() >= 8);
        assert_eq!(idx.covered_end, off);
        assert_eq!(idx.blocks.first().unwrap().min_ms, Some(1000));
        assert_eq!(idx.blocks.last().unwrap().max_ms, Some(1099));
        assert_eq!(idx.last_metric_ts, Some(Timestamp::new(1099, 0)));
        let b = &idx.blocks[0];
        assert!(b.may_match(Some(&hypsicare_core::TimeRange::new(1000, 1001)), KindSet::of(&[RecordKind::Metrics])));
        assert!(!b.may_match(Some(&hypsicare_core::TimeRange::new(5000, 6000)), KindSet::of(&[RecordKind::Metrics])));
        assert!(!b.may_match(None, KindSet::of(&[RecordKind::Event])));
    }

    #[test]
    fn sidecar_round_trip_and_rejection() {
        let mut idx = SegmentIndex::new(3, 4096);
        idx.push_frame(HEADER_LEN, 50, 9, &metrics_meta(5));
        let bytes = idx.to_bytes();
        let end = idx.covered_end;
        assert_eq!(SegmentIndex::from_bytes(&bytes, 3, end), Some(idx));
        assert!(SegmentIndex::from_bytes(&bytes, 4, end).is_none(), "wrong sequence");
        assert!(SegmentIndex::from_bytes(&bytes, 3, end - 1).is_none(), "file shorter than covered");
        let mut bad = bytes.clone();
        let n = bad.len();
        bad[n - 5] ^= 0x20;
        assert!(SegmentIndex::from_bytes(&bad, 3, end).is_none(), "crc");
        assert!(SegmentIndex::from_bytes(&bytes[..bytes.len() / 2], 3, end).is_none());
        assert!(SegmentIndex::from_bytes(b"", 3, end).is_none());
    }

    #[test]
    fn state_machine_follows_end_and_reopen() {
        let mut idx = SegmentIndex::new(1, 4096);
        let ts = Timestamp::new(1, 1);
        idx.push_frame(16, 10, 1, &FrameMeta::of(&Record::SessionEnd { ts, reason: EndReason::CleanStop }));
        assert_eq!(idx.state, TailState::Ended(EndReason::CleanStop));
        idx.push_frame(34, 10, 1, &FrameMeta::of(&Record::Checkpoint { ts, seq: 1 }));
        assert_eq!(idx.state, TailState::Ended(EndReason::CleanStop));
        assert_eq!(idx.last_checkpoint.unwrap().seq, 1);
        idx.push_frame(52, 10, 1, &metrics_meta(2));
        assert_eq!(idx.state, TailState::Open);
    }
}
