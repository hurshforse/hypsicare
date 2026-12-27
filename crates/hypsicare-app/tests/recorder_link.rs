//! The real recorder link against a real `hypsicared` child process.
//!
//! Hermetic: everything lives under a temporary `HYPSICARE_HOME` (short, under `/tmp`, so the socket path
//! fits), the daemon runs with `--no-events --no-services --no-inventory` and only the cpu and memory
//! collectors, so it reads nothing from the machine's journal, services or hardware tools. The test
//! drives the app's [`RealRecorder`] through start, status, a forwarded test record, an annotation and
//! stop, then reads the session back from the store.
//!
//! The daemon binary is built on demand when `cargo test -p hypsicare-app` did not build it (a binary of
//! another package is not built for an integration test).

use hypsicare_app::services::recorder::{RealRecorder, RealRecorderOptions, RecorderLink, RecorderStatus};
use hypsicare_core::{
    CancelToken, EndReason, Paths, Record, TestKind, TestProgress, TestResult, TestRunId, TestSpec, Timestamp, Verdict,
};
use hypsicare_recorder::client::RecorderClient;
use hypsicare_store::{KindSet, Store};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The profile directory (`.../target/debug`) of a test executable in `<profile>/deps/` or, since cargo's newer
/// build directory layout, in `<profile>/build/<crate>/<hash>/out/`.
fn profile_dir_of(exe: &Path) -> Option<&Path> {
    let dir = exe.parent()?;
    if dir.ends_with("deps") {
        return dir.parent();
    }
    let build = dir.ancestors().nth(3)?;
    (dir.ends_with("out") && build.ends_with("build")).then(|| build.parent())?
}

/// `hypsicared` in the profile directory of this test executable. It is always (re)built first (a no-op when fresh):
/// a leftover binary from an older protocol would otherwise fail this test for no reason in the code under test.
fn daemon_binary() -> PathBuf {
    let exe = std::env::current_exe().expect("test exe");
    let profile_dir = profile_dir_of(&exe).unwrap_or_else(|| panic!("unexpected test layout: {exe:?}"));
    let bin = profile_dir.join("hypsicared");
    {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut c = Command::new(cargo);
        c.args(["build", "-p", "hypsicare-recorder", "--bin", "hypsicared"]);
        if profile_dir.file_name().is_some_and(|n| n == "release") {
            c.arg("--release");
        }
        if let Some(target) = profile_dir.parent() {
            c.arg("--target-dir").arg(target);
        }
        c.current_dir(env!("CARGO_MANIFEST_DIR"));
        let status = c.status().expect("run cargo build");
        assert!(status.success(), "building hypsicared failed");
    }
    assert!(bin.exists(), "no hypsicared at {}", bin.display());
    bin
}

fn wait_for(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

/// Stops the daemon whatever happens to the test.
struct Cleanup(Paths);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(mut c) = RecorderClient::connect_paths(&self.0) {
            let _ = c.shutdown();
        }
    }
}

fn test_records(run: &str) -> [Record; 3] {
    let id = TestRunId(run.into());
    let spec = TestSpec::new(TestKind::CpuBench, "recorder link test");
    [
        Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: Timestamp::now() },
        Record::TestProgress(TestProgress {
            run: id.clone(),
            ts: Timestamp::now(),
            fraction: Some(0.5),
            phase: "half".into(),
            errors: 0,
            metrics: vec![("ops".into(), 10.0)],
        }),
        Record::TestFinished(TestResult::with_verdict(
            id,
            spec,
            Timestamp::now(),
            Timestamp::now(),
            Verdict::CompletedNoErrors,
        )),
    ]
}

