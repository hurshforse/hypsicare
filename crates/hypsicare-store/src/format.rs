//! The on-disk segment format and its recovering frame scanner.
//!
//! ```text
//! segment  = header frame*
//! header   = "HYPSSEG1" | version u32 LE (=1) | flags u32 LE (bit 0 = JSON payloads)      16 bytes
//! frame    = len u32 LE | crc32c(payload) u32 LE | payload                                 8 + len bytes
//! payload  = one `hypsicare_core::Record` encoded as compact JSON (self-describing, forward compatible)
//! ```
//!
//! Frame rules that make recovery unambiguous:
//!
//! * `len` is `1 ..= MAX_PAYLOAD_LEN` (< 2^24, so the fourth length byte is always `0`). A zero length
//!   (zero-filled tail after a power cut) is never a frame.
//! * Compact JSON never contains a raw `0x00` byte (control characters are escaped), so a valid frame
//!   header can never appear *inside* another frame's payload. After damage, the scanner can therefore
//!   resynchronise on the next offset whose length and CRC validate without being fooled by content.
//!
//! [`FrameScanner`] reports three outcomes, counted separately by the readers: intact frames, `Corrupt`
//! regions (damage followed by more valid frames) and a `Torn` tail (nothing valid until the end).

use crate::error::StoreError;
use hypsicare_core::{CancelReason, CancelToken, Record};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

/// Segment magic.
pub const MAGIC: [u8; 8] = *b"HYPSSEG1";
/// Format version written by this crate.
pub const FORMAT_VERSION: u32 = 1;
/// Header flag: payloads are JSON.
pub const FLAG_JSON: u32 = 1;
/// Size of the segment header.
pub const HEADER_LEN: u64 = 16;
/// Size of a frame header (`len` + `crc`).
pub const FRAME_HEADER_LEN: u64 = 8;
/// Largest accepted payload (16 MiB - 1). Bounds allocation when a length field is damaged.
pub const MAX_PAYLOAD_LEN: u32 = (1 << 24) - 1;

/// Result of inspecting a segment header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderStatus {
    /// Magic and version are as expected.
    Valid {
        /// Format version.
        version: u32,
        /// Flag bits.
        flags: u32,
    },
    /// Fewer than [`HEADER_LEN`] bytes (a segment created just before a crash).
    TooShort,
    /// The magic does not match (frames are still scanned; they validate themselves).
    BadMagic,
    /// A newer format version: the segment is reported but not interpreted.
    UnsupportedVersion(u32),
}

/// The 16-byte header this crate writes.
#[must_use]
pub fn segment_header() -> [u8; 16] {
    let mut h = [0_u8; 16];
    h[..8].copy_from_slice(&MAGIC);
    h[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&FLAG_JSON.to_le_bytes());
    h
}

/// Classifies the first bytes of a segment file.
#[must_use]
pub fn check_header(bytes: &[u8]) -> HeaderStatus {
    if bytes.len() < HEADER_LEN as usize {
        return HeaderStatus::TooShort;
    }
    if bytes[..8] != MAGIC {
        return HeaderStatus::BadMagic;
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let flags = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    if version > FORMAT_VERSION {
        HeaderStatus::UnsupportedVersion(version)
    } else {
        HeaderStatus::Valid { version, flags }
    }
}

/// Appends `len | crc | payload` to `out`.
///
/// # Errors
/// [`StoreError::RecordTooLarge`] if the payload is empty or larger than [`MAX_PAYLOAD_LEN`]; nothing is
/// appended in that case.
pub fn append_frame(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), StoreError> {
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|l| (1..=MAX_PAYLOAD_LEN).contains(l))
        .ok_or(StoreError::RecordTooLarge { size: payload.len(), max: MAX_PAYLOAD_LEN as usize })?;
    out.reserve(payload.len() + FRAME_HEADER_LEN as usize);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc32c::crc32c(payload).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Encodes a record into a frame payload (compact JSON).
///
/// # Errors
/// [`StoreError::Encode`] if serialization fails (for example a malformed id) and
/// [`StoreError::RecordTooLarge`] if the result exceeds the frame limit. Nothing is written either way.
pub fn encode_record(record: &Record) -> Result<Vec<u8>, StoreError> {
    let payload = serde_json::to_vec(record).map_err(|e| StoreError::Encode(e.to_string()))?;
    if payload.len() > MAX_PAYLOAD_LEN as usize {
        return Err(StoreError::RecordTooLarge { size: payload.len(), max: MAX_PAYLOAD_LEN as usize });
    }
    Ok(payload)
}

/// Decodes a frame payload.
///
/// # Errors
/// The JSON error if the payload is not a decodable record.
pub fn decode_record(payload: &[u8]) -> Result<Record, serde_json::Error> {
    serde_json::from_slice(payload)
}

/// Coarse record category, readable from a payload without decoding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub enum RecordKind {
    /// [`Record::SessionStart`].
    SessionStart,
    /// [`Record::Metrics`].
    Metrics,
    /// [`Record::MetricTable`].
    MetricTable,
    /// [`Record::Event`].
    Event,
    /// [`Record::Inventory`].
    Inventory,
    /// [`Record::TestStarted`].
    TestStarted,
    /// [`Record::TestProgress`].
    TestProgress,
    /// [`Record::TestMismatch`].
    TestMismatch,
    /// [`Record::TestFinished`].
    TestFinished,
    /// [`Record::ServiceChange`].
    ServiceChange,
    /// [`Record::Checkpoint`].
    Checkpoint,
    /// [`Record::Gap`].
    Gap,
    /// [`Record::SessionEnd`].
    SessionEnd,
    /// A record this build does not know, or an undecodable payload.
    Unknown,
}

