//! A segment opened for reading: its (validated or rebuilt) index plus block reads.

use crate::format::{self, FrameScanner, HEADER_LEN, HeaderStatus, KindSet, RecordKind, ScanItem};
use crate::index::{Anchor, Block, FrameMeta, SegmentIndex};
use crate::io::open_read;
use crate::layout::{SegmentEntry, sidecar_path};
use hypsicare_core::{CancelToken, Record};
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;

const MAX_SIDECAR_BYTES: u64 = 64 * 1024 * 1024;

/// What became of the segment's sidecar index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidecarState {
    /// Valid; only the data after it was scanned.
    Used,
    /// There is none.
    Absent,
    /// Present but damaged, stale or inconsistent with the data.
    Rejected,
}

#[derive(Debug)]
pub(crate) struct Segment {
    pub seq: u32,
    pub path: PathBuf,
    pub file: File,
    /// File length at the last load/refresh.
    pub len: u64,
    pub header: HeaderStatus,
    pub index: SegmentIndex,
    /// Bytes after the last valid frame.
    pub torn_bytes: u64,
    pub sidecar: SidecarState,
    /// Bytes of the covered region that came from a sidecar and were not re-read (spot-checked only).
    pub trusted_bytes: u64,
}

/// Frames decoded from one block.
pub(crate) struct BlockRead {
    pub frames: Vec<(u64, Record)>,
    /// Damaged regions and undecodable frames met while reading.
    pub skipped: u64,
    /// The block contains a damaged region or torn frame that the index did not know about: damage that
    /// happened after the index was written.
    pub new_damage: bool,
}

