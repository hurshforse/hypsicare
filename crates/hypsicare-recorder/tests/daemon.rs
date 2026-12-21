//! End-to-end tests of the daemon running in this process (control socket included).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_core::{CancelToken, Opaque};
use hypsicare_core::{
    EndReason, Reading, Record, TestKind, TestProgress, TestResult, TestRunId, TestSpec, Timestamp, Verdict,
};
use hypsicare_recorder::client::{ClientError, DaemonProbe, RecorderClient, probe};
use hypsicare_recorder::config::ConfigPatch;
use hypsicare_recorder::error::{ErrorCode, RecorderError};
use hypsicare_recorder::inventory::InventoryProvider;
use hypsicare_recorder::proto::{Request, Response};
use hypsicare_recorder::recorder::InventorySpec;
use hypsicare_recorder::recorder::Recorder;
use hypsicare_recorder::status::DaemonState;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn test_records(run: &str) -> (Record, Record, Record) {
    let id = TestRunId(run.into());
    let spec = TestSpec::new(TestKind::CpuBench, "unit test");
    let started = Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: Timestamp::now() };
    let progress = Record::TestProgress(TestProgress {
        run: id.clone(),
        ts: Timestamp::now(),
        fraction: Some(0.5),
        phase: "half".into(),
        errors: 0,
        metrics: vec![("ops".into(), 10.0)],
    });
    let finished = Record::TestFinished(TestResult::with_verdict(
        id,
        spec,
        Timestamp::now(),
        Timestamp::now(),
        Verdict::CompletedNoErrors,
    ));
    (started, progress, finished)
}

#[test]
fn records_forwards_tests_annotates_and_stops_cleanly() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).expect("connect");

    wait_until("first metrics", Duration::from_secs(5), || {
        c.status()
            .ok()
            .and_then(|s| s.session)
            .is_some_and(|s| s.records_by_kind.iter().any(|(k, n)| k == "metrics" && *n >= 2))
    });
    let (started, progress, finished) = test_records("run-1");
    c.test_record(started).expect("TestStarted");
    c.test_record(progress).expect("TestProgress");
    c.annotate("user note: starting the game now").expect("annotate");
    std::thread::sleep(Duration::from_millis(1500)); // about six samples at 250 ms, and a checkpoint
    c.test_record(finished).expect("TestFinished");

    let st = c.status().expect("status");
    assert_eq!(st.state, DaemonState::Recording);
    let sess = st.session.as_ref().expect("session");
    assert!(sess.last_sample.value().is_some(), "{sess:?}");
    assert!(sess.checkpoints.value().is_some_and(|n| *n >= 1));
    assert!(st.overhead.rss_bytes.value().is_some());
    assert!(st.collectors.iter().any(|c| c.name == "fake" && c.cycles >= 3), "{:?}", st.collectors);
    assert!(st.previous_session.is_none());

    c.shutdown().expect("shutdown request");
    let report = rec.run();
    assert_eq!(report.reason, EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");
    assert!(report.problems.is_empty(), "{report:?}");

    let store = env.store();
    let info = newest_session(&store);
    let reader = open(&store, &info.id);
    assert_eq!(reader.clean_end(), Some(EndReason::CleanStop));
    let recs = all_records(&reader);
    let k = kinds(&recs);
    assert_eq!(k[0], "session_start");
    assert!(position(&k, "metric_table") < position(&k, "metrics"), "tables come before first use: {k:?}");
    assert!(position(&k, "test_started") < position(&k, "test_progress"));
    assert!(position(&k, "test_progress") < position(&k, "test_finished"));
    assert!(position(&k, "test_started") > position(&k, "metrics"), "forwarded after some samples: {k:?}");
    assert!(k.iter().filter(|x| **x == "metrics").count() >= 5, "{k:?}");
    assert!(k.iter().filter(|x| **x == "checkpoint").count() >= 2, "{k:?}");
    let note = recs.iter().find_map(|r| match r {
        Record::Event(e) if e.component.as_deref() == Some("annotation") => Some(e.message.clone()),
        _ => None,
    });
    assert_eq!(note.as_deref(), Some("user note: starting the game now"));
    // The representation the analysis recognises as an annotation (regression: it used origin kind `recorder`).
    let ann = recs.iter().find_map(|r| match r {
        Record::Event(e) if e.component.as_deref() == Some("annotation") => Some(e.clone()),
        _ => None,
    });
    let ann = ann.expect("annotation event");
    assert!(ann.is_annotation(), "{ann:?}");
    assert_eq!(ann.origin.kind, "annotation");
    let end_pos = position(&k, "session_end");
    assert!(
        k[end_pos..].iter().all(|x| *x == "session_end" || *x == "checkpoint"),
        "nothing but the final checkpoint after the end: {k:?}"
    );
    // The recorder's own metrics were recorded.
    let table = reader.metric_table();
    assert!(table.iter().any(|(_, d)| d.id.0 == "recorder.cpu.percent"), "recorder.* metrics are in the table");
    assert!(table.iter().any(|(_, d)| d.id.0 == "recorder.rss.bytes"));
    assert!(table.iter().any(|(_, d)| d.id.0 == "sampler.fake.duration_ms"));
    // Socket and lock are released.
    assert!(!env.paths.recorder_socket().exists());
    assert!(matches!(probe(&env.paths), DaemonProbe::NotRunning));
}