/// Number of [`RecordKind`] variants.
pub(crate) const KIND_COUNT: usize = 14;

const KIND_NAMES: [(&str, RecordKind); 13] = [
    ("SessionStart", RecordKind::SessionStart),
    ("Metrics", RecordKind::Metrics),
    ("MetricTable", RecordKind::MetricTable),
    ("Event", RecordKind::Event),
    ("Inventory", RecordKind::Inventory),
    ("TestStarted", RecordKind::TestStarted),
    ("TestProgress", RecordKind::TestProgress),
    ("TestMismatch", RecordKind::TestMismatch),
    ("TestFinished", RecordKind::TestFinished),
    ("ServiceChange", RecordKind::ServiceChange),
    ("Checkpoint", RecordKind::Checkpoint),
    ("Gap", RecordKind::Gap),
    ("SessionEnd", RecordKind::SessionEnd),
];

impl RecordKind {
    /// Position of the kind, usable as an array index.
    #[must_use]
    pub(crate) fn idx(self) -> usize {
        self as usize
    }

    /// Kind of a decoded record.
    #[must_use]
    pub fn of(record: &Record) -> Self {
        match record {
            Record::SessionStart { .. } => Self::SessionStart,
            Record::Metrics { .. } => Self::Metrics,
            Record::MetricTable { .. } => Self::MetricTable,
            Record::Event(_) => Self::Event,
            Record::Inventory(_) => Self::Inventory,
            Record::TestStarted { .. } => Self::TestStarted,
            Record::TestProgress(_) => Self::TestProgress,
            Record::TestMismatch { .. } => Self::TestMismatch,
            Record::TestFinished(_) => Self::TestFinished,
            Record::ServiceChange { .. } => Self::ServiceChange,
            Record::Checkpoint { .. } => Self::Checkpoint,
            Record::Gap { .. } => Self::Gap,
            Record::SessionEnd { .. } => Self::SessionEnd,
            Record::Unknown { .. } => Self::Unknown,
        }
    }

    /// Reads the kind from the externally-tagged JSON object's first key without decoding.
    #[must_use]
    pub fn sniff(payload: &[u8]) -> Self {
        let Some(rest) = payload.strip_prefix(b"{\"") else { return Self::Unknown };
        let Some(end) = rest.iter().take(24).position(|&b| b == b'"') else { return Self::Unknown };
        let tag = &rest[..end];
        KIND_NAMES.iter().find(|(n, _)| n.as_bytes() == tag).map_or(Self::Unknown, |(_, k)| *k)
    }
}

/// A set of [`RecordKind`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KindSet(u32);

impl KindSet {
    /// The empty set.
    pub const NONE: Self = Self(0);
    /// Every kind.
    pub const ALL: Self = Self((1 << KIND_COUNT) - 1);

