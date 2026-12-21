//! Downsampling, event pagination, test runs, inventories, listing and session metadata.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{
    CancelToken, EndReason, EventFilter, MetricId, Opaque, Reading, Record, Severity, TestKind, TestMismatch,
    TestProgress, TestResult, TestRunId, TestSpec, TimeRange, Unavailable, Verdict,
};
use hypsicare_store::{
    BucketStatus, EventQuery, Order, RecordKind, RecordPos, SessionReader, SessionState, SessionWriter, StoreError,
    WriterConfig,
};
use serde_json::json;

fn never() -> CancelToken {
    CancelToken::new()
}

#[test]
fn downsampling_has_explicit_missing_buckets_and_never_zero_fills() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    w.append(&table(0, "cpu.total.util")).unwrap();
    w.append(&table(1, "other")).unwrap();
    for ms in (0..1000).step_by(10) {
        let t = T0 + ms;
        let rec = match ms {
            0..=399 | 700..=999 => metrics(t, &[(0, ms as f64), (1, 5.0)]),
            400..=499 => Record::Metrics {
                ts: ts(t),
                values: vec![(0, Reading::missing(Unavailable::PermissionDenied)), (1, Reading::Value(5.0))],
            },
            // 500..700: the metric is simply not in the batch.
            _ => metrics(t, &[(1, 5.0)]),
        };
        w.append(&rec).unwrap();
    }
    w.append(&Record::Gap { from: ts(T0 + 600), to: ts(T0 + 690), reason: "test".into() }).unwrap();
    w.finish(EndReason::CleanStop).unwrap();

    let r = store.open_session(&sid(1)).unwrap();
    let s = r.metric_series(&MetricId::new("cpu.total.util"), TimeRange::new(T0, T0 + 1000), 10, &never()).unwrap();
    assert_eq!((s.bucket_ms, s.buckets.len()), (100, 10));
    let status: Vec<_> = s.buckets.iter().map(|b| b.status()).collect();
    use BucketStatus::{Data, Gap, NoSamples, Unavailable as Unav};
    assert_eq!(status, vec![Data, Data, Data, Data, Unav, NoSamples, Gap, Data, Data, Data]);
    let b0 = s.buckets[0].stats.unwrap();
    assert_eq!((b0.min, b0.max, b0.avg, b0.n), (0.0, 90.0, 45.0, 10));
    assert_eq!(s.buckets[4].unavailable, Some(Unavailable::PermissionDenied));
    assert_eq!(s.buckets[4].missing, 10);
    assert!(s.buckets[5].stats.is_none() && s.buckets[6].stats.is_none());
    assert_eq!(s.buckets[0].start_ms, T0);
    assert_eq!(s.buckets[9].end_ms, T0 + 1000);
    assert!(s.buckets.windows(2).all(|p| p[0].end_ms == p[1].start_ms), "no holes in the time axis");
    assert_eq!(s.samples, 10 * 4 + 10 + 30);

    // Whole-range statistics skip missing values; an all-missing window has no stats at all.
    let st =
        r.metric_stats(&MetricId::new("cpu.total.util"), TimeRange::new(T0, T0 + 1000), &never()).unwrap().unwrap();
    assert_eq!((st.n, st.missing, st.min, st.max), (70, 10, 0.0, 990.0));
    assert_eq!(
        r.metric_stats(&MetricId::new("cpu.total.util"), TimeRange::new(T0 + 400, T0 + 500), &never()).unwrap(),
        None
    );
    assert!(matches!(
        r.metric_series(&MetricId::new("nope"), TimeRange::new(T0, T0 + 10), 1, &never()),
        Err(StoreError::UnknownMetric(_))
    ));
    // Degenerate requests are answered, not crashed on.
    let empty = r.metric_series(&MetricId::new("other"), TimeRange::new(T0 + 5, T0 + 5), 100, &never()).unwrap();
    assert!(empty.buckets.is_empty());
    let one = r.metric_series(&MetricId::new("other"), TimeRange::new(T0, T0 + 1000), 0, &never()).unwrap();
    assert_eq!(one.buckets.len(), 1);
    assert_eq!(one.buckets[0].stats.unwrap().n, 100);
    let raw = r.metric_samples(&MetricId::new("other"), TimeRange::new(T0, T0 + 1000), 7, &never()).unwrap();
    assert_eq!(raw.len(), 7);
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(matches!(
        r.metric_series(&MetricId::new("other"), TimeRange::new(T0, T0 + 1000), 10, &cancelled),
        Err(StoreError::Cancelled(_))
    ));
}