#[test]
fn start_stop_start_makes_separate_sessions_and_idle_refuses_test_records() {
    let _g = serial();
    let env = TestEnv::new();
    let mut opts = env.options();
    opts.start_recording = false;
    let rec = Recorder::start(opts).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    assert_eq!(c.status().unwrap().state, DaemonState::Idle);
    let (started, _, _) = test_records("run-x");
    match c.test_record(started.clone()) {
        Err(ClientError::Remote(e)) => assert_eq!(e.code, ErrorCode::NotRecording),
        other => panic!("{other:?}"),
    }
    assert!(matches!(c.stop_recording(), Err(ClientError::Remote(e)) if e.code == ErrorCode::NotRecording));
    let first = c.start_recording(fast_config()).expect("start recording");
    assert!(
        matches!(c.start_recording(fast_config()), Err(ClientError::Remote(e)) if e.code == ErrorCode::AlreadyRecording)
    );
    c.test_record(started).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    c.stop_recording().expect("stop");
    assert_eq!(c.status().unwrap().state, DaemonState::Idle);
    let second = c.start_recording(fast_config()).expect("second session");
    assert_ne!(first, second);
    std::thread::sleep(Duration::from_millis(400));
    drop(rec.stop(EndReason::CleanStop));
    let list = sessions(&env.store());
    assert_eq!(list.len(), 2);
    for s in &list {
        assert!(matches!(s.state(), hypsicare_store::SessionState::EndedCleanly(EndReason::CleanStop)), "{s:?}");
    }
}

#[test]
fn invalid_start_config_is_refused_without_side_effects() {
    let _g = serial();
    let env = TestEnv::new();
    let mut opts = env.options();
    opts.start_recording = false;
    let rec = Recorder::start(opts).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    let mut bad = fast_config();
    bad.metrics_interval_ms = 5;
    assert!(matches!(c.start_recording(bad), Err(ClientError::Remote(e)) if e.code == ErrorCode::InvalidConfig));
    assert_eq!(c.status().unwrap().state, DaemonState::Idle);
    drop(rec);
    assert!(sessions(&env.store()).is_empty());
}

#[test]
fn second_instance_refuses_to_start_and_the_first_keeps_working() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("first");
    match Recorder::start(env.options()) {
        Err(RecorderError::AlreadyRunning { pid, .. }) => assert_eq!(pid, Some(std::process::id())),
        other => panic!("expected AlreadyRunning, got {other:?}"),
    }
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    assert_eq!(c.status().unwrap().state, DaemonState::Recording, "the refused instance did not disturb the live one");
    drop(rec);
}

