//! Degradation instead of failure: simulated `ENOSPC`, low free space, per-session and global caps.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, EventSource, Record};
use hypsicare_store::io::testing::{LimitedIo, Limits};
use hypsicare_store::{
    AppendOutcome, DegradeReason, KindSet, RecordKind, SessionWriter, Store, WriterConfig, WriterMode,
};
use std::time::Duration;

fn limited_store(root: &std::path::Path) -> (Store, Limits) {
    let (io, limits) = LimitedIo::new();
    (store_in(root).with_io(io), limits)
}

fn gaps(store: &Store, n: u32) -> Vec<hypsicare_store::GapInfo> {
    store.open_session(&sid(n)).unwrap().gaps(None, &CancelToken::new()).unwrap()
}

#[test]
fn enospc_degrades_buffers_events_and_recovers_with_a_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, limits) = limited_store(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    w.append(&table(0, "cpu.total.util")).unwrap();
    for i in 0..20 {
        assert_eq!(w.append(&metrics(T0 + i, &[(0, 1.0)])).unwrap(), AppendOutcome::Written);
    }
    let healthy_len = std::fs::metadata(w.dir().join("seg-000001.hyc")).unwrap().len();

    // The disk fills up: 120 bytes still fit, so the next write is torn and must be rolled back.
    limits.set_budget(120);
    let mut dropped = 0;
    let mut first_dropped = None;
    let mut buffered = 0;
    for i in 0..30 {
        match w.append(&metrics(T0 + 100 + i, &[(0, 2.0)])).unwrap() {
            AppendOutcome::Dropped(DegradeReason::IoError) => {
                dropped += 1;
                first_dropped.get_or_insert(i);
            }
            AppendOutcome::Written => {}
            other => panic!("unexpected {other:?}"),
        }
        if i % 5 == 0 {
            match w.append(&event(T0 + 100 + i, &format!("important {i}"))).unwrap() {
                AppendOutcome::Buffered(DegradeReason::IoError) => buffered += 1,
                AppendOutcome::Written => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    assert!(dropped > 20, "metrics are dropped while the disk is full ({dropped})");
    assert!(buffered >= 4, "events wait in memory ({buffered})");
    assert_eq!(w.mode(), WriterMode::EventsOnly(DegradeReason::IoError));
    let s = w.stats();
    assert!(s.io_errors >= 1 && s.records_dropped >= dropped && s.records_buffered >= 4);
    // No half frame was left behind and readers have no problem with the file.
    let r = store.open_session(&sid(1)).unwrap();
    assert_eq!(r.recovery().torn_bytes, 0, "failed writes were rolled back");
    assert!(std::fs::metadata(w.dir().join("seg-000001.hyc")).unwrap().len() >= healthy_len);
    drop(r);

    // Space returns; after the back-off the writer resumes, flushes the buffer and closes the gap.
    limits.set_budget(u64::MAX);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(w.append(&event(T0 + 900, "after recovery")).unwrap(), AppendOutcome::Written);
    assert_eq!(w.mode(), WriterMode::Normal);
    assert_eq!(w.append(&metrics(T0 + 901, &[(0, 3.0)])).unwrap(), AppendOutcome::Written);
    w.finish(EndReason::CleanStop).unwrap();

    let r = store.open_session(&sid(1)).unwrap();
    assert!(r.verify_full(&CancelToken::new()).unwrap().is_clean());
    let msgs: Vec<String> = r
        .records(None, KindSet::of(&[RecordKind::Event]))
        .filter_map(|x| match x.unwrap().record {
            Record::Event(e) => Some(e.message),
            _ => None,
        })
        .collect();
    assert_eq!(msgs.len() as u64, buffered + 1, "every buffered event made it, in order, before the new one");
    assert_eq!(msgs.last().unwrap(), "after recovery");
    let nums: Vec<u32> = msgs.iter().filter_map(|m| m.strip_prefix("important ")?.parse().ok()).collect();
    assert_eq!(nums.len() as u64, buffered);
    assert!(nums.windows(2).all(|w| w[0] < w[1]));
    let g = gaps(&store, 1);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].from, ts(T0 + 100 + first_dropped.unwrap()), "the gap starts at the first dropped sample");
    assert!(g[0].to >= ts(T0 + 129));
}

#[test]
fn full_disk_during_rotation_and_checkpoint_never_panics() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, limits) = limited_store(tmp.path());
    let c = WriterConfig { segment_bytes: 4096, ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    limits.set_budget(3000);
    for i in 0..400 {
        let _ = w.append(&metrics(T0 + i, &[(0, 1.0)])).unwrap();
        let _ = w.append(&event(T0 + i, "e")).unwrap();
        w.checkpoint().unwrap();
        w.tick().unwrap();
    }
    limits.set_fail_sync(true);
    w.checkpoint().unwrap();
    limits.set_fail_sync(false);
    let report = w.finish(EndReason::CleanStop).unwrap();
    assert!(report.stats.io_errors > 0);
    // Whatever happened, the session reads back without torn bytes beyond what a crash could leave.
    let r = store.open_session(&sid(1)).unwrap();
    let rep = r.verify_full(&CancelToken::new()).unwrap();
    assert_eq!(rep.corrupt_regions, 0, "{rep:?}");
}