fn small() -> WriterConfig {
    WriterConfig { segment_bytes: 4096, index_block_bytes: 1024, ..cfg() }
}

#[test]
fn pagination_is_stable_while_data_is_appended_and_segments_rotate() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small()).unwrap();
    for i in 0..250 {
        w.append(&event(T0 + i, &format!("m{i:03}"))).unwrap();
        w.append(&metrics(T0 + i, &[(0, 1.0)])).unwrap();
    }
    let mut r = store.open_session(&sid(1)).unwrap();
    assert!(r.info().segments >= 5);
    let all = |r: &SessionReader, order| {
        r.events(&EventQuery { limit: 10_000, order, ..EventQuery::default() }, &never()).unwrap().events
    };
    let expect: Vec<String> = (0..250).map(|i| format!("m{i:03}")).collect();
    let msgs = |v: &[hypsicare_store::StoredEvent]| v.iter().map(|e| e.event.message.clone()).collect::<Vec<_>>();
    assert_eq!(msgs(&all(&r, Order::Oldest)), expect);
    let mut rev = expect.clone();
    rev.reverse();
    assert_eq!(msgs(&all(&r, Order::Newest)), rev);

    // Walk oldest-first in pages of 37 while new events keep arriving.
    let mut got = Vec::new();
    let mut cursor = None;
    let mut appended = 250;
    let mut pages = 0;
    loop {
        let page = r.events(&EventQuery { limit: 37, cursor, ..EventQuery::default() }, &never()).unwrap();
        got.extend(msgs(&page.events));
        pages += 1;
        if pages == 2 {
            for _ in 0..50 {
                w.append(&event(T0 + appended, &format!("m{appended:03}"))).unwrap();
                appended += 1;
            }
            r.refresh().unwrap();
        }
        match page.next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    let expect300: Vec<String> = (0..300).map(|i| format!("m{i:03}")).collect();
    assert_eq!(got, expect300, "no duplicate, no hole, new events picked up after refresh");

    // Newest-first pages, with a text filter, concatenate to the filtered reverse list.
    let filter = EventFilter { text: Some("M1".into()), ..EventFilter::default() };
    let mut got = Vec::new();
    let mut cursor = None;
    loop {
        let q = EventQuery { filter: filter.clone(), limit: 11, cursor, order: Order::Newest };
        let page = r.events(&q, &never()).unwrap();
        assert!(page.events.len() <= 11);
        got.extend(msgs(&page.events));
        match page.next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    let mut want: Vec<String> = expect300.iter().filter(|m| m.contains("m1")).cloned().collect();
    want.reverse();
    assert_eq!(got, want);
    w.finish(EndReason::CleanStop).unwrap();
}

#[test]
fn cursors_are_validated_and_survive_removal_of_older_segments() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small()).unwrap();
    for i in 0..200 {
        w.append(&event(T0 + i, &format!("m{i:03}"))).unwrap();
    }
    w.finish(EndReason::CleanStop).unwrap();
    let r = store.open_session(&sid(1)).unwrap();
    let page = r.events(&EventQuery { limit: 5, ..EventQuery::default() }, &never()).unwrap();
    let c = page.next.unwrap();
    let ask = |r: &SessionReader, c: RecordPos| {
        r.events(&EventQuery { limit: 3, cursor: Some(c), ..EventQuery::default() }, &never())
    };
    assert!(ask(&r, c).is_ok());
    for bad in [
        RecordPos { segment: c.segment, offset: c.offset + 1 },
        RecordPos { segment: c.segment, offset: 3 },
        RecordPos { segment: c.segment, offset: u64::MAX },
        RecordPos { segment: 999, offset: 16 },
    ] {
        assert!(matches!(ask(&r, bad), Err(StoreError::InvalidCursor(_))), "{bad}");
    }
    assert!(matches!("1:x".parse::<RecordPos>(), Err(StoreError::InvalidCursor(_))));
    assert_eq!("3:4096".parse::<RecordPos>().unwrap(), RecordPos { segment: 3, offset: 4096 });

    // A cursor into a segment that retention removed continues with what is left.
    let later = r.events(&EventQuery { limit: 100, ..EventQuery::default() }, &never()).unwrap().next.unwrap();
    assert!(later.segment >= 2);
    let dir = store.session_dir(&sid(1));
    std::fs::remove_file(dir.join("seg-000001.hyc")).unwrap();
    std::fs::remove_file(dir.join("seg-000001.idx")).unwrap();
    let mut r2 = store.open_session(&sid(1)).unwrap();
    r2.refresh().unwrap();
    assert!(ask(&r2, later).is_ok());
    let stale = RecordPos { segment: 1, offset: 16 };
    assert!(ask(&r2, stale).is_ok(), "stale cursor of a removed older segment is not an error");
}