#[test]
fn set_config_changes_the_interval_live_without_a_new_session() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    let id_before = c.status().unwrap().session.unwrap().id;
    let count_metrics = |c: &mut RecorderClient| {
        let s = c.status().unwrap().session.unwrap();
        s.records_by_kind.iter().find(|(k, _)| k == "metrics").map_or(0, |(_, n)| *n)
    };
    std::thread::sleep(Duration::from_millis(1100));
    let a0 = count_metrics(&mut c);
    std::thread::sleep(Duration::from_millis(2000));
    let fast = count_metrics(&mut c) - a0;
    let rep = c.set_config(ConfigPatch { metrics_interval_ms: Some(2000), ..ConfigPatch::default() }).expect("set");
    assert_eq!(rep.applied, vec!["metrics_interval_ms".to_string()]);
    std::thread::sleep(Duration::from_millis(700)); // let the in-flight cycle finish
    let b0 = count_metrics(&mut c);
    std::thread::sleep(Duration::from_millis(4200));
    let slow = count_metrics(&mut c) - b0;
    assert!(fast >= 6, "250 ms interval gives several batches in 2 s (plus recorder.* ones): {fast}");
    assert!(slow <= fast / 2, "2 s interval is much slower: fast {fast}, slow {slow}");
    let st = c.status().unwrap();
    assert_eq!(st.session.as_ref().unwrap().id, id_before, "same session");
    assert_eq!(st.settings.recorder.metrics_interval_ms, 2000);
    // Invalid values are refused and change nothing.
    let e = c.set_config(ConfigPatch { metrics_interval_ms: Some(1), ..ConfigPatch::default() }).unwrap_err();
    assert!(matches!(e, ClientError::Remote(ref r) if r.code == ErrorCode::InvalidConfig), "{e}");
    assert_eq!(c.status().unwrap().settings.recorder.metrics_interval_ms, 2000);
    // Checkpoint period and a collector change.
    let rep = c.set_config(ConfigPatch {
        checkpoint_interval_secs: Some(2),
        collectors: Some(vec![]),
        ..ConfigPatch::default()
    });
    assert!(rep.is_err(), "no collectors while recording metrics is invalid");
    drop(rec);
}

#[test]
fn checkpoint_period_and_caps_are_adjustable_and_deferrals_are_reported() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    let rep = c
        .set_config(ConfigPatch {
            checkpoint_interval_secs: Some(1),
            max_session_bytes: Some(Some(1)), // far below what the session already holds
            min_free_bytes: Some(1024),
            ..ConfigPatch::default()
        })
        .unwrap();
    // checkpoint was already 1: unchanged, so not listed
    assert!(rep.applied.iter().any(|a| a.starts_with("max_session_bytes")), "{rep:?}");
    assert!(rep.deferred.iter().any(|d| d.starts_with("min_free_bytes")), "{rep:?}");
    let rep = c.set_config(ConfigPatch { checkpoint_interval_secs: Some(3), ..ConfigPatch::default() }).unwrap();
    assert_eq!(rep.applied, vec!["checkpoint_interval_secs".to_string()]);
    // The lowered cap is enforced by the recorder: metrics stop, an event says so, a gap closes it later.
    wait_until("cap enforced", Duration::from_secs(5), || {
        c.status().unwrap().session.unwrap().degradations.iter().any(|d| d.contains("byte cap"))
    });
    let rep = c.set_config(ConfigPatch { max_session_bytes: Some(None), ..ConfigPatch::default() }).unwrap();
    assert!(rep.applied.iter().any(|a| a.starts_with("max_session_bytes")));
    wait_until("cap lifted", Duration::from_secs(5), || c.status().unwrap().session.unwrap().degradations.is_empty());
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written);
    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let recs = all_records(&reader);
    assert!(recs.iter().any(|r| matches!(r, Record::Event(e) if e.message.contains("byte cap"))));
    assert!(recs.iter().any(|r| matches!(r, Record::Gap { reason, .. } if reason.contains("byte cap"))));
}

#[test]
fn status_never_reports_zero_for_what_was_not_measured() {
    let _g = serial();
    let env = TestEnv::new();
    let mut opts = env.options();
    opts.start_recording = false;
    let rec = Recorder::start(opts).expect("start");
    let st = rec.status();
    assert_eq!(st.state, DaemonState::Idle);
    assert!(matches!(st.overhead.cpu_percent, Reading::Unavailable(_)));
    assert!(matches!(st.overhead.bytes_per_sec, Reading::Unavailable(_)));
    assert!(st.session.is_none());
    drop(rec);
}

#[test]
fn recorder_self_metrics_stop_while_the_runtime_session_cap_is_hit() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    wait_until("first metrics", Duration::from_secs(5), || {
        c.status().unwrap().session.is_some_and(|s| s.records_by_kind.iter().any(|(k, _)| k == "metrics"))
    });
    c.set_config(ConfigPatch { max_session_bytes: Some(Some(1)), ..ConfigPatch::default() }).unwrap();
    wait_until("cap enforced", Duration::from_secs(5), || {
        c.status().unwrap().session.unwrap().degradations.iter().any(|d| d.contains("byte cap"))
    });
    // Two or more self-measurement periods (one second each) pass while the cap is in force.
    std::thread::sleep(Duration::from_millis(2600));
    c.set_config(ConfigPatch { max_session_bytes: Some(None), ..ConfigPatch::default() }).unwrap();
    wait_until("cap lifted", Duration::from_secs(5), || c.status().unwrap().session.unwrap().degradations.is_empty());
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let recs = all_records(&reader);
    let cap_at =
        recs.iter().position(|r| matches!(r, Record::Event(e) if e.message.contains("byte cap"))).expect("cap event");
    let gap_at = recs
        .iter()
        .position(|r| matches!(r, Record::Gap { reason, .. } if reason.contains("byte cap")))
        .expect("closing gap");
    let between = recs[cap_at..gap_at].iter().filter(|r| matches!(r, Record::Metrics { .. })).count();
    assert_eq!(between, 0, "metrics (including recorder.*) were written while capped");
}