#[test]
fn low_free_space_drops_to_events_only_with_hysteresis_and_a_gap() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, limits) = limited_store(tmp.path());
    let c = WriterConfig { min_free_bytes: 1000, ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    assert_eq!(w.append(&metrics(T0, &[(0, 1.0)])).unwrap(), AppendOutcome::Written);

    limits.set_free(800); // below the reserve, not critically
    std::thread::sleep(Duration::from_millis(3));
    assert_eq!(w.append(&metrics(T0 + 10, &[(0, 2.0)])).unwrap(), AppendOutcome::Dropped(DegradeReason::LowDisk));
    assert_eq!(w.mode(), WriterMode::EventsOnly(DegradeReason::LowDisk));
    assert_eq!(w.append(&event(T0 + 11, "still recorded")).unwrap(), AppendOutcome::Written);
    assert_eq!(
        w.append(&Record::TestProgress(hypsicare_core::TestProgress {
            run: hypsicare_core::TestRunId("r".into()),
            ts: ts(T0 + 12),
            fraction: None,
            phase: "p".into(),
            errors: 0,
            metrics: vec![],
        }))
        .unwrap(),
        AppendOutcome::Dropped(DegradeReason::LowDisk)
    );

    limits.set_free(1050); // above the reserve but inside the hysteresis band: stay degraded
    std::thread::sleep(Duration::from_millis(3));
    assert!(matches!(w.append(&metrics(T0 + 20, &[(0, 3.0)])).unwrap(), AppendOutcome::Dropped(_)));

    limits.set_free(100); // critical
    std::thread::sleep(Duration::from_millis(3));
    assert_eq!(w.append(&event(T0 + 21, "dropped too")).unwrap(), AppendOutcome::Dropped(DegradeReason::LowDisk));
    assert!(matches!(w.mode(), WriterMode::Stopped(DegradeReason::LowDisk)));

    limits.set_free(1_000_000);
    std::thread::sleep(Duration::from_millis(3));
    assert_eq!(w.append(&metrics(T0 + 30, &[(0, 4.0)])).unwrap(), AppendOutcome::Written);
    assert_eq!(w.mode(), WriterMode::Normal);
    w.finish(EndReason::CleanStop).unwrap();

    let r = store.open_session(&sid(1)).unwrap();
    let g = gaps(&store, 1);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].from, ts(T0 + 10));
    let notes: Vec<_> = r
        .records(None, KindSet::of(&[RecordKind::Event]))
        .filter_map(|x| match x.unwrap().record {
            Record::Event(e) if e.source == EventSource::Recorder => Some(e.message),
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 2, "entering events-only and then stopping are each announced as a recorder event");
    assert!(notes[0].contains("events-only") && notes[0].contains("LowDisk"), "{notes:?}");
    assert!(notes[1].contains("stopped saving") && notes[1].contains("LowDisk"), "{notes:?}");
    let values = r
        .metric_stats(
            &hypsicare_core::MetricId::new("m"),
            hypsicare_core::TimeRange::new(T0, T0 + 100),
            &CancelToken::new(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(values.n, 2, "dropped samples are absent, not zero");
    assert_eq!(values.min, 1.0);
}

#[test]
fn session_cap_goes_events_only_then_stops_but_still_ends_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let c = WriterConfig { max_session_bytes: Some(20_000), ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    let mut i = 0;
    let first_drop = loop {
        match w.append(&metrics(T0 + i, &[(0, 1.0)])).unwrap() {
            AppendOutcome::Written => i += 1,
            AppendOutcome::Dropped(DegradeReason::SessionCap) => break i,
            other => panic!("{other:?}"),
        }
        assert!(i < 5000, "cap never reached");
    };
    assert!(w.stats().session_bytes >= 20_000 - 200);
    assert_eq!(w.mode(), WriterMode::EventsOnly(DegradeReason::SessionCap));
    let mut e = 0;
    while !matches!(w.mode(), WriterMode::Stopped(_)) {
        assert!(matches!(
            w.append(&event(T0 + 100_000 + e, &format!("event {e}"))).unwrap(),
            AppendOutcome::Written | AppendOutcome::Dropped(_)
        ));
        e += 1;
        assert!(e < 5000, "hard stop never reached");
    }
    assert!(e > 10, "events were still recorded between the soft and the hard limit");
    let size = w.stats().session_bytes;
    assert!(size < 20_000 + 20_000 / 8 + 4096 + 400, "bounded: {size}");
    assert_eq!(w.append(&event(T0 + 200_000, "no room")).unwrap(), AppendOutcome::Dropped(DegradeReason::SessionCap));
    let report = w.finish(EndReason::Signal).unwrap();
    assert!(report.session_end_written, "SessionEnd is allowed even when stopped");
    let r = store.open_session(&sid(1)).unwrap();
    assert_eq!(r.clean_end(), Some(EndReason::Signal));
    assert!(r.verify_full(&CancelToken::new()).unwrap().is_clean());
    let g = r.gaps(None, &CancelToken::new()).unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].from, ts(T0 + first_drop));
}

