//! Descriptive types returned by readers and the store.

use crate::format::RecordKind;
use hypsicare_core::{BootId, EndReason, SessionId, Timestamp};
use serde::{Deserialize, Serialize};

/// What the reader had to do to read a session. All zero means the files were pristine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    /// Trailing bytes that do not form a valid frame (a torn write, or damage reaching the end of a
    /// segment). While a writer is live this may be a frame still being written, not damage.
    pub torn_bytes: u64,
    /// The part of `torn_bytes` that lies in the newest segment (the end of the recording). Older segments
    /// that were rotated away from a torn tail add to `torn_bytes` only.
    #[serde(default)]
    pub newest_segment_torn_bytes: u64,
    /// Damaged regions in the middle of segments that were skipped (valid frames follow them).
    pub corrupt_regions: u64,
    /// Bytes inside those regions.
    pub corrupt_bytes: u64,
    /// Frames whose CRC is fine but whose payload does not decode as a known record shape.
    pub undecodable_frames: u64,
    /// `corrupt_regions + undecodable_frames`: units of data that could not be used.
    pub skipped_frames: u64,
    /// Bytes written after the newest checkpoint in the newest segment. They were not `fdatasync`ed by
    /// the writer: a power cut or kernel crash may lose them (a killed process does not).
    pub unsynced_tail_bytes: u64,
    /// Segments whose header is missing or has the wrong magic (frames are still recovered).
    pub bad_headers: u32,
    /// Segments written by a newer format version; they are listed but not interpreted.
    pub unsupported_segments: u32,
    /// Sidecar indexes that were present but rejected (the segment was scanned instead).
    pub rejected_sidecars: u32,
    /// Segments without a sidecar index (scanned on open).
    pub missing_sidecars: u32,
    /// Records of a kind this build does not know (kept, never interpreted).
    pub unknown_records: u64,
    /// Bytes whose figures come from a sidecar index and were not re-read: the counts above cover them
    /// only as far as the index knew at the time it was written. `0` means everything was scanned.
    /// Damage inside such bytes is reported as soon as the affected block is read (see
    /// [`Self::damaged_blocks_seen`]) or when the session is re-verified (`SessionReader::reverify`).
    pub unverified_bytes: u64,
    /// Index blocks in which a read found damage that the sidecar did not know about. Already included
    /// in `corrupt_regions` and `skipped_frames`.
    pub damaged_blocks_seen: u32,
}

impl RecoveryReport {
    /// `true` if every byte was scanned for this report (no sidecar was relied on).
    #[must_use]
    pub fn is_verified(&self) -> bool {
        self.unverified_bytes == 0
    }

    /// `true` when nothing known was torn, corrupt or undecodable. Check [`Self::is_verified`] too: a
    /// report that leans on sidecars can only vouch for what they and the reads so far have seen.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.torn_bytes == 0
            && self.corrupt_regions == 0
            && self.undecodable_frames == 0
            && self.bad_headers == 0
            && self.unsupported_segments == 0
    }
}

/// How a session ended, as far as the files show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    /// A writer holds the lock right now.
    Active,
    /// The writer wrote `SessionEnd` and nothing but checkpoints after it.
    EndedCleanly(EndReason),
    /// No live writer and no `SessionEnd`. This alone does **not** establish that Linux crashed: the
    /// recorder may have been killed or the disk may have filled.
    Unterminated,
}

/// A session's metadata, cheap to compute (sidecar indexes plus a scan of unindexed tails).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Session id.
    pub id: SessionId,
    /// Boot ids seen in `SessionStart` records and events, in order of first appearance.
    pub boot_ids: Vec<BootId>,
    /// Start (unix ms): the first record's time, else the time encoded in the id.
    pub start_ms: Option<i64>,
    /// Time of the last timestamped record, in append order.
    pub last_record: Option<Timestamp>,
    /// Time of the last metric sample, in append order. `None` if no metrics were ever recorded.
    pub last_sample: Option<Timestamp>,
    /// Reason of a clean end, if the session ended cleanly.
    pub end: Option<EndReason>,
    /// Whether a writer is alive now.
    pub writer_active: bool,
    /// Total bytes on disk (segments, sidecars, markers).
    pub size_bytes: u64,
    /// Number of segment files.
    pub segments: u32,
    /// Pinned sessions are never removed by retention.
    pub pinned: bool,
    /// Records per kind.
    pub record_counts: Vec<(RecordKind, u64)>,
    /// What recovery found.
    pub recovery: RecoveryReport,
}

impl SessionInfo {
    /// Active, cleanly ended or unterminated.
    #[must_use]
    pub fn state(&self) -> SessionState {
        if self.writer_active {
            SessionState::Active
        } else if let Some(r) = self.end {
            SessionState::EndedCleanly(r)
        } else {
            SessionState::Unterminated
        }
    }

    /// Count of one record kind.
    #[must_use]
    pub fn count(&self, kind: RecordKind) -> u64 {
        self.record_counts.iter().find(|(k, _)| *k == kind).map_or(0, |(_, n)| *n)
    }
}

/// Position of a frame: segment sequence number and byte offset. Ordered by append order.
///
/// Doubles as the pagination cursor: it is stable while data is appended, and survives rotation and
/// retention of older segments. Cursors may come from untrusted clients, so they are validated against
/// the session before use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecordPos {
    /// Segment sequence number.
    pub segment: u32,
    /// Offset of the frame within the segment.
    pub offset: u64,
}

impl std::fmt::Display for RecordPos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.segment, self.offset)
    }
}

impl std::str::FromStr for RecordPos {
    type Err = crate::StoreError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || crate::StoreError::InvalidCursor(format!("cannot parse {s:?}"));
        let (a, b) = s.split_once(':').ok_or_else(bad)?;
        Ok(Self { segment: a.parse().map_err(|_| bad())?, offset: b.parse().map_err(|_| bad())? })
    }
}
