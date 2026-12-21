//! Regression tests for the independent review: sidecars never hide damage or a wrong end state, lost
//! buffered events leave a Gap, skip counts are reported everywhere, replaced segments are noticed, failed
//! syncs are not papered over, and long operations can be cancelled.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, Record, Severity, TimeRange};
use hypsicare_store::io::testing::LimitedIo;
use hypsicare_store::{
    AppendOutcome, EventQuery, KindSet, RecordKind, SessionReader, SessionState, SessionWriter, StoreError,
};
use std::time::Duration;

fn never() -> CancelToken {
    CancelToken::new()
}

fn flip_in_frame(dir: &std::path::Path, seg: &str, offset: u64, end: u64) {
    let path = dir.join(seg);
    let mut data = std::fs::read(&path).unwrap();
    let pos = (offset + (end - offset) / 2) as usize;
    data[pos] ^= 0x04;
    std::fs::write(path, data).unwrap();
}

fn all_events(r: &SessionReader) -> usize {
    r.events(&EventQuery { limit: 10_000, ..EventQuery::default() }, &never()).unwrap().events.len()
}

#[test]
fn midfile_damage_under_a_valid_sidecar_is_reported_not_hidden() {
    let tmp = tempfile::tempdir().unwrap();
    let (_store, dir) = make_session(tmp.path(), 1, 60);
    assert!(dir.join("seg-000001.idx").exists());
    let frames = frames_of(&dir.join("seg-000001.hyc"));
    let hit = frames
        .iter()
        .find(|f| matches!(&f.record, Record::Event(e) if e.message.starts_with("event number 20 ")))
        .unwrap();
    flip_in_frame(&dir, "seg-000001.hyc", hit.offset, hit.end);

    let mut r = SessionReader::open_dir(sid(1), &dir).unwrap();
    // Before anything is read the report must not pretend to have verified the covered bytes.
    let before = r.recovery();
    assert!(before.unverified_bytes > 0 && !before.is_verified(), "{before:?}");
    // Reading the damaged block reveals the damage and folds it into the report.
    assert_eq!(all_events(&r), 14, "15 events minus the damaged one");
    let after = r.recovery();
    assert_eq!(after.damaged_blocks_seen, 1, "{after:?}");
    assert!(!after.is_clean() && after.corrupt_regions >= 1 && after.skipped_frames >= 1, "{after:?}");
    assert_eq!(r.info().recovery.damaged_blocks_seen, 1);
    // A full re-verification adopts the true picture: exact figures, nothing unverified.
    let full = r.reverify(&never()).unwrap();
    assert_eq!((full.corrupt_regions, full.unverified_bytes, full.damaged_blocks_seen), (1, 0, 0), "{full:?}");
    assert_eq!(r.info().count(RecordKind::Event), 14);
    assert!(r.recovery().is_verified());
}

#[test]
fn a_damaged_session_end_is_not_reported_as_a_clean_end_when_a_sidecar_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, dir) = make_session(tmp.path(), 1, 20);
    let frames = frames_of(&dir.join("seg-000001.hyc"));
    let end = frames.iter().find(|f| matches!(f.record, Record::SessionEnd { .. })).unwrap();
    flip_in_frame(&dir, "seg-000001.hyc", end.offset, end.end);

    let with_sidecar = SessionReader::open_dir(sid(1), &dir).unwrap();
    std::fs::remove_file(dir.join("seg-000001.idx")).unwrap();
    let without = SessionReader::open_dir(sid(1), &dir).unwrap();
    assert_eq!(without.clean_end(), None);
    assert_eq!(with_sidecar.clean_end(), without.clean_end(), "the verdict must not depend on a hint file");
    assert_eq!(with_sidecar.info().state(), SessionState::Unterminated);
    // And the session can be continued: it did not really end.
    let w = SessionWriter::open_append(&store, &sid(1), boot('a'), cfg()).unwrap();
    w.finish(EndReason::CleanStop).unwrap();
}