#[test]
fn the_real_link_starts_a_daemon_records_forwards_annotates_and_stops() {
    let _g = serial();
    let dir = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    std::fs::write(
        paths.config_file(),
        "[recorder]\ninterval_ms = 250\ncheckpoint_secs = 1\ncollectors = [\"cpu\", \"memory\"]\n",
    )
    .expect("config");

    let opts = RealRecorderOptions {
        exe: Some(daemon_binary()),
        extra_args: ["--no-events", "--no-services", "--no-inventory"].map(String::from).to_vec(),
        ..RealRecorderOptions::default()
    };
    let link = RealRecorder::with_options(paths.clone(), opts);
    let _cleanup = Cleanup(paths.clone());

    // no daemon yet: the link says "not recording", it does not invent a failure
    assert_eq!(link.status(), RecorderStatus::NotRecording);
    assert!(link.detail().is_none());
    assert!(link.annotate("too early").is_err(), "an annotation with no recorder is refused, not lost silently");

    // start: spawns the detached daemon, then StartRecording with the configured values
    link.start_recording().expect("start recording");
    wait_for("the status to show recording", 10, || matches!(link.status(), RecorderStatus::Recording { .. }));
    let RecorderStatus::Recording { session, .. } = link.status() else { unreachable!() };
    let detail = link.detail().expect("the daemon's own status is cached");
    assert_eq!(detail.settings.recorder.metrics_interval_ms, 250, "the configured interval reached the daemon");
    assert!(link.start_recording().is_ok(), "starting again while recording is not an error");

    // a second start of the link finds the same daemon instead of spawning another
    let pid = detail.pid;
    assert_eq!(link.detail().map(|d| d.pid), Some(pid));

    // forwarded test records, in order, through the bounded queue
    for r in test_records("link-run-1") {
        link.test_record(r).expect("queued");
    }
    assert!(link.flush_test_records(Duration::from_secs(5)), "the queue drains");
    let stats = link.forward_stats();
    assert_eq!(
        (stats.queued, stats.sent, stats.failed, stats.dropped),
        (3, 3, 0, 0),
        "{:?}",
        link.last_forward_error()
    );

    link.annotate("note from the link test").expect("annotate");

    wait_for("some metrics", 10, || {
        RecorderClient::connect_paths(&paths)
            .ok()
            .and_then(|mut c| c.status().ok())
            .and_then(|s| s.session)
            .is_some_and(|s| s.records_by_kind.iter().any(|(k, n)| k == "metrics" && *n >= 2))
    });

    link.stop_recording().expect("stop recording");
    wait_for("the status to show not recording", 10, || link.status() == RecorderStatus::NotRecording);
    assert!(link.stop_recording().is_ok(), "stopping when nothing records is not an error");

    // what the store holds
    let store = Store::new(&paths);
    let sessions = store.list_sessions().expect("list sessions");
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0].id, session);
    let reader = store.open_session_with(&session, &CancelToken::new()).expect("open session");
    assert_eq!(reader.clean_end(), Some(EndReason::CleanStop), "stop ended the session cleanly");
    let records: Vec<Record> = reader.records(None, KindSet::ALL).map(|r| r.expect("readable").record).collect();
    let kinds: Vec<&str> = records.iter().map(Record::kind_name).collect();
    let pos = |name: &str| kinds.iter().position(|k| *k == name);
    let (started, progress, finished) = (pos("test_started"), pos("test_progress"), pos("test_finished"));
    assert!(
        started.is_some() && progress.is_some() && finished.is_some(),
        "the forwarded test records are in the session: {kinds:?}"
    );
    assert!(started < progress && progress < finished, "and in the order they were sent: {kinds:?}");
    assert!(kinds.contains(&"metrics"), "{kinds:?}");
    let notes: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Event(e) if e.component.as_deref() == Some("annotation") => Some(e.message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("note from the link test"));
}

/// Regression: with "Start recording too" the test starts in the same moment as the recording, so its
/// `TestStarted` reaches the link while no daemon runs and no session is open. It must be kept and
/// delivered once the recording is open (it is what lets the next start find an unfinished test).
#[test]
fn records_queued_before_the_recording_opens_are_delivered_in_order_once_it_does() {
    let _g = serial();
    let dir = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    std::fs::write(
        paths.config_file(),
        "[recorder]\ninterval_ms = 250\ncheckpoint_secs = 1\ncollectors = [\"cpu\", \"memory\"]\n",
    )
    .expect("config");
    let opts = RealRecorderOptions {
        exe: Some(daemon_binary()),
        extra_args: ["--no-events", "--no-services", "--no-inventory"].map(String::from).to_vec(),
        ..RealRecorderOptions::default()
    };
    let link = RealRecorder::with_options(paths.clone(), opts);
    let _cleanup = Cleanup(paths.clone());
    assert_eq!(link.status(), RecorderStatus::NotRecording);

    // the records first (no daemon, not recording) ...
    for r in test_records("early-run") {
        link.test_record(r).expect("queued");
    }
    // ... then the recording
    link.start_recording().expect("start recording");
    wait_for("the status to show recording", 10, || matches!(link.status(), RecorderStatus::Recording { .. }));
    assert!(link.flush_test_records(Duration::from_secs(20)), "the queue drains");
    let stats = link.forward_stats();
    assert_eq!((stats.sent, stats.failed, stats.dropped), (3, 0, 0), "{:?}", link.last_forward_error());
    let RecorderStatus::Recording { session, .. } = link.status() else { unreachable!() };
    link.stop_recording().expect("stop recording");
    wait_for("not recording", 10, || link.status() == RecorderStatus::NotRecording);

    let store = Store::new(&paths);
    let reader = store.open_session_with(&session, &CancelToken::new()).expect("open session");
    let kinds: Vec<String> =
        reader.records(None, KindSet::ALL).map(|r| r.expect("readable").record.kind_name().to_string()).collect();
    let pos = |name: &str| kinds.iter().position(|k| k == name);
    let (a, b, c) = (pos("test_started"), pos("test_progress"), pos("test_finished"));
    assert!(a.is_some() && b.is_some() && c.is_some(), "{kinds:?}");
    assert!(a < b && b < c, "{kinds:?}");
}

#[test]
fn a_missing_daemon_binary_is_reported_as_unreachable_with_the_reason() {
    let _g = serial();
    let dir = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").expect("tempdir");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("dirs");
    let opts = RealRecorderOptions {
        exe: Some(PathBuf::from("/nonexistent/hypsicared")),
        ready_timeout: Duration::from_secs(1),
        ..RealRecorderOptions::default()
    };
    let link = RealRecorder::with_options(paths, opts);
    let RecorderStatus::Unreachable { reason } = link.status() else { panic!("{:?}", link.status()) };
    assert!(reason.contains("hypsicared"), "{reason}");
    let err = link.start_recording().expect_err("nothing to start");
    assert!(err.to_string().contains("hypsicared"), "{err}");
}
