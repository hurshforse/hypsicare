//! Crash-consistency: truncation at every byte offset of the last frames and at random offsets, flipped
//! bytes, zero-filled tails, stale sidecars. The reader must recover every intact frame, never panic,
//! and report what it skipped.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, Record, SessionId};
use hypsicare_store::{KindSet, SessionReader, SessionWriter};
use std::path::Path;

struct Fixture {
    _tmp: tempfile::TempDir,
    id: SessionId,
    dir: std::path::PathBuf,
    frames: Vec<FrameInfo>,
    len: u64,
}

fn fixture(records: usize) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let (_store, dir) = make_session(tmp.path(), 1, records);
    assert!(dir.join("seg-000001.idx").exists(), "the writer leaves a sidecar");
    let seg = dir.join("seg-000001.hyc");
    let frames = frames_of(&seg);
    let len = std::fs::metadata(&seg).unwrap().len();
    Fixture { id: sid(1), dir, frames, len, _tmp: tmp }
}

/// Copies the session to a scratch dir with the segment cut to `len` bytes.
fn truncated(f: &Fixture, scratch: &Path, len: u64, keep_sidecar: bool) {
    let _ = std::fs::remove_dir_all(scratch);
    copy_dir(&f.dir, scratch);
    if !keep_sidecar {
        std::fs::remove_file(scratch.join("seg-000001.idx")).unwrap();
    }
    let file = std::fs::OpenOptions::new().write(true).open(scratch.join("seg-000001.hyc")).unwrap();
    file.set_len(len).unwrap();
}

fn check_truncation(f: &Fixture, scratch: &Path, len: u64, keep_sidecar: bool) {
    truncated(f, scratch, len, keep_sidecar);
    let (got, rep) = read_records(scratch, &f.id);
    let expect: Vec<&Record> = f.frames.iter().filter(|fr| fr.end <= len).map(|fr| &fr.record).collect();
    assert_eq!(got.len(), expect.len(), "truncated at {len} (sidecar {keep_sidecar})");
    assert!(got.iter().zip(&expect).all(|(a, b)| a == *b), "records differ at {len}");
    let valid_end = f.frames.iter().filter(|fr| fr.end <= len).map(|fr| fr.end).max().unwrap_or(16);
    // A file shorter than the header is wholly torn.
    let want_torn = if len < 16 { len } else { len - valid_end };
    assert_eq!(rep.torn_bytes, want_torn, "torn bytes at {len} (sidecar {keep_sidecar})");
    assert_eq!(rep.corrupt_regions, 0);
}

#[test]
fn truncating_at_every_byte_of_the_last_frames_recovers_all_intact_frames() {
    let f = fixture(40);
    let scratch = f._tmp.path().join("scratch");
    let first_cut = f.frames[f.frames.len() - 3].offset;
    for len in first_cut..=f.len {
        check_truncation(&f, &scratch, len, true);
        check_truncation(&f, &scratch, len, false);
    }
}

#[test]
fn truncating_inside_header_and_first_frames_is_safe() {
    let f = fixture(10);
    let scratch = f._tmp.path().join("scratch");
    for len in 0..=f.frames[2].end {
        check_truncation(&f, &scratch, len, true);
        check_truncation(&f, &scratch, len, false);
    }
}

#[test]
fn truncating_at_random_offsets_recovers_the_intact_prefix() {
    let f = fixture(200);
    let scratch = f._tmp.path().join("scratch");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..150 {
        let len = rng.below(f.len + 1);
        check_truncation(&f, &scratch, len, rng.below(2) == 0);
    }
}

