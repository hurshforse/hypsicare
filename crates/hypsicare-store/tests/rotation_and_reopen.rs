//! Rotation, metric-table re-emission, sidecars, reopen-for-append, locking and overhead counters.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, MetricId, Record, TimeRange};
use hypsicare_store::{
    AppendOutcome, KindSet, RecordKind, SessionReader, SessionState, SessionWriter, StoreError, WriterConfig,
};
use std::time::Duration;

fn small_cfg() -> WriterConfig {
    WriterConfig { segment_bytes: 6 * 1024, index_block_bytes: 1024, ..cfg() }
}

#[test]
fn rotation_reemits_the_whole_metric_table_at_every_segment_start() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small_cfg()).unwrap();
    for (i, name) in ["cpu.total.util", "mem.used", "gpu.0.temp"].iter().enumerate() {
        assert_eq!(w.append(&table(i as u32, name)).unwrap(), AppendOutcome::Written);
    }
    // Identical re-definition is a no-op; a conflicting one is refused without side effects.
    assert_eq!(w.append(&table(1, "mem.used")).unwrap(), AppendOutcome::Redundant);
    assert!(matches!(w.append(&table(1, "other")), Err(StoreError::MetricConflict { index: 1 })));
    for i in 0..400 {
        w.append(&metrics(T0 + i * 10, &[(0, i as f64), (1, 2.0 * i as f64), (2, 40.0)])).unwrap();
        if i % 5 == 0 {
            w.append(&event(T0 + i * 10, &format!("e{i}"))).unwrap();
        }
    }
    // A table defined late (after rotations) shows up in every later segment too.
    assert_eq!(w.append(&table(3, "net.eth0.rx_bps")).unwrap(), AppendOutcome::Written);
    w.append(&metrics(T0 + 5000, &[(3, 1.0)])).unwrap();
    let paths = w.segment_paths().unwrap();
    let stats = w.finish(EndReason::CleanStop).unwrap().stats;
    assert!(paths.len() >= 5, "expected several segments, got {}", paths.len());
    assert_eq!(u64::from(stats.segment_seq), paths.len() as u64);
    assert!(stats.rotations >= 4);

    for (n, p) in paths.iter().enumerate() {
        let frames = frames_of(p);
        let tables: Vec<u32> = frames
            .iter()
            .take_while(|f| matches!(f.record, Record::MetricTable { .. }))
            .map(|f| match &f.record {
                Record::MetricTable { index, .. } => *index,
                _ => unreachable!(),
            })
            .collect();
        if n > 0 {
            assert!(tables.starts_with(&[0, 1, 2]), "segment {n} starts with {tables:?}");
        }
        if n + 1 == paths.len() {
            let all: Vec<u32> = frames
                .iter()
                .filter_map(|f| match &f.record {
                    Record::MetricTable { index, .. } => Some(*index),
                    _ => None,
                })
                .collect();
            assert_eq!(all, vec![0, 1, 2, 3], "the late definition is in the segment it was made in");
        }
        if n + 1 < paths.len() {
            assert!(p.with_extension("idx").exists(), "sealed segment {n} has a sidecar");
        }
    }
    let r = store.open_session(&sid(1)).unwrap();
    assert_eq!(r.metric_table().len(), 4);
    assert_eq!(r.info().count(RecordKind::Metrics), 401);
    assert_eq!(r.info().count(RecordKind::Event), 80);
    assert!(r.recovery().is_clean());
    // Series across all segments.
    let s = r.metric_series(&MetricId::new("mem.used"), TimeRange::new(T0, T0 + 4000), 4, &CancelToken::new()).unwrap();
    assert_eq!(s.samples, 400);
    assert!(s.buckets.iter().all(|b| b.stats.is_some_and(|x| x.n == 100)));
}