fn read_full(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        match file.read_at(&mut buf[n..], offset + n as u64)? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

impl Segment {
    pub(crate) fn load(entry: &SegmentEntry, block_bytes: u64, cancel: &CancelToken) -> io::Result<Self> {
        Self::load_with(entry, block_bytes, true, cancel)
    }

    /// Loads a segment; with `use_sidecar == false` the index is rebuilt from the data alone.
    pub(crate) fn load_with(
        entry: &SegmentEntry,
        block_bytes: u64,
        use_sidecar: bool,
        cancel: &CancelToken,
    ) -> io::Result<Self> {
        let file = open_read(&entry.path)?;
        let len = file.metadata()?.len();
        let mut head = [0_u8; HEADER_LEN as usize];
        let n = read_full(&file, &mut head, 0)?;
        let header = format::check_header(&head[..n]);
        let mut seg = Self {
            seq: entry.seq,
            path: entry.path.clone(),
            file,
            len,
            header,
            index: SegmentIndex::new(entry.seq, block_bytes),
            torn_bytes: 0,
            sidecar: SidecarState::Absent,
            trusted_bytes: 0,
        };
        if matches!(header, HeaderStatus::UnsupportedVersion(_)) {
            return Ok(seg);
        }
        if use_sidecar {
            seg.try_sidecar(block_bytes);
        }
        seg.scan_tail(cancel)?;
        Ok(seg)
    }

    fn try_sidecar(&mut self, block_bytes: u64) {
        let sc = sidecar_path(&self.path);
        let Ok(f) = open_read(&sc) else { return };
        let mut bytes = Vec::new();
        let read = f.take(MAX_SIDECAR_BYTES + 1).read_to_end(&mut bytes);
        let idx = read
            .ok()
            .filter(|_| bytes.len() as u64 <= MAX_SIDECAR_BYTES)
            .and_then(|_| SegmentIndex::from_bytes(&bytes, self.seq, self.len));
        match idx {
            Some(idx) if self.anchor_matches(&idx) => {
                self.trusted_bytes = idx.covered_end - HEADER_LEN;
                self.index = idx;
                self.sidecar = SidecarState::Used;
            }
            _ => {
                self.index = SegmentIndex::new(self.seq, block_bytes);
                self.sidecar = SidecarState::Rejected;
                self.trusted_bytes = 0;
            }
        }
    }

    /// `true` if the intact frame the anchor describes is still in the data.
    fn frame_matches(&self, a: &Anchor, limit: u64) -> bool {
        let end = a.offset + crate::format::FRAME_HEADER_LEN + u64::from(a.len);
        if end > limit {
            return false;
        }
        let mut sc = FrameScanner::new(&self.file, a.offset, end);
        matches!(sc.next(), Some(Ok(ScanItem::Frame(f))) if f.offset == a.offset && f.crc == a.crc && f.end() == end)
    }

    /// The sidecar's summary rests on three frames: the last one, the last state-changing one and the
    /// last metrics one. All must still be in the data, byte for byte (by CRC), or the sidecar is refused
    /// and the segment is scanned. (Damage elsewhere in the covered region cannot be seen without reading
    /// it; that is reported by the read paths and by a full re-verification.)
    fn anchor_matches(&self, idx: &SegmentIndex) -> bool {
        let Some(a) = idx.anchor else { return idx.covered_end == HEADER_LEN };
        a.offset + crate::format::FRAME_HEADER_LEN + u64::from(a.len) == idx.covered_end
            && [Some(a), idx.state_anchor, idx.last_metric_anchor]
                .iter()
                .flatten()
                .all(|x| self.frame_matches(x, idx.covered_end))
    }

    /// Indexes everything from the covered end to the end of the file.
    fn scan_tail(&mut self, cancel: &CancelToken) -> io::Result<()> {
        if self.len < HEADER_LEN {
            self.torn_bytes = self.len;
            return Ok(());
        }
        let from = self.index.covered_end;
        for item in FrameScanner::new(&self.file, from, self.len).with_cancel(cancel) {
            match item? {
                ScanItem::Frame(f) => {
                    let meta = match format::decode_record(&f.payload) {
                        Ok(rec) => FrameMeta::of(&rec),
                        Err(_) => {
                            self.index.undecodable += 1;
                            FrameMeta::undecodable()
                        }
                    };
                    let plen = u32::try_from(f.payload.len()).unwrap_or(u32::MAX);
                    self.index.push_frame(f.offset, plen, f.crc, &meta);
                }
                ScanItem::Corrupt { offset, len } => self.index.push_corrupt(offset, len),
                ScanItem::Torn { .. } => {}
            }
        }
        self.torn_bytes = self.len.saturating_sub(self.index.covered_end);
        Ok(())
    }

    /// Picks up data appended (or truncated) since the last load. Cheap when nothing changed.
    pub(crate) fn refresh(&mut self, cancel: &CancelToken) -> io::Result<()> {
        let new_len = self.file.metadata()?.len();
        if new_len == self.len && self.torn_bytes == 0 {
            return Ok(());
        }
        let shrunk = new_len < self.len;
        self.len = new_len;
        if matches!(self.header, HeaderStatus::UnsupportedVersion(_)) {
            return Ok(());
        }
        if shrunk || !self.anchor_matches(&self.index) {
            self.index = SegmentIndex::new(self.seq, self.index.block_bytes);
            self.trusted_bytes = 0;
        }
        self.scan_tail(cancel)
    }

    /// `true` if the path now names a different file than the one this segment holds open (the writer
    /// deleted and recreated it, as after a crash during rotation).
    pub(crate) fn is_replaced(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (self.file.metadata(), std::fs::symlink_metadata(&self.path)) {
            (Ok(a), Ok(b)) => a.dev() != b.dev() || a.ino() != b.ino(),
            _ => false,
        }
    }

    /// `true` if the index knows of damage in `[block.start, block.end)`.
    fn damage_known(&self, block: &Block) -> bool {
        let i = &self.index;
        usize::try_from(i.corrupt_regions).map_or(true, |n| n > i.corrupt.len())
            || i.corrupt.iter().any(|s| s.offset >= block.start && s.offset < block.end)
    }

    /// Decodes the frames of one block, skipping kinds not in `want` without parsing them.
    pub(crate) fn read_block(&self, block: &Block, want: KindSet) -> io::Result<BlockRead> {
        let end = block.end.min(self.len);
        let mut out = BlockRead { frames: Vec::new(), skipped: 0, new_damage: false };
        let mut damaged = false;
        for item in FrameScanner::new(&self.file, block.start, end) {
            match item? {
                ScanItem::Frame(f) => {
                    let kind = RecordKind::sniff(&f.payload);
                    if kind != RecordKind::Unknown && !want.contains(kind) {
                        continue;
                    }
                    match format::decode_record(&f.payload) {
                        Ok(rec) if want.contains(RecordKind::of(&rec)) => out.frames.push((f.offset, rec)),
                        Ok(_) => {}
                        Err(_) => out.skipped += 1,
                    }
                }
                ScanItem::Corrupt { .. } | ScanItem::Torn { .. } => {
                    out.skipped += 1;
                    damaged = true;
                }
            }
        }
        out.new_damage = damaged && !self.damage_known(block);
        Ok(out)
    }

    /// `true` if an intact frame starts exactly at `offset`.
    pub(crate) fn frame_starts_at(&self, offset: u64) -> bool {
        if offset < HEADER_LEN || offset >= self.index.covered_end {
            return false;
        }
        let mut sc = FrameScanner::new(&self.file, offset, self.index.covered_end);
        matches!(sc.next(), Some(Ok(ScanItem::Frame(f))) if f.offset == offset)
    }

    /// Offset after the last valid frame.
    pub(crate) fn valid_end(&self) -> u64 {
        self.index.covered_end.min(self.len).max(if self.len >= HEADER_LEN { HEADER_LEN } else { self.len })
    }
}