/// An inventory provider whose snapshot is slow and ignores cancellation, like a stuck external tool: it
/// keeps `StopRecording` busy joining producers, which is the window the lock-order bug needed.
struct SlowInventory;

impl InventoryProvider for SlowInventory {
    fn fingerprint(&self) -> Option<u64> {
        None
    }
    fn snapshot(&self, _c: &CancelToken) -> Result<Opaque, String> {
        std::thread::sleep(Duration::from_millis(1500));
        Err("slow".into())
    }
}

fn status_within(rec: &Arc<Recorder>, limit: Duration) -> Option<Response> {
    let r = Arc::clone(rec);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(r.dispatch(Request::Status));
    });
    rx.recv_timeout(limit).ok()
}

#[test]
fn stop_setconfig_and_start_racing_each_other_never_deadlock() {
    let _g = serial();
    let env = TestEnv::new();
    let mut o = env.options();
    o.inventory = InventorySpec::Custom(Arc::new(SlowInventory));
    let rec = Arc::new(Recorder::start(o).expect("start"));
    std::thread::sleep(Duration::from_millis(300));
    let r1 = Arc::clone(&rec);
    let stop = std::thread::spawn(move || r1.dispatch(Request::StopRecording));
    std::thread::sleep(Duration::from_millis(200)); // the stop holds the session while joining producers
    let r2 = Arc::clone(&rec);
    let set = std::thread::spawn(move || {
        r2.dispatch(Request::SetConfig {
            patch: ConfigPatch { metrics_interval_ms: Some(500), ..ConfigPatch::default() },
        })
    });
    std::thread::sleep(Duration::from_millis(100)); // queued behind the stop
    let r3 = Arc::clone(&rec);
    let start = std::thread::spawn(move || r3.dispatch(Request::StartRecording { config: fast_config() }));
    std::thread::sleep(Duration::from_millis(100));
    let _ = stop.join();
    assert!(status_within(&rec, Duration::from_secs(5)).is_some(), "Status hangs: the handlers deadlocked");
    let t0 = Instant::now();
    while !(set.is_finished() && start.is_finished()) {
        assert!(t0.elapsed() < Duration::from_secs(10), "SetConfig or StartRecording never returned");
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = set.join();
    let _ = start.join();
    // A shutdown still completes.
    let rec = Arc::try_unwrap(rec).expect("no other handle");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(rec.stop(EndReason::Signal));
    });
    let report = rx.recv_timeout(Duration::from_secs(15)).expect("stop must not hang");
    assert!(report.session_end_written || report.session.is_none(), "{report:?}");
}