#[test]
fn rotation_never_splits_a_frame_and_keeps_records_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small_cfg()).unwrap();
    for i in 0..300 {
        w.append(&event(T0 + i, &format!("{i:04} {}", "x".repeat((i % 50) as usize * 7)))).unwrap();
    }
    w.finish(EndReason::CleanStop).unwrap();
    let r = store.open_session(&sid(1)).unwrap();
    let msgs: Vec<String> = r
        .records(None, KindSet::of(&[RecordKind::Event]))
        .map(|x| match x.unwrap().record {
            Record::Event(e) => e.message,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(msgs.len(), 300);
    assert!(msgs.iter().enumerate().all(|(i, m)| m.starts_with(&format!("{i:04} "))));
    assert!(r.verify_full(&CancelToken::new()).unwrap().is_clean());
}

#[test]
fn time_range_iteration_matches_a_naive_filter() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small_cfg()).unwrap();
    w.append(&table(0, "m")).unwrap();
    // Wall clock steps backwards mid-session: blocks must not be assumed time-ordered.
    let times: Vec<i64> = (0..300).map(|i| if i < 150 { T0 + i * 10 } else { T0 + 500 + (i - 150) * 10 }).collect();
    for t in &times {
        w.append(&metrics(*t, &[(0, 1.0)])).unwrap();
    }
    w.finish(EndReason::CleanStop).unwrap();
    let r = store.open_session(&sid(1)).unwrap();
    for (lo, hi) in
        [(T0, T0 + 100), (T0 + 400, T0 + 700), (T0 + 1499, T0 + 5000), (T0 + 9000, T0 + 9100), (T0 + 10, T0 + 11)]
    {
        let range = TimeRange::new(lo, hi);
        let want = times.iter().filter(|t| range.contains(**t)).count();
        let got = r.records(Some(range), KindSet::of(&[RecordKind::Metrics])).filter(Result::is_ok).count();
        assert_eq!(got, want, "range {lo}..{hi}");
    }
    // Records without a time are only returned when no range is given.
    let with_range = r
        .records(Some(TimeRange::new(T0, T0 + 99_999)), KindSet::ALL)
        .filter_map(Result::ok)
        .any(|x| matches!(x.record, Record::MetricTable { .. }));
    assert!(!with_range);
}

#[test]
fn reopen_continues_in_a_new_segment_with_tables_gap_and_new_boot() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small_cfg()).unwrap();
    w.append(&table(0, "cpu.total.util")).unwrap();
    w.append(&metrics(T0 + 100, &[(0, 5.0)])).unwrap();
    w.append(&event(T0 + 200, "before")).unwrap();
    drop(w); // no SessionEnd: unterminated

    let r = store.open_session(&sid(1)).unwrap();
    assert_eq!(r.info().state(), SessionState::Unterminated);
    drop(r);
    let mut w = SessionWriter::open_append(&store, &sid(1), boot('b'), small_cfg()).unwrap();
    // The table was restored: metrics can be appended without redefining it.
    w.append(&metrics(T0 + 300, &[(0, 7.0)])).unwrap();
    assert!(matches!(w.append(&table(0, "different")), Err(StoreError::MetricConflict { .. })));
    w.finish(EndReason::Shutdown).unwrap();

    let r = store.open_session(&sid(1)).unwrap();
    let info = r.info();
    assert_eq!(info.boot_ids, vec![boot('a'), boot('b')]);
    assert_eq!(info.state(), SessionState::EndedCleanly(EndReason::Shutdown));
    assert_eq!(info.segments, 2);
    let starts = r.session_starts(&CancelToken::new()).unwrap();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1].boot_id, boot('b'));
    assert_eq!(starts[1].host, host());
    let gaps = r.gaps(None, &CancelToken::new()).unwrap();
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].from, ts(T0 + 200), "gap starts at the last record before the stop");
    let s =
        r.metric_stats(&MetricId::new("cpu.total.util"), TimeRange::new(T0, T0 + 1000), &CancelToken::new()).unwrap();
    assert_eq!(s.map(|s| (s.n, s.min, s.max)), Some((2, 5.0, 7.0)));
    let second = frames_of(&store.session_dir(&sid(1)).join("seg-000002.hyc"));
    assert!(matches!(second[0].record, Record::MetricTable { index: 0, .. }), "table re-emitted first");
}