#[test]
fn event_filters_and_severity_blocks() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small()).unwrap();
    for i in 0..300 {
        let sev = if i % 50 == 7 { Severity::Critical } else { Severity::Info };
        w.append(&event_sev(T0 + i * 10, sev, &format!("kernel thing {i}"))).unwrap();
    }
    w.finish(EndReason::CleanStop).unwrap();
    let r = store.open_session(&sid(1)).unwrap();
    let q = EventQuery {
        filter: EventFilter {
            min_severity: Some(Severity::Error),
            range: Some(TimeRange::new(T0 + 1000, T0 + 2900)),
            ..EventFilter::default()
        },
        limit: 100,
        ..EventQuery::default()
    };
    let got: Vec<String> = r.events(&q, &never()).unwrap().events.into_iter().map(|e| e.event.message).collect();
    assert_eq!(got, vec!["kernel thing 107", "kernel thing 157", "kernel thing 207", "kernel thing 257"]);
}

#[test]
fn tests_list_includes_unfinished_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
    let (a, b) = (TestRunId("run-a".into()), TestRunId("run-b".into()));
    let spec = TestSpec::new(TestKind::CpuStress, "short");
    let progress = |run: &TestRunId, ms: i64, f: f32| {
        Record::TestProgress(TestProgress {
            run: run.clone(),
            ts: ts(ms),
            fraction: Some(f),
            phase: "p".into(),
            errors: 0,
            metrics: vec![],
        })
    };
    w.append(&Record::TestStarted { run: a.clone(), spec: spec.clone(), ts: ts(T0 + 1) }).unwrap();
    w.append(&progress(&a, T0 + 2, 0.5)).unwrap();
    w.append(&Record::TestStarted { run: b.clone(), spec: TestSpec::new(TestKind::Ram, "ram"), ts: ts(T0 + 3) })
        .unwrap();
    w.append(&Record::TestMismatch {
        run: a.clone(),
        m: TestMismatch {
            ts: ts(T0 + 4),
            worker: 1,
            location: "0x10".into(),
            expected: "0".into(),
            actual: "1".into(),
            detail: String::new(),
        },
    })
    .unwrap();
    w.append(&progress(&b, T0 + 5, 0.1)).unwrap();
    w.append(&progress(&b, T0 + 6, 0.2)).unwrap();
    w.append(&Record::TestFinished(TestResult::with_verdict(
        a.clone(),
        spec,
        ts(T0 + 1),
        ts(T0 + 7),
        Verdict::VerifiedErrors { count: 1 },
    )))
    .unwrap();
    drop(w); // killed before run-b finished
    let r = store.open_session(&sid(1)).unwrap();
    let runs = r.tests(&never()).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].run, a);
    assert!(runs[0].finished() && runs[0].mismatch_count == 1);
    assert_eq!(runs[0].result.as_ref().unwrap().verdict, Verdict::VerifiedErrors { count: 1 });
    assert_eq!(runs[1].run, b);
    assert!(!runs[1].finished());
    assert_eq!(runs[1].last_progress.as_ref().unwrap().fraction, Some(0.2));
    assert_eq!(runs[1].started, Some(ts(T0 + 3)));
    // The gap in the recording is the analysis layer's business; the store says: unterminated.
    assert_eq!(r.info().state(), SessionState::Unterminated);
}