    /// A set holding exactly `kinds`.
    #[must_use]
    pub fn of(kinds: &[RecordKind]) -> Self {
        Self(kinds.iter().fold(0, |m, k| m | (1 << k.idx())))
    }

    /// `true` if `kind` is in the set.
    #[must_use]
    pub fn contains(self, kind: RecordKind) -> bool {
        self.0 & (1 << kind.idx()) != 0
    }

    /// `true` if the sets share a kind.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub(crate) fn bit(kind: RecordKind) -> u32 {
        1 << kind.idx()
    }

    pub(crate) fn from_bits(bits: u32) -> Self {
        Self(bits & Self::ALL.0)
    }
}

/// Random-access byte source for the scanner (files and in-memory buffers).
pub trait ReadAt {
    /// Reads up to `buf.len()` bytes at `offset`; `Ok(0)` means end of data.
    ///
    /// # Errors
    /// Any I/O error of the underlying source.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
}

impl ReadAt for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        FileExt::read_at(self, buf, offset)
    }
}

impl ReadAt for [u8] {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let Ok(start) = usize::try_from(offset) else { return Ok(0) };
        if start >= self.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.len() - start);
        buf[..n].copy_from_slice(&self[start..start + n]);
        Ok(n)
    }
}

impl ReadAt for Vec<u8> {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.as_slice().read_at(buf, offset)
    }
}

/// One intact frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Offset of the frame header within the segment.
    pub offset: u64,
    /// The stored CRC (valid).
    pub crc: u32,
    /// The payload.
    pub payload: Vec<u8>,
}

impl Frame {
    /// Total size on disk.
    #[must_use]
    pub fn frame_len(&self) -> u64 {
        FRAME_HEADER_LEN + self.payload.len() as u64
    }

    /// Offset one past the frame.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset + self.frame_len()
    }
}

/// What [`FrameScanner`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanItem {
    /// An intact frame.
    Frame(Frame),
    /// Damaged bytes followed by more valid frames; the damage is skipped.
    Corrupt {
        /// Start of the damage.
        offset: u64,
        /// Number of bytes skipped.
        len: u64,
    },
    /// Trailing bytes that never became a valid frame (a torn write or damage up to the end).
    Torn {
        /// Start of the tail.
        offset: u64,
        /// Number of bytes.
        len: u64,
    },
}

const WINDOW: usize = 128 * 1024;

/// Iterates the frames of `[start, end)` of a source, recovering from damage.
///
/// If the source turns out shorter than `end` (a concurrent truncation), scanning simply stops there.
pub struct FrameScanner<'a, R: ReadAt + ?Sized> {
    src: &'a R,
    pos: u64,
    end: u64,
    win: Vec<u8>,
    win_start: u64,
    pending: Option<Frame>,
    failed: bool,
    cancel: Option<CancelToken>,
}

/// The error a cancelled [`FrameScanner`] yields (wrapped in an [`io::Error`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanCancelled(pub CancelReason);

impl std::fmt::Display for ScanCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "scan cancelled ({:?})", self.0)
    }
}

impl std::error::Error for ScanCancelled {}

/// The cancellation reason if `e` is the error of a cancelled scan.
#[must_use]
pub fn scan_cancelled(e: &io::Error) -> Option<CancelReason> {
    e.get_ref().and_then(|i| i.downcast_ref::<ScanCancelled>()).map(|c| c.0)
}

/// Resync polls the token every this many candidate offsets.
const POLL_EVERY: u64 = 4096;

impl<'a, R: ReadAt + ?Sized> FrameScanner<'a, R> {
    /// Scans `[start, end)`; `start` must be a frame boundary (normally [`HEADER_LEN`]).
    #[must_use]
    pub fn new(src: &'a R, start: u64, end: u64) -> Self {
        Self { src, pos: start, end, win: Vec::new(), win_start: 0, pending: None, failed: false, cancel: None }
    }

    /// Makes the scan cancellable: once `cancel` fires, the next step yields an error for which
    /// [`scan_cancelled`] returns the reason. Polled at least every few thousand bytes, also while
    /// resynchronising over garbage.
    #[must_use]
    pub fn with_cancel(mut self, cancel: &CancelToken) -> Self {
        self.cancel = Some(cancel.clone());
        self
    }