#[test]
fn reopen_refuses_ended_sessions_unless_asked_and_one_writer_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    assert!(matches!(SessionWriter::open_append(&store, &sid(1), boot('a'), cfg()), Err(StoreError::AlreadyLocked(_))));
    // Readers and listings are not blocked by the live writer and see it as active.
    let list = store.list_sessions().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].state(), SessionState::Active);
    w.finish(EndReason::CleanStop).unwrap();
    assert!(matches!(SessionWriter::open_append(&store, &sid(1), boot('a'), cfg()), Err(StoreError::SessionEnded(_))));
    let w =
        SessionWriter::open_append(&store, &sid(1), boot('a'), WriterConfig { reopen_ended: true, ..cfg() }).unwrap();
    drop(w);
    assert!(matches!(store.open_session(&sid(9)), Err(StoreError::NotFound(_))));
    assert!(matches!(SessionWriter::open_append(&store, &sid(9), boot('a'), cfg()), Err(StoreError::NotFound(_))));
    assert!(
        matches!(SessionWriter::create(&store, new_session(1), cfg()), Err(StoreError::Io { .. })),
        "existing id is not overwritten"
    );
}

#[test]
fn stats_report_overhead_and_checkpoints_are_the_durability_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    assert!(w.stats().write_latency_p50.is_none(), "nothing measured yet is not zero");
    w.append(&table(0, "m")).unwrap();
    for i in 0..500 {
        w.append(&metrics(T0 + i, &[(0, i as f64)])).unwrap();
    }
    let s = w.stats();
    assert_eq!(s.records_dropped, 0);
    assert!(s.records_per_sec > 0.0 && s.bytes_per_sec > 0.0);
    assert!(s.write_latency_p50.unwrap() <= s.write_latency_p99.unwrap());
    assert!(s.write_latency_p99.unwrap() <= s.write_latency_max.unwrap());
    let fsyncs = s.fsync_count;
    // Right now everything after the creation checkpoint is unsynced, and the reader says so.
    let r = store.open_session(&sid(1)).unwrap();
    assert!(r.recovery().unsynced_tail_bytes > 0);
    drop(r);
    w.checkpoint().unwrap();
    let s = w.stats();
    // One checkpoint = the segment's fdatasync + the sidecar's write-and-sync (both are counted).
    assert_eq!(s.fsync_count, fsyncs + 2);
    assert!(s.fsync_max.is_some() && s.fsync_total > Duration::ZERO || s.fsync_total == Duration::ZERO);
    let r = store.open_session(&sid(1)).unwrap();
    let rep = r.recovery();
    assert!(rep.unsynced_tail_bytes < 100, "only the checkpoint frame itself follows the sync: {rep:?}");
    w.finish(EndReason::CleanStop).unwrap();
    let r = SessionReader::open_dir(sid(1), &store.session_dir(&sid(1))).unwrap();
    assert_eq!(r.recovery().unsynced_tail_bytes, 0);
}

#[test]
fn timer_driven_checkpoints_happen_on_append_and_tick() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let c = WriterConfig { checkpoint_interval: Duration::from_millis(30), ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    let base = w.stats().checkpoints;
    std::thread::sleep(Duration::from_millis(40));
    w.tick().unwrap();
    assert_eq!(w.stats().checkpoints, base + 1);
    std::thread::sleep(Duration::from_millis(40));
    w.append(&event(T0, "x")).unwrap();
    assert_eq!(w.stats().checkpoints, base + 2);
    assert!(w.next_checkpoint_in() > Duration::ZERO);
}