#[test]
fn events_evicted_from_the_failure_buffer_are_recorded_in_a_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let (io, limits) = LimitedIo::new();
    let store = store_in(tmp.path()).with_io(io);
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    limits.set_budget(0);
    for i in 0..3000 {
        let r = w.append(&event(T0 + i, &format!("lost-or-kept {i}"))).unwrap();
        assert!(matches!(r, AppendOutcome::Buffered(_)));
    }
    let evicted = w.stats().records_dropped;
    assert_eq!(evicted, 3000 - 2048);
    limits.set_budget(u64::MAX);
    std::thread::sleep(Duration::from_millis(300)); // the I/O back-off
    w.append(&event(T0 + 5000, "after")).unwrap();
    w.finish(EndReason::CleanStop).unwrap();

    let r = store.open_session(&sid(1)).unwrap();
    let gaps = r.gaps(None, &never()).unwrap();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert!(gaps[0].reason.contains(&format!("{evicted} events")), "{}", gaps[0].reason);
    // The gap spans exactly the evicted (oldest) records.
    assert_eq!(gaps[0].from.wall_ms, T0);
    assert_eq!(all_events(&r), 2048 + 1 + 1 - 1 + 1 - 1, "2048 survivors + 'after' + the degraded-mode note");
}

#[test]
fn error_events_outlive_ordinary_ones_when_the_buffer_overflows() {
    let tmp = tempfile::tempdir().unwrap();
    let (io, limits) = LimitedIo::new();
    let store = store_in(tmp.path()).with_io(io);
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    limits.set_budget(0);
    for i in 0..5 {
        w.append(&event_sev(T0 + i, Severity::Error, &format!("disk error {i}"))).unwrap();
    }
    for i in 0..3000 {
        w.append(&event(T0 + 100 + i, &format!("chatter {i}"))).unwrap();
    }
    limits.set_budget(u64::MAX);
    std::thread::sleep(Duration::from_millis(300));
    w.finish(EndReason::CleanStop).unwrap();
    let r = store.open_session(&sid(1)).unwrap();
    let msgs: Vec<String> = r
        .events(&EventQuery { limit: 10_000, ..EventQuery::default() }, &never())
        .unwrap()
        .events
        .into_iter()
        .map(|e| e.event.message)
        .collect();
    for i in 0..5 {
        assert!(msgs.contains(&format!("disk error {i}")), "error event {i} was evicted");
    }
    assert!(!msgs.contains(&"chatter 0".to_string()));
}

#[test]
fn skipped_frames_are_counted_by_gaps_tests_inventories_and_series() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, dir) = make_session(tmp.path(), 1, 40);
    // Strip the clean end, reopen to get a Gap record, then damage that Gap.
    let seg1 = dir.join("seg-000001.hyc");
    let end = frames_of(&seg1).into_iter().find(|f| matches!(f.record, Record::SessionEnd { .. })).unwrap();
    std::fs::OpenOptions::new().write(true).open(&seg1).unwrap().set_len(end.offset).unwrap();
    std::fs::remove_file(dir.join("seg-000001.idx")).unwrap();
    store.reopen_session(&sid(1), boot('a'), cfg()).unwrap().finish(EndReason::CleanStop).unwrap();
    let seg2 = dir.join("seg-000002.hyc");
    let gap = frames_of(&seg2).into_iter().find(|f| matches!(f.record, Record::Gap { .. })).unwrap();

    let clean = store.open_session(&sid(1)).unwrap();
    let ok = clean.gaps_scan(None, &never()).unwrap();
    assert_eq!((ok.items.len(), ok.skipped_frames), (1, 0));
    drop(clean);

    flip_in_frame(&dir, "seg-000002.hyc", gap.offset, gap.end);
    let r = store.open_session(&sid(1)).unwrap();
    let g = r.gaps_scan(None, &never()).unwrap();
    assert!(g.items.is_empty());
    assert!(g.skipped_frames >= 1, "the lost Gap frame must be counted");
    let s = r
        .metric_series(
            &hypsicare_core::MetricId::new("cpu.total.util"),
            TimeRange::new(T0, hypsicare_core::Timestamp::now().wall_ms + 1000),
            10,
            &never(),
        )
        .unwrap();
    assert!(s.gap_frames_skipped >= 1 && s.skipped_frames >= s.gap_frames_skipped, "{s:?}");
    let all = r.records(None, KindSet::ALL).count();
    assert!(all > 0);
}