    fn poll(&self) -> io::Result<()> {
        match &self.cancel {
            Some(c) => c.check().map_err(|e| io::Error::other(ScanCancelled(e.0))),
            None => Ok(()),
        }
    }

    /// Bytes `[off, off + n)` if they lie inside the scan range and the source has them.
    fn slice(&mut self, off: u64, n: usize) -> io::Result<Option<&[u8]>> {
        let Some(stop) = off.checked_add(n as u64) else { return Ok(None) };
        if stop > self.end {
            return Ok(None);
        }
        let win_end = self.win_start + self.win.len() as u64;
        if off < self.win_start || stop > win_end {
            self.fill(off, n)?;
            if stop > self.end {
                return Ok(None);
            }
        }
        let rel = (off - self.win_start) as usize;
        Ok(self.win.get(rel..rel + n))
    }

    fn fill(&mut self, off: u64, n: usize) -> io::Result<()> {
        let want = usize::try_from(self.end - off).unwrap_or(usize::MAX).min(n.max(WINDOW));
        self.win.clear();
        self.win.resize(want, 0);
        let mut filled = 0;
        while filled < want {
            match self.src.read_at(&mut self.win[filled..], off + filled as u64) {
                Ok(0) => break,
                Ok(k) => filled += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.win.clear();
                    return Err(e);
                }
            }
        }
        self.win.truncate(filled);
        self.win_start = off;
        if filled < want {
            // The source is shorter than the snapshot said: treat the end as where the data stops.
            self.end = off + filled as u64;
        }
        Ok(())
    }

    fn frame_at(&mut self, off: u64, require_json: bool) -> io::Result<Option<Frame>> {
        let Some(h) = self.slice(off, FRAME_HEADER_LEN as usize)? else { return Ok(None) };
        let len = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        let crc = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
        if len == 0 || len > MAX_PAYLOAD_LEN {
            return Ok(None);
        }
        // Cheap rejections first: the payload must fit before `end`, and (when resynchronising) start with
        // `{`. Only then is the whole payload fetched, so scanning garbage never reads huge windows.
        let Some(stop) = (off + FRAME_HEADER_LEN).checked_add(u64::from(len)) else { return Ok(None) };
        if stop > self.end {
            return Ok(None);
        }
        if require_json {
            let Some(first) = self.slice(off + FRAME_HEADER_LEN, 1)? else { return Ok(None) };
            if first[0] != b'{' {
                return Ok(None);
            }
        }
        let Some(p) = self.slice(off + FRAME_HEADER_LEN, len as usize)? else { return Ok(None) };
        if crc32c::crc32c(p) != crc {
            return Ok(None);
        }
        Ok(Some(Frame { offset: off, crc, payload: p.to_vec() }))
    }

    fn find_next(&mut self, from: u64) -> io::Result<Option<Frame>> {
        let mut q = from;
        let mut n = 0_u64;
        while q + FRAME_HEADER_LEN <= self.end {
            if n.is_multiple_of(POLL_EVERY) {
                self.poll()?;
            }
            n += 1;
            if let Some(f) = self.frame_at(q, true)? {
                return Ok(Some(f));
            }
            q += 1;
        }
        Ok(None)
    }

    fn step(&mut self) -> io::Result<Option<ScanItem>> {
        self.poll()?;
        if let Some(f) = self.pending.take() {
            self.pos = f.end();
            return Ok(Some(ScanItem::Frame(f)));
        }
        if self.pos >= self.end {
            return Ok(None);
        }
        if let Some(f) = self.frame_at(self.pos, false)? {
            self.pos = f.end();
            return Ok(Some(ScanItem::Frame(f)));
        }
        let bad = self.pos;
        match self.find_next(bad + 1)? {
            Some(f) => {
                let len = f.offset - bad;
                self.pending = Some(f);
                Ok(Some(ScanItem::Corrupt { offset: bad, len }))
            }
            None => {
                self.pos = self.end;
                Ok(Some(ScanItem::Torn { offset: bad, len: self.end - bad }))
            }
        }
    }
}