#[test]
fn inventories_boots_and_session_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut w = SessionWriter::create(&store, new_session(1), small()).unwrap();
    w.append(&table(0, "cpu.total.util")).unwrap();
    w.append(&Record::Inventory(Opaque::new("hypsicare.inventory/1", json!({"cpu": {"cores": 8}})))).unwrap();
    for i in 0..100 {
        w.append(&metrics(T0 + 1000 + i, &[(0, 1.0)])).unwrap();
    }
    w.append(&Record::Inventory(Opaque::new("hypsicare.inventory/1", json!({"cpu": {"cores": 16}})))).unwrap();
    let mut ev = event(T0 + 2000, "from another boot");
    if let Record::Event(e) = &mut ev {
        e.boot_id = Some(boot('c'));
    }
    w.append(&ev).unwrap();
    w.checkpoint().unwrap();
    w.finish(EndReason::CleanStop).unwrap();

    let r = store.open_session(&sid(1)).unwrap();
    let inv = r.inventories(&never()).unwrap();
    assert_eq!(inv.len(), 2);
    assert_eq!(inv[0].snapshot.json["cpu"]["cores"], 8);
    assert_eq!(inv[1].snapshot.json["cpu"]["cores"], 16);
    assert!(inv[0].pos < inv[1].pos);
    assert!(inv[0].approx_wall_ms.is_some());

    let info = r.info();
    assert_eq!(info.boot_ids, vec![boot('a'), boot('c')]);
    assert_eq!(info.start_ms, Some(T0 + 1000));
    assert_eq!(info.last_sample, Some(ts(T0 + 1099)), "last sample is the last Metrics record, not the last record");
    assert!(info.last_record.unwrap().wall_ms >= T0 + 2000);
    assert_eq!(info.count(RecordKind::Metrics), 100);
    assert_eq!(info.count(RecordKind::Inventory), 2);
    assert_eq!(info.state(), SessionState::EndedCleanly(EndReason::CleanStop));
    assert!(info.size_bytes > 0 && !info.pinned);

    // A session without a single sample reports "no sample", not a made-up time.
    let w2 = SessionWriter::create(&store, new_session(2), cfg()).unwrap();
    let i2 = store.session_info(&sid(2)).unwrap();
    assert_eq!(i2.last_sample, None);
    assert_eq!(i2.state(), SessionState::Active);
    drop(w2);
    assert_eq!(store.session_info(&sid(2)).unwrap().state(), SessionState::Unterminated);
}

#[test]
fn list_sessions_is_newest_first_ignores_junk_and_survives_missing_meta() {
    let tmp = tempfile::tempdir().unwrap();
    let store = store_in(tmp.path());
    for n in [3, 1, 2] {
        SessionWriter::create(&store, new_session(n), cfg()).unwrap().finish(EndReason::CleanStop).unwrap();
    }
    let root = store.sessions_dir();
    std::fs::create_dir_all(root.join("not-a-session")).unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();
    std::fs::write(root.join("stray-file"), b"x").unwrap();
    std::os::unix::fs::symlink(root.join(sid(1).as_str()), root.join("20991231T235959Z-deadbeef")).unwrap();
    // meta.json is only a hint.
    std::fs::remove_file(root.join(sid(2).as_str()).join("meta.json")).unwrap();
    store.pin(&sid(2)).unwrap();
    let list = store.list_sessions().unwrap();
    assert_eq!(list.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), vec![sid(3), sid(2), sid(1)]);
    assert!(list[1].pinned && !list[0].pinned);
    assert!(list.iter().all(|i| i.state() == SessionState::EndedCleanly(EndReason::CleanStop)));
    store.unpin(&sid(2)).unwrap();
    assert!(!store.is_pinned(&sid(2)));
    assert!(matches!(store.pin(&sid(42)), Err(StoreError::NotFound(_))));
    // A forged id can never address anything outside the sessions directory.
    let evil = hypsicare_core::SessionId("../../etc".into());
    assert!(matches!(store.open_session(&evil), Err(StoreError::NotFound(_))));
    let missing = hypsicare_store::Store::at(tmp.path().join("never-created"));
    assert_eq!(missing.list_sessions().unwrap().len(), 0);
}