#[test]
fn flipped_bytes_lose_only_the_damaged_frame() {
    let f = fixture(120);
    let scratch = f._tmp.path().join("scratch");
    let mut rng = Rng(0xDEAD_BEEF_CAFE_F00D);
    for case in 0..160 {
        let keep_sidecar = case % 2 == 0;
        let pos = 16 + rng.below(f.len - 16);
        let bit = rng.below(8) as u8;
        let _ = std::fs::remove_dir_all(&scratch);
        copy_dir(&f.dir, &scratch);
        if !keep_sidecar {
            std::fs::remove_file(scratch.join("seg-000001.idx")).unwrap();
        }
        let seg = scratch.join("seg-000001.hyc");
        let mut data = std::fs::read(&seg).unwrap();
        data[pos as usize] ^= 1 << bit;
        std::fs::write(&seg, &data).unwrap();

        let hit = f.frames.iter().position(|fr| (fr.offset..fr.end).contains(&pos)).expect("pos is inside a frame");
        let expect: Vec<&Record> =
            f.frames.iter().enumerate().filter(|(i, _)| *i != hit).map(|(_, fr)| &fr.record).collect();
        let r = SessionReader::open_dir(f.id.clone(), &scratch).unwrap();
        let got: Vec<Record> = r.records(None, KindSet::ALL).map(|x| x.unwrap().record).collect();
        assert_eq!(got.len(), expect.len(), "flip at {pos} bit {bit} sidecar {keep_sidecar}");
        assert!(got.iter().zip(&expect).all(|(a, b)| a == *b));

        // Reading everything must have revealed the damage, with or without a sidecar.
        let seen = r.recovery();
        assert!(!seen.is_clean(), "damage at {pos} hidden (sidecar {keep_sidecar}): {seen:?}");
        // The full verification never trusts any index and reports the damage precisely.
        let rep = r.verify_full(&CancelToken::new()).unwrap();
        let hit_len = f.frames[hit].end - f.frames[hit].offset;
        if hit + 1 == f.frames.len() {
            assert_eq!((rep.torn_bytes, rep.corrupt_regions), (hit_len, 0), "flip in last frame at {pos}");
        } else {
            assert_eq!((rep.torn_bytes, rep.corrupt_regions, rep.corrupt_bytes), (0, 1, hit_len), "flip at {pos}");
        }
        assert_eq!(rep.skipped_frames, rep.corrupt_regions + rep.undecodable_frames);
        if !keep_sidecar {
            assert_eq!(r.recovery().corrupt_regions + u64::from(r.recovery().torn_bytes > 0), 1);
        }
    }
}

#[test]
fn header_damage_does_not_lose_frames_unless_the_version_is_newer() {
    let f = fixture(20);
    let scratch = f._tmp.path().join("scratch");
    for pos in 0..16_usize {
        let _ = std::fs::remove_dir_all(&scratch);
        copy_dir(&f.dir, &scratch);
        std::fs::remove_file(scratch.join("seg-000001.idx")).unwrap();
        let seg = scratch.join("seg-000001.hyc");
        let mut data = std::fs::read(&seg).unwrap();
        data[pos] ^= 0x80;
        std::fs::write(&seg, &data).unwrap();
        let (got, rep) = read_records(&scratch, &f.id);
        if (8..12).contains(&pos) {
            assert!(got.is_empty());
            assert_eq!(rep.unsupported_segments, 1);
        } else {
            assert_eq!(got.len(), f.frames.len(), "header byte {pos}");
            assert_eq!(rep.bad_headers, u32::from(pos < 8));
        }
    }
}

#[test]
fn zero_filled_tail_is_torn_and_reopen_truncates_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, dir) = make_session(tmp.path(), 2, 30);
    let seg = dir.join("seg-000001.hyc");
    let before = frames_of(&seg).len();
    // Strip the clean end so the session can be reopened, then add a zero-filled tail (power-cut style).
    let frames = frames_of(&seg);
    let cut = frames.iter().rev().find(|fr| matches!(fr.record, Record::SessionEnd { .. })).unwrap().offset;
    let file = std::fs::OpenOptions::new().append(true).open(&seg).unwrap();
    file.set_len(cut).unwrap();
    {
        use std::io::Write;
        let mut file = file;
        file.write_all(&[0_u8; 4096]).unwrap();
    }
    std::fs::remove_file(dir.join("seg-000001.idx")).unwrap();
    let r = store.open_session(&sid(2)).unwrap();
    assert_eq!(r.recovery().torn_bytes, 4096);
    drop(r);

    let w = SessionWriter::open_append(&store, &sid(2), boot('a'), cfg()).unwrap();
    w.finish(EndReason::CleanStop).unwrap();
    let r = store.open_session(&sid(2)).unwrap();
    assert_eq!(r.recovery().torn_bytes, 0);
    assert!(r.recovery().is_clean());
    let gaps = r.gaps(None, &CancelToken::new()).unwrap();
    assert_eq!(gaps.len(), 1);
    assert!(gaps[0].reason.contains("4096"), "{}", gaps[0].reason);
    assert!(before > 10);
}