impl<R: ReadAt + ?Sized> Iterator for FrameScanner<'_, R> {
    type Item = io::Result<ScanItem>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        match self.step() {
            Ok(item) => item.map(Ok),
            Err(e) => {
                self.failed = true;
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn build(payloads: &[&[u8]]) -> (Vec<u8>, Vec<u64>) {
        let mut v = segment_header().to_vec();
        let mut offs = Vec::new();
        for p in payloads {
            offs.push(v.len() as u64);
            append_frame(&mut v, p).unwrap();
        }
        (v, offs)
    }

    fn frames(data: &[u8]) -> (Vec<Vec<u8>>, u64, u64) {
        let (mut f, mut corrupt, mut torn) = (Vec::new(), 0, 0);
        for item in FrameScanner::new(data, HEADER_LEN, data.len() as u64) {
            match item.unwrap() {
                ScanItem::Frame(fr) => f.push(fr.payload),
                ScanItem::Corrupt { len, .. } => corrupt += len,
                ScanItem::Torn { len, .. } => torn += len,
            }
        }
        (f, corrupt, torn)
    }

    #[test]
    fn header_checks() {
        assert!(matches!(check_header(&segment_header()), HeaderStatus::Valid { version: 1, flags: 1 }));
        assert_eq!(check_header(&[0; 3]), HeaderStatus::TooShort);
        assert_eq!(check_header(&[0; 16]), HeaderStatus::BadMagic);
        let mut h = segment_header();
        h[8] = 9;
        assert_eq!(check_header(&h), HeaderStatus::UnsupportedVersion(9));
    }

    #[test]
    fn intact_frames_round_trip() {
        let (d, _) = build(&[b"{\"a\":1}", b"{\"b\":2}", b"{}"]);
        let (f, c, t) = frames(&d);
        assert_eq!(f.len(), 3);
        assert_eq!((c, t), (0, 0));
    }

    #[test]
    fn zero_filled_tail_is_torn_not_frames() {
        let (mut d, _) = build(&[b"{\"a\":1}"]);
        d.extend(std::iter::repeat_n(0_u8, 4096));
        let (f, c, t) = frames(&d);
        assert_eq!((f.len(), c, t), (1, 0, 4096));
    }

    #[test]
    fn huge_length_field_does_not_allocate_or_loop() {
        let (mut d, _) = build(&[b"{\"a\":1}"]);
        d.extend_from_slice(&u32::MAX.to_le_bytes());
        d.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let (f, _, t) = frames(&d);
        assert_eq!(f.len(), 1);
        assert_eq!(t, 10);
    }

    #[test]
    fn flipped_length_resyncs_to_next_frame() {
        let (mut d, offs) = build(&[b"{\"a\":1}", b"{\"b\":2}", b"{\"c\":3}"]);
        d[offs[1] as usize] ^= 0x01;
        let (f, corrupt, torn) = frames(&d);
        assert_eq!(f, vec![b"{\"a\":1}".to_vec(), b"{\"c\":3}".to_vec()]);
        assert_eq!(corrupt, offs[2] - offs[1]);
        assert_eq!(torn, 0);
    }

    #[test]
    fn damage_in_last_frame_is_torn_tail() {
        let (mut d, offs) = build(&[b"{\"a\":1}", b"{\"b\":2}"]);
        let last = d.len() - 1;
        d[last] ^= 0xff;
        let (f, corrupt, torn) = frames(&d);
        assert_eq!(f.len(), 1);
        assert_eq!(corrupt, 0);
        assert_eq!(torn, d.len() as u64 - offs[1]);
    }

    #[test]
    fn oversize_and_empty_payloads_are_refused() {
        let mut out = Vec::new();
        assert!(append_frame(&mut out, b"").is_err());
        assert!(append_frame(&mut out, &vec![b'{'; MAX_PAYLOAD_LEN as usize + 1]).is_err());
        assert!(out.is_empty());
    }

    #[test]
    fn sniff_matches_serialization() {
        let r = Record::Checkpoint { ts: hypsicare_core::Timestamp::new(1, 2), seq: 3 };
        let p = encode_record(&r).unwrap();
        assert_eq!(RecordKind::sniff(&p), RecordKind::Checkpoint);
        assert_eq!(RecordKind::sniff(b"{\"Nope\":1}"), RecordKind::Unknown);
        assert_eq!(RecordKind::sniff(b"garbage"), RecordKind::Unknown);
        assert!(KindSet::of(&[RecordKind::Gap]).contains(RecordKind::Gap));
        assert!(!KindSet::of(&[RecordKind::Gap]).contains(RecordKind::Event));
    }

    /// Counts the bytes handed out by `read_at`.
    struct Counting<'a> {
        data: &'a [u8],
        read: std::cell::Cell<u64>,
    }

    impl ReadAt for Counting<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            let n = self.data.read_at(buf, offset)?;
            self.read.set(self.read.get() + n as u64);
            Ok(n)
        }
    }

    fn garbage(n: usize) -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        (0..n)
            .map(|_| {
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn resync_over_garbage_reads_linearly_not_a_payload_window_per_candidate() {
        let mut d = segment_header().to_vec();
        d.extend(garbage(512 * 1024));
        let junk_end = d.len();
        let payload = [b'{'; 100];
        while d.len() < 12 * 1024 * 1024 {
            append_frame(&mut d, &payload).unwrap();
        }
        let src = Counting { data: &d, read: std::cell::Cell::new(0) };
        let (mut frames, mut corrupt) = (0, 0);
        for item in FrameScanner::new(&src, HEADER_LEN, d.len() as u64) {
            match item.unwrap() {
                ScanItem::Frame(_) => frames += 1,
                ScanItem::Corrupt { len, .. } => corrupt += len,
                ScanItem::Torn { .. } => panic!("valid frames follow the garbage"),
            }
        }
        assert!(frames > 100_000);
        assert!(corrupt as usize <= junk_end, "damage is bounded by the garbage");
        // Before the fix every candidate offset with a plausible length fetched up to 16 MiB.
        assert!(src.read.get() < 4 * d.len() as u64, "read {} bytes for {} byte segment", src.read.get(), d.len());
    }

    #[test]
    fn a_cancelled_scan_stops_even_inside_garbage() {
        let mut d = segment_header().to_vec();
        d.extend(garbage(256 * 1024));
        let token = CancelToken::new();
        token.cancel();
        let mut sc = FrameScanner::new(&d, HEADER_LEN, d.len() as u64).with_cancel(&token);
        let err = sc.next().unwrap().unwrap_err();
        assert!(scan_cancelled(&err).is_some());
        assert!(sc.next().is_none(), "a failed scan stays finished");
        // Cancelled midway through resync, not only between frames.
        let t2 = CancelToken::with_timeout(std::time::Duration::from_millis(0));
        std::thread::sleep(std::time::Duration::from_millis(2));
        let mut sc = FrameScanner::new(&d, HEADER_LEN, d.len() as u64).with_cancel(&t2);
        assert!(scan_cancelled(&sc.next().unwrap().unwrap_err()).is_some());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn scanner_never_panics_and_only_returns_valid_frames(garbage in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let mut d = segment_header().to_vec();
            d.extend_from_slice(&garbage);
            for item in FrameScanner::new(&d, HEADER_LEN, d.len() as u64) {
                if let ScanItem::Frame(f) = item.unwrap() {
                    prop_assert_eq!(crc32c::crc32c(&f.payload), f.crc);
                }
            }
        }

        #[test]
        fn intact_frames_before_damage_survive(
            payloads in proptest::collection::vec("[a-z]{1,40}", 1..12),
            flip_at in any::<prop::sample::Index>(),
            bit in 0_u8..8,
        ) {
            let bodies: Vec<Vec<u8>> = payloads.iter().map(|p| format!("{{\"{p}\":0}}").into_bytes()).collect();
            let refs: Vec<&[u8]> = bodies.iter().map(Vec::as_slice).collect();
            let (mut d, offs) = build(&refs);
            let at = HEADER_LEN as usize + flip_at.index(d.len() - HEADER_LEN as usize);
            d[at] ^= 1 << bit;
            let (got, _, _) = frames(&d);
            // Exactly the frames that do not contain the flipped byte are recovered, in order.
            let expect: Vec<Vec<u8>> = bodies.iter().enumerate()
                .filter(|(i, b)| {
                    let s = offs[*i] as usize;
                    let e = s + 8 + b.len();
                    !(s..e).contains(&at)
                })
                .map(|(_, b)| b.clone())
                .collect();
            prop_assert_eq!(got, expect);
        }
    }
}