#[test]
fn many_threads_issuing_every_control_request_leave_the_daemon_responsive_and_consistent() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Arc::new(Recorder::start(env.options()).expect("start"));
    let end = Instant::now() + Duration::from_millis(2500);
    let workers: Vec<_> = (0..4_u32)
        .map(|n| {
            let r = Arc::clone(&rec);
            std::thread::spawn(move || {
                let mut i = n;
                while Instant::now() < end {
                    i = i.wrapping_add(1);
                    let req = match (n + i) % 5 {
                        0 => Request::StopRecording,
                        1 => Request::StartRecording { config: fast_config() },
                        2 => Request::SetConfig {
                            patch: ConfigPatch {
                                metrics_interval_ms: Some(200 + u64::from(i % 3) * 100),
                                ..ConfigPatch::default()
                            },
                        },
                        3 => Request::Annotate { text: format!("note {i}") },
                        _ => Request::Status,
                    };
                    let _ = r.dispatch(req);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().expect("worker");
    }
    assert!(status_within(&rec, Duration::from_secs(5)).is_some());
    // Whatever interleaving happened, the stored settings are the ones valid and in force.
    let st = rec.status();
    assert!(st.settings.validate().is_ok());
    let rec = Arc::try_unwrap(rec).expect("no other handle");
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.problems.is_empty(), "{report:?}");
    // Every session of the run is cleanly terminated.
    let store = env.store();
    assert!(
        store.list_sessions().unwrap().iter().all(|i| i.state() != hypsicare_store::SessionState::Unterminated),
        "a session was left without an end marker"
    );
}

#[test]
fn a_refused_start_does_not_overwrite_the_stored_settings() {
    let _g = serial();
    let env = TestEnv::new();
    let mut opts = env.options();
    opts.start_recording = false;
    let rec = Recorder::start(opts).expect("start");
    let before = rec.status().settings;
    rec.request_shutdown(EndReason::CleanStop); // from here on a start is refused
    let mut other = fast_config();
    other.metrics_interval_ms = 777;
    let r = rec.dispatch(Request::StartRecording { config: other });
    assert!(matches!(r, Response::Error(ref e) if e.code == ErrorCode::ShuttingDown), "{r:?}");
    assert_eq!(rec.status().settings, before, "a refused start must not change the settings");
    drop(rec);
}

/// Store I/O that blocks every append while its gate is closed: a writer stuck on a slow disk.
#[derive(Debug)]
struct GateIo {
    inner: hypsicare_store::io::RealIo,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

struct GateSegment {
    inner: Box<dyn hypsicare_store::io::SegmentFile>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl GateSegment {
    fn wait(&self) {
        while self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl hypsicare_store::io::SegmentFile for GateSegment {
    fn append(&mut self, buf: &[u8]) -> std::io::Result<()> {
        self.wait();
        self.inner.append(buf)
    }
    fn sync_data(&mut self) -> std::io::Result<()> {
        self.wait();
        self.inner.sync_data()
    }
    fn truncate(&mut self, len: u64) -> std::io::Result<()> {
        self.inner.truncate(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.inner.len()
    }
}

impl hypsicare_store::io::StoreIo for GateIo {
    fn create_segment(&self, p: &std::path::Path) -> std::io::Result<Box<dyn hypsicare_store::io::SegmentFile>> {
        Ok(Box::new(GateSegment { inner: self.inner.create_segment(p)?, closed: Arc::clone(&self.closed) }))
    }
    fn open_segment(&self, p: &std::path::Path) -> std::io::Result<Box<dyn hypsicare_store::io::SegmentFile>> {
        Ok(Box::new(GateSegment { inner: self.inner.open_segment(p)?, closed: Arc::clone(&self.closed) }))
    }
    fn sync_dir(&self, d: &std::path::Path) -> std::io::Result<()> {
        self.inner.sync_dir(d)
    }
    fn write_atomic(&self, p: &std::path::Path, b: &[u8]) -> std::io::Result<()> {
        self.inner.write_atomic(p, b)
    }
    fn free_bytes(&self, d: &std::path::Path) -> std::io::Result<u64> {
        self.inner.free_bytes(d)
    }
}

#[test]
fn a_change_the_writer_never_received_is_deferred_and_rolled_back_not_reported_applied() {
    let _g = serial();
    let env = TestEnv::new();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let io = Arc::new(GateIo { inner: hypsicare_store::io::RealIo, closed: Arc::clone(&closed) });
    let mut o = env.options();
    o.store = Some(hypsicare_store::Store::new(&env.paths).with_io(io));
    let rec = Recorder::start(o).expect("start");
    wait_until("first sample", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });
    closed.store(true, std::sync::atomic::Ordering::SeqCst);
    // Fill the writer's queue while the disk is stuck.
    let mut accepted = 0;
    for i in 0..3000 {
        // Test records wait for room in the queue; annotations deliberately do not (they are admitted only while
        // half of the queue is free, see `annotations_never_fill_the_writer_queue`).
        let m = hypsicare_core::testing::TestMismatch {
            ts: hypsicare_core::Timestamp::new(1, 1),
            worker: 0,
            location: format!("fill {i}"),
            expected: "a".into(),
            actual: "b".into(),
            detail: String::new(),
        };
        match rec.dispatch(Request::TestRecord(hypsicare_core::Record::TestMismatch {
            run: hypsicare_core::testing::TestRunId("fill".into()),
            m,
        })) {
            Response::Ok { .. } => accepted += 1,
            _ => break,
        }
    }
    assert!(accepted > 500, "the queue accepted only {accepted} records");
    let before = rec.status().settings;
    let r = rec.dispatch(Request::SetConfig {
        patch: ConfigPatch {
            record_metrics: Some(false),
            max_session_bytes: Some(Some(1 << 20)),
            ..ConfigPatch::default()
        },
    });
    let Response::ConfigApplied(rep) = r else { panic!("{r:?}") };
    assert!(rep.applied.is_empty(), "nothing reached the writer, yet applied = {:?}", rep.applied);
    assert!(rep.deferred.iter().any(|d| d.starts_with("record_metrics")), "{rep:?}");
    assert!(rep.deferred.iter().any(|d| d.starts_with("max_session_bytes")), "{rep:?}");
    let after = rec.status().settings;
    assert_eq!(after.recorder.record_metrics, before.recorder.record_metrics, "the stored setting was rolled back");
    assert_eq!(after.recorder.max_session_bytes, before.recorder.max_session_bytes);
    closed.store(false, std::sync::atomic::Ordering::SeqCst);
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");
}

/// Regression for the suspected sampling stall: annotations are control-plane traffic and must never fill the
/// writer queue (they are refused as `Busy` once half of it is taken, so a sample never waits behind them) and
/// never use up the room a byte cap leaves for metrics.
#[test]
fn annotations_never_fill_the_writer_queue() {
    let _g = serial();
    let env = TestEnv::new();
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let io = Arc::new(GateIo { inner: hypsicare_store::io::RealIo, closed: Arc::clone(&closed) });
    let mut o = env.options();
    o.store = Some(hypsicare_store::Store::new(&env.paths).with_io(io));
    let rec = Recorder::start(o).expect("start");
    wait_until("first sample", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });
    closed.store(true, std::sync::atomic::Ordering::SeqCst);
    let (mut accepted, mut refused) = (0, 0);
    let t = Instant::now();
    for i in 0..3000 {
        match rec.dispatch(Request::Annotate { text: format!("flood {i}") }) {
            Response::Ok { .. } => accepted += 1,
            Response::Error(e) => {
                assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
                refused += 1;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(t.elapsed() < Duration::from_secs(2), "annotations must fail fast, not wait: {:?}", t.elapsed());
    assert!(accepted <= 600 && refused > 2000, "accepted {accepted}, refused {refused}");
    closed.store(false, std::sync::atomic::Ordering::SeqCst);
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");
}

/// Regression for the suspected sampling stall (the 60 s soak): annotations filled the session's byte cap in
/// about 12 s, the store went `Stopped(SessionCap)` and no sample was recorded for the rest of the session.
/// Annotations are now admitted only up to three quarters of the cap, and the samples keep coming.
#[test]
fn an_annotation_flood_cannot_use_up_the_cap_that_metrics_need() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    wait_until("first sample", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });
    let cap: u64 = 256 * 1024;
    let r = rec.dispatch(Request::SetConfig {
        patch: ConfigPatch { max_session_bytes: Some(Some(cap)), ..ConfigPatch::default() },
    });
    assert!(matches!(r, Response::ConfigApplied(_)), "{r:?}");
    let filler = "x".repeat(1000);
    let (mut accepted, mut refused) = (0_u32, 0_u32);
    for i in 0..1000 {
        match rec.dispatch(Request::Annotate { text: format!("flood {i} {filler}") }) {
            Response::Ok { .. } => accepted += 1,
            Response::Error(e) => {
                assert_eq!(e.code, ErrorCode::Busy, "{e:?}");
                assert!(e.message.contains("budget") || e.message.contains("busy"), "{e:?}");
                refused += 1;
            }
            other => panic!("{other:?}"),
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(refused > 0, "1000 KB of annotations went into a {cap} B session: accepted {accepted}");
    let st = rec.status();
    let s = st.session.as_ref().expect("session");
    let bytes = s.session_bytes.value().copied().unwrap_or(0);
    assert!(bytes < cap, "the session reached its cap ({bytes} of {cap} B) although annotations were refused earlier");
    assert!(s.degradations.iter().any(|d| d.contains("annotations are no longer admitted")), "{:?}", s.degradations);
    assert!(!s.degradations.iter().any(|d| d.contains("metrics are not recorded")), "{:?}", s.degradations);
    // sampling goes on after the flood
    let before = s.last_sample.value().map(|t| t.wall_ms);
    wait_until("a newer sample", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().map(|t| t.wall_ms) > before)
    });
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");
}