#[test]
fn reopening_after_truncation_at_random_points_always_yields_a_clean_session() {
    let f = fixture(80);
    let mut rng = Rng(42);
    for i in 0..25 {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_in(tmp.path());
        let target = store.session_dir(&f.id);
        copy_dir(&f.dir, &target);
        // Remove the clean end (it is a *crash* we simulate), then cut at a random point.
        let seg = target.join("seg-000001.hyc");
        let end_at = f.frames.iter().find(|fr| matches!(fr.record, Record::SessionEnd { .. })).unwrap().offset;
        let len = 40 + rng.below(end_at - 40);
        std::fs::OpenOptions::new().write(true).open(&seg).unwrap().set_len(len).unwrap();
        let w = SessionWriter::open_append(&store, &f.id, boot('a'), cfg())
            .unwrap_or_else(|e| panic!("case {i} len {len}: {e}"));
        w.finish(EndReason::Shutdown).unwrap();
        let r = store.open_session(&f.id).unwrap();
        let rep = r.verify_full(&CancelToken::new()).unwrap();
        assert!(rep.is_clean(), "case {i} len {len}: {rep:?}");
        let intact = f.frames.iter().filter(|fr| fr.end <= len).count();
        let got = r.records(None, KindSet::ALL).filter_map(Result::ok).count();
        assert!(got >= intact, "case {i}");
        assert_eq!(r.clean_end(), Some(EndReason::Shutdown));
    }
}

#[test]
fn undecodable_and_unknown_records_are_counted_and_skipped_not_fatal() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(3), cfg()).unwrap();
    w.append(&event(T0, "first")).unwrap();
    let seg = w.dir().join("seg-000001.hyc");
    // A record from a "newer version", a known variant with a broken body, and plain garbage that is
    // nevertheless a CRC-valid frame.
    let future: Record = serde_json::from_str(r#"{"FutureThing":{"x":1}}"#).unwrap();
    assert!(matches!(future, Record::Unknown { .. }));
    w.append(&future).unwrap();
    let mut raw = Vec::new();
    hypsicare_store::format::append_frame(&mut raw, br#"{"Event":{"message":42}}"#).unwrap();
    hypsicare_store::format::append_frame(&mut raw, b"not json at all").unwrap();
    {
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(&seg).unwrap().write_all(&raw).unwrap();
    }
    drop(w);
    // Appending after foreign bytes must not confuse the index: reopen and add one more event.
    let w = SessionWriter::open_append(&store, &sid(3), boot('a'), cfg()).unwrap();
    drop(w);
    let r = store.open_session(&sid(3)).unwrap();
    let rep = r.recovery();
    assert_eq!((rep.undecodable_frames, rep.unknown_records, rep.skipped_frames), (2, 1, 2));
    assert_eq!(rep.torn_bytes, 0);
    let got: Vec<Record> = r.records(None, KindSet::ALL).map(|x| x.unwrap().record).collect();
    assert!(got.contains(&future), "unknown records are kept verbatim");
    assert!(got.iter().any(|x| matches!(x, Record::Event(e) if e.message == "first")));
    let q = hypsicare_store::EventQuery { limit: 10, ..Default::default() };
    assert_eq!(r.events(&q, &CancelToken::new()).unwrap().events.len(), 1);
}