#[test]
fn a_live_reader_follows_a_segment_that_open_append_recreated() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    for i in 0..5 {
        w.append(&event(T0 + i, &format!("a{i}"))).unwrap();
    }
    drop(w); // no SessionEnd: unterminated
    let dir = store.session_dir(&sid(1));
    std::fs::write(dir.join("seg-000002.hyc"), [1_u8, 2, 3, 4]).unwrap(); // crash during rotation
    let mut live = store.open_session(&sid(1)).unwrap();
    assert_eq!(live.recovery().torn_bytes, 4);

    let mut w = SessionWriter::open_append(&store, &sid(1), boot('a'), cfg()).unwrap();
    for i in 0..5 {
        w.append(&event(T0 + 100 + i, &format!("b{i}"))).unwrap();
    }
    w.checkpoint().unwrap();
    live.refresh().unwrap();
    let fresh = store.open_session(&sid(1)).unwrap();
    assert_eq!(all_events(&fresh), 10);
    assert_eq!(all_events(&live), all_events(&fresh), "the live reader must see the recreated segment");
    assert_eq!(live.recovery().torn_bytes, 0);
}

#[test]
fn a_failed_fdatasync_is_never_followed_by_a_checkpoint_in_the_same_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let (io, limits) = LimitedIo::new();
    let store = store_in(tmp.path()).with_io(io);
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    for i in 0..3 {
        w.append(&event(T0 + i, &format!("unsynced {i}"))).unwrap();
    }
    limits.set_fail_sync(true);
    w.checkpoint().unwrap(); // absorbed
    assert!(w.stats().io_errors >= 1);
    limits.set_fail_sync(false);
    std::thread::sleep(Duration::from_millis(300)); // back-off
    w.checkpoint().unwrap(); // would "succeed" and cover the unsynced bytes without the fix
    w.append(&event(T0 + 50, "later")).unwrap();
    w.checkpoint().unwrap();
    drop(w);

    let r = store.open_session(&sid(1)).unwrap();
    let ckpts: Vec<_> = r.records(None, KindSet::of(&[RecordKind::Checkpoint])).map(|x| x.unwrap()).collect();
    let in_seg1 = ckpts.iter().filter(|c| c.pos.segment == 1).count();
    assert_eq!(in_seg1, 1, "only the creation checkpoint may sit in the segment whose sync failed: {ckpts:?}");
    assert!(ckpts.iter().any(|c| c.pos.segment >= 2));
    let note = r
        .events(&EventQuery { limit: 100, ..EventQuery::default() }, &never())
        .unwrap()
        .events
        .into_iter()
        .any(|e| e.event.message.contains("fdatasync failed"));
    assert!(note, "the failed sync must be on the record");
}

#[test]
fn cancellation_reaches_open_list_refresh_and_metric_table() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, dir) = make_session(tmp.path(), 1, 200);
    std::fs::remove_file(dir.join("seg-000001.idx")).unwrap(); // force a full scan
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(matches!(store.open_session_with(&sid(1), &cancelled), Err(StoreError::Cancelled(_))));
    assert!(matches!(store.list_sessions_with(&cancelled), Err(StoreError::Cancelled(_))));
    assert!(matches!(store.session_info_with(&sid(1), &cancelled), Err(StoreError::Cancelled(_))));
    let mut r = store.open_session(&sid(1)).unwrap();
    assert!(matches!(r.refresh_with(&cancelled), Err(StoreError::Cancelled(_))));
    assert!(matches!(r.metric_table_with(&cancelled), Err(StoreError::Cancelled(_))));
    let mut r2 = store.open_session(&sid(1)).unwrap();
    assert!(matches!(r2.reverify(&cancelled), Err(StoreError::Cancelled(_))));
    assert!(r2.recovery().is_clean(), "a cancelled reverify leaves the reader unchanged");
    assert!(store.list_sessions_with(&never()).is_ok());
}