#[test]
fn global_cap_counts_other_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    // Another session already uses ~30 kB.
    let mut other = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    other.append(&table(0, "m")).unwrap();
    for i in 0..600 {
        other.append(&metrics(T0 + i, &[(0, 1.0)])).unwrap();
    }
    other.finish(EndReason::CleanStop).unwrap();
    let used = store.total_bytes();
    assert!(used > 20_000);

    let c = WriterConfig { max_total_bytes: Some(used + 6_000), ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(2), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    let mut n = 0;
    loop {
        match w.append(&metrics(T0 + n, &[(0, 1.0)])).unwrap() {
            AppendOutcome::Written => n += 1,
            AppendOutcome::Dropped(DegradeReason::GlobalCap) => break,
            other => panic!("{other:?}"),
        }
        assert!(n < 5000);
    }
    assert!(n > 20 && w.stats().session_bytes < 8_000, "n={n} bytes={}", w.stats().session_bytes);
    drop(w);
    assert!(store.total_bytes() < used + 6_000 + 6_000 / 8 + 4096 + 1000);
}

/// Regression (crash-truth gate, finding 4): going straight from Normal to Stopped (free space under a quarter of
/// the reserve) left nothing on disk: no note, no `Gap`. A recording that then died looked as if it had simply
/// ended at its last sample.
#[test]
fn normal_straight_to_stopped_leaves_a_durable_marker_and_the_gap_on_drop() {
    let tmp = tempfile::tempdir().unwrap();
    let (store, limits) = limited_store(tmp.path());
    let c = WriterConfig { min_free_bytes: 1 << 30, ..cfg() };
    let mut w = SessionWriter::create(&store, new_session(1), c).unwrap();
    w.append(&table(0, "m")).unwrap();
    assert_eq!(w.append(&metrics(T0, &[(0, 1.0)])).unwrap(), AppendOutcome::Written);
    limits.set_free(0);
    std::thread::sleep(Duration::from_millis(3));
    for i in 0..90 {
        assert!(matches!(w.append(&metrics(T0 + 10 + i, &[(0, 2.0)])).unwrap(), AppendOutcome::Dropped(_)));
        assert!(matches!(w.append(&event(T0 + 10 + i, "lost event")).unwrap(), AppendOutcome::Dropped(_)));
    }
    assert!(matches!(w.mode(), WriterMode::Stopped(DegradeReason::LowDisk)));
    // The process dies / the writer is dropped while stopped: no `finish`.
    drop(w);

    let r = store.open_session(&sid(1)).unwrap();
    let recs: Vec<Record> = r.records(None, KindSet::ALL).map(|x| x.unwrap().record).collect();
    let marker = recs
        .iter()
        .position(
            |x| matches!(x, Record::Event(e) if hypsicare_store::is_degrade_note(e) && e.message.contains("LowDisk")),
        )
        .unwrap_or_else(|| panic!("no durable degradation note on disk: {recs:?}"));
    assert!(
        recs[marker..].iter().any(|x| matches!(x, Record::Checkpoint { .. })),
        "the note is followed by a checkpoint (it was synced)"
    );
    let g = gaps(&store, 1);
    assert_eq!(g.len(), 1, "the dropped interval is written when the writer is dropped: {g:?}");
    assert_eq!(g[0].from, ts(T0 + 10));
    assert!(g[0].to >= ts(T0 + 99));
}