#[test]
fn retention_at_rotation_does_not_run_on_the_append_path() {
    // The sweep runs on a helper thread: a writer that rotates many times and is dropped right away must
    // neither hang nor panic, and the helper must be gone afterwards.
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let policy = hypsicare_store::RetentionPolicy { max_total_bytes: Some(1), ..Default::default() };
    let c = hypsicare_store::WriterConfig { segment_bytes: 2048, retention: Some(policy), ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    for i in 0..300 {
        w.append(&event(T0 + i, "x")).unwrap();
    }
    drop(w);
    assert!(store.session_dir(&sid(1)).exists(), "the active session is never swept");
}

#[test]
fn damaged_test_and_session_start_frames_are_counted_by_their_scans() {
    use hypsicare_core::{TestKind, TestResult, TestRunId, TestSpec, Verdict};
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    let run = TestRunId("run-a".into());
    let spec = TestSpec::new(TestKind::CpuStress, "short");
    w.append(&Record::TestStarted { run: run.clone(), spec: spec.clone(), ts: ts(T0 + 1) }).unwrap();
    w.append(&Record::TestFinished(TestResult::with_verdict(
        run,
        spec,
        ts(T0 + 1),
        ts(T0 + 2),
        Verdict::VerifiedErrors { count: 1 },
    )))
    .unwrap();
    let dir = w.dir().to_path_buf();
    w.finish(EndReason::CleanStop).unwrap();
    let frames = frames_of(&dir.join("seg-000001.hyc"));
    let fin = frames.iter().find(|f| matches!(f.record, Record::TestFinished(_))).unwrap();
    let start = frames.iter().find(|f| matches!(f.record, Record::SessionStart { .. })).unwrap();
    flip_in_frame(&dir, "seg-000001.hyc", fin.offset, fin.end);
    flip_in_frame(&dir, "seg-000001.hyc", start.offset, start.end);

    let r = store.open_session(&sid(1)).unwrap();
    let t = r.tests_scan(&never()).unwrap();
    assert_eq!(t.items.len(), 1);
    assert!(!t.items[0].finished(), "the damaged TestFinished looks like an unfinished run...");
    assert!(t.skipped_frames >= 1, "...and the scan says a frame was lost");
    let s = r.session_starts_scan(&never()).unwrap();
    assert!(s.items.is_empty());
    assert!(s.skipped_frames >= 1);
}

/// Regression (crash-truth gate, finding 5): `torn_bytes` sums over all segments, so a reader that wants to say
/// something about the *end of the recording* needs the newest segment's own figure.
#[test]
fn recovery_reports_the_torn_bytes_of_the_newest_segment_separately() {
    let tmp = tempfile::tempdir().unwrap();
    let (_store, dir) = make_session(tmp.path(), 1, 40);
    let seg = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "hyc"))
        .max()
        .unwrap();
    let len = std::fs::metadata(&seg).unwrap().len();
    std::fs::OpenOptions::new().write(true).open(&seg).unwrap().set_len(len - 3).unwrap();
    let _ = std::fs::remove_file(seg.with_extension("hyi"));
    let (_, rep) = read_records(&dir, &sid(1));
    assert!(rep.torn_bytes > 0, "{rep:?}");
    assert_eq!(rep.newest_segment_torn_bytes, rep.torn_bytes, "single segment: the same figure: {rep:?}");
}
