//! The real `hypsicared` binary as a child process: clean stop, signals, hard kill and restart, the
//! detached start, and recovery of a store whose writer is killed in the middle of heavy appends.
//!
//! Everything lives under a temporary `HYPSICARE_HOME`. The daemons run with `--no-events --no-services
//! --no-inventory` so they read nothing from the machine's journal, services or hardware tools.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{all_records, open, sessions};
use hypsicare_core::{
    BootId, EndReason, Event, EventOrigin, EventSource, HostIdent, Paths, Record, RecorderConfig, Severity, SysRoot,
    Timestamp,
};
use hypsicare_recorder::client::{DaemonProbe, RecorderClient, probe};
use hypsicare_recorder::spawn::{SpawnOptions, SpawnOutcome, spawn_detached};
use hypsicare_recorder::status::Status;
use hypsicare_store::{NewSession, SessionState, SessionWriter, Store, WriterConfig};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_hypsicared");

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A temporary home that is short enough for a unix socket path.
fn home() -> tempfile::TempDir {
    let d = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").expect("tempdir");
    Paths::under(d.path()).ensure_dirs().expect("dirs");
    d
}

fn base_args() -> Vec<&'static str> {
    vec![
        "run",
        "--collectors",
        "cpu,memory",
        "--no-events",
        "--no-services",
        "--no-inventory",
        "--interval",
        "250ms",
        "--checkpoint",
        "1",
    ]
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    c.args(args).env("HYPSICARE_HOME", home).env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    c
}

fn start_daemon(home: &Path) -> Child {
    let log = std::fs::OpenOptions::new().create(true).append(true).open(home.join("child.log")).unwrap();
    let log2 = log.try_clone().unwrap();
    let mut child =
        command(home, &base_args()).stdin(Stdio::null()).stdout(log).stderr(log2).spawn().expect("spawn hypsicared");
    let paths = Paths::under(home);
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            panic!(
                "daemon exited early with {st}: {}",
                std::fs::read_to_string(home.join("child.log")).unwrap_or_default()
            );
        }
        if let DaemonProbe::Running(s) = probe(&paths)
            && s.session.is_some()
        {
            return child;
        }
        assert!(Instant::now() < end, "daemon did not become ready");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn status(home: &Path) -> Status {
    match probe(&Paths::under(home)) {
        DaemonProbe::Running(s) => *s,
        other => panic!("daemon not running: {other:?}"),
    }
}

fn wait_exit(child: &mut Child, secs: u64) -> std::process::ExitStatus {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        assert!(Instant::now() < end, "process did not exit");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

fn store_of(home: &Path) -> Store {
    Store::new(&Paths::under(home))
}

fn signal(child: &Child, sig: &str) {
    let ok = Command::new("kill").arg(format!("-{sig}")).arg(child.id().to_string()).status().expect("kill").success();
    assert!(ok, "kill -{sig} {}", child.id());
}

/// Let the daemon record a few samples and at least two checkpoints.
fn let_it_record(home: &Path) {
    wait_for("samples and checkpoints", 10, || {
        let s = status(home);
        s.session.is_some_and(|x| x.checkpoints.value().is_some_and(|n| *n >= 2) && x.last_sample.value().is_some())
    });
}

#[test]
fn version_help_and_bad_arguments() {
    let _g = serial();
    let h = home();
    let out = command(h.path(), &["--version"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("hypsicared "));
    let out = command(h.path(), &["--help"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("--detach"));
    let out = command(h.path(), &["--frobnicate"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = command(h.path(), &["run", "--interval", "1ms"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "an interval below the minimum is a usage error");
    // Nothing was started by any of this.
    assert!(matches!(probe(&Paths::under(h.path())), DaemonProbe::NotRunning));
}

#[test]
fn status_and_stop_without_a_daemon() {
    let _g = serial();
    let h = home();
    let out = command(h.path(), &["status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("not running"));
    let out = command(h.path(), &["stop"]).output().unwrap();
    assert!(out.status.success(), "stopping nothing is not an error");
}

#[test]
fn once_writes_a_complete_session_and_exits() {
    let _g = serial();
    let h = home();
    let out = command(h.path(), &["run", "--once", "--collectors", "cpu,memory", "--no-inventory", "--no-events"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    assert_eq!(report["clean_end"], true, "{report}");
    assert!(report["metrics"].as_u64().unwrap() > 0, "{report}");
    let store = store_of(h.path());
    let all = sessions(&store);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state(), SessionState::EndedCleanly(EndReason::CleanStop));
    assert!(matches!(probe(&Paths::under(h.path())), DaemonProbe::NotRunning), "no daemon left behind");
}

#[test]
fn once_with_the_real_inventory_stores_a_snapshot_on_this_machine() {
    let _g = serial();
    let h = home();
    // The packaging smoke test as shipped: inventory on (it runs the real read-only inventory tools).
    let out = command(h.path(), &["run", "--once", "--collectors", "cpu,memory", "--no-events"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json report");
    assert_eq!(report["inventory"], true, "inventory was not stored: {report}");
    assert!(report["inventory_error"].is_null(), "{report}");
    assert_eq!(report["clean_end"], true, "{report}");
    let store = store_of(h.path());
    let info = &sessions(&store)[0];
    let recs = all_records(&open(&store, &info.id));
    assert_eq!(recs.iter().filter(|r| matches!(r, Record::Inventory(_))).count(), 1, "one inventory record");
    assert!(matches!(probe(&Paths::under(h.path())), DaemonProbe::NotRunning));
}

#[test]
fn stop_command_ends_the_session_cleanly() {
    let _g = serial();
    let h = home();
    let mut child = start_daemon(h.path());
    let_it_record(h.path());
    let out = command(h.path(), &["status"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Recording"));
    let out = command(h.path(), &["stop"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(wait_exit(&mut child, 10).success());
    let store = store_of(h.path());
    let all = sessions(&store);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state(), SessionState::EndedCleanly(EndReason::CleanStop));
    assert!(!Paths::under(h.path()).recorder_socket().exists());
}

#[test]
fn second_instance_is_refused_with_exit_code_3() {
    let _g = serial();
    let h = home();
    let mut first = start_daemon(h.path());
    let out = command(h.path(), &base_args()).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already running"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The first one is untouched.
    assert_eq!(status(h.path()).pid, first.id());
    signal(&first, "TERM");
    assert!(wait_exit(&mut first, 10).success());
}

#[test]
fn sigterm_ends_the_session_with_reason_signal() {
    let _g = serial();
    let h = home();
    let mut child = start_daemon(h.path());
    let_it_record(h.path());
    signal(&child, "TERM");
    let st = wait_exit(&mut child, 10);
    assert!(st.success(), "{st}");
    let store = store_of(h.path());
    let info = &sessions(&store)[0];
    // On a machine that is shutting down the reason is `Shutdown`; this test machine is not.
    assert_eq!(info.state(), SessionState::EndedCleanly(EndReason::Signal));
    let reader = open(&store, &info.id);
    assert_eq!(reader.clean_end(), Some(EndReason::Signal));
}

#[test]
fn sigkill_leaves_an_unterminated_session_that_a_restart_reports_but_never_calls_a_crash() {
    let _g = serial();
    let h = home();
    let mut child = start_daemon(h.path());
    let_it_record(h.path());
    std::thread::sleep(Duration::from_millis(1300));
    let killed_at = Timestamp::now();
    child.kill().unwrap(); // SIGKILL
    let _ = wait_exit(&mut child, 5);

    let store = store_of(h.path());
    let all = sessions(&store);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state(), SessionState::Unterminated, "{:?}", all[0].state());
    let first_id = all[0].id.clone();
    let reader = open(&store, &first_id);
    assert_eq!(reader.clean_end(), None);
    let last = reader.last_sample_time().expect("samples were recorded");
    let lag_ms = killed_at.wall_delta_ms(&last);
    // Checkpoint period 1 s: what was sampled before the kill is within one period of it.
    assert!((-250..1000).contains(&lag_ms), "the last sample is {lag_ms} ms older than the kill");
    assert_eq!(reader.recovery().corrupt_regions, 0);

    // Restart (the lock and the stale socket file are left over from the killed process).
    let mut second = start_daemon(h.path());
    let_it_record(h.path());
    let st = status(h.path());
    let prev = st.previous_session.as_ref().expect("the unterminated session is reported");
    assert_eq!(prev.id, first_id);
    assert!(prev.last_sample_ms.value().is_some());
    assert!(prev.note.contains("does not show"), "the wording states what it does not prove: {}", prev.note);
    assert!(!prev.note.to_lowercase().starts_with("the system crashed"), "never asserts a crash: {}", prev.note);
    let current = st.session.as_ref().expect("a new session").id.clone();
    assert_ne!(current, first_id);

    let mut c = RecorderClient::connect_paths(&Paths::under(h.path())).unwrap();
    c.shutdown().unwrap();
    assert!(wait_exit(&mut second, 10).success());
    let all = sessions(&store);
    assert_eq!(all.len(), 2);
    assert!(all.iter().any(|i| i.id == first_id && i.state() == SessionState::Unterminated));
    assert!(all.iter().any(|i| i.id == current && i.state() == SessionState::EndedCleanly(EndReason::CleanStop)));
}

#[test]
fn detach_starts_a_daemon_in_its_own_session_and_stop_ends_it() {
    let _g = serial();
    let h = home();
    let mut args = base_args();
    args.insert(1, "--detach");
    let out = command(h.path(), &args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let st = status(h.path());
    let pid = st.pid;
    assert_ne!(pid, std::process::id());
    // setsid: the daemon leads a session of its own that is not ours.
    let sid_of = |pid: &str| -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let rest = stat.rsplit_once(')').unwrap().1;
        rest.split_whitespace().nth(3).unwrap().parse().unwrap() // after the name: state ppid pgrp session
    };
    let mine = sid_of("self");
    let theirs = sid_of(&pid.to_string());
    assert_ne!(theirs, mine, "the daemon must not share our session");
    assert_eq!(theirs, u64::from(pid), "the daemon is its own session leader");
    assert!(Paths::under(h.path()).state_dir().join("hypsicared.log").exists());

    // A second --detach finds the first and starts nothing.
    let out = command(h.path(), &args).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("already running"));
    assert_eq!(status(h.path()).pid, pid);

    let out = command(h.path(), &["stop"]).output().unwrap();
    assert!(out.status.success());
    wait_for("the daemon to be gone", 10, || !Path::new(&format!("/proc/{pid}")).exists());
    let store = store_of(h.path());
    assert_eq!(sessions(&store)[0].state(), SessionState::EndedCleanly(EndReason::CleanStop));
}

#[test]
fn spawn_detached_from_the_library_is_idempotent() {
    let _g = serial();
    let h = home();
    let paths = Paths::under(h.path());
    let opts = SpawnOptions {
        exe: Some(BIN.into()),
        extra_args: base_args()[1..].iter().map(ToString::to_string).collect(),
        env: vec![("HYPSICARE_HOME".into(), h.path().display().to_string())],
        ready_timeout: Duration::from_secs(10),
    };
    let first = spawn_detached(&paths, &opts).expect("spawn");
    let SpawnOutcome::Started { pid, log } = first else { panic!("expected a new daemon, got {first:?}") };
    assert!(log.exists());
    assert_eq!(spawn_detached(&paths, &opts).expect("again"), SpawnOutcome::AlreadyRunning);
    let mut c = RecorderClient::connect_paths(&paths).unwrap();
    assert_eq!(c.status().unwrap().pid, pid);
    c.shutdown().unwrap();
    wait_for("exit", 10, || !Path::new(&format!("/proc/{pid}")).exists());
}

// ---- kill during heavy appends -------------------------------------------------------------------------

const APPENDER_ENV: &str = "HYPSICARE_TEST_APPENDER_HOME";

fn writer_config() -> WriterConfig {
    WriterConfig {
        segment_bytes: 256 * 1024, // rotate often, so kills also land around rotations and index files
        checkpoint_interval: Duration::from_secs(3600),
        ..WriterConfig::default()
    }
}

fn numbered_event(i: u64) -> Record {
    let mut message = format!("{i:010}|");
    message.push_str(&"p".repeat(300 + usize::try_from(i % 7).unwrap() * 150));
    Record::Event(Event::new(
        Timestamp::now(),
        Severity::Info,
        EventSource::Recorder,
        message,
        EventOrigin::new("test", format!("n{i}")),
    ))
}

/// Not a test of its own: when the parent test re-runs this binary with the environment variable set, this
/// function is the child that appends records until it is killed. Without the variable it does nothing.
#[test]
fn appender_child() {
    let Some(dir) = std::env::var_os(APPENDER_ENV) else { return };
    let paths = Paths::under(dir);
    let store = Store::new(&paths);
    let root = SysRoot::real();
    let mut w: SessionWriter = store
        .create_session(
            NewSession {
                session: None,
                boot_id: BootId::read(&root).value().cloned().unwrap_or_else(|| BootId("0".repeat(32))),
                ts: Timestamp::now(),
                app_version: "test".into(),
                host: HostIdent::detect(&root),
                recorder_config: RecorderConfig::default(),
            },
            writer_config(),
        )
        .expect("create");
    // The harness has just printed "test appender_child ... " without a newline.
    println!("\nready {}", w.id().as_str());
    let mut n = 0_u64;
    let mut bytes = 0_u64;
    // Bounded: about 2 MiB, then idle until killed.
    while bytes < 2 * 1024 * 1024 {
        for _ in 0..40 {
            let r = numbered_event(n);
            w.append(&r).expect("append");
            n += 1;
            bytes += 600;
        }
        w.checkpoint().expect("checkpoint");
        println!("ckpt {n}");
        std::thread::sleep(Duration::from_millis(2));
    }
    println!("done {n}");
    std::thread::sleep(Duration::from_secs(30));
}

struct Appender {
    child: Child,
    last_ckpt: Arc<AtomicU64>,
    ready: Arc<Mutex<Option<String>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

fn start_appender(home: &Path) -> Appender {
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .args(["appender_child", "--exact", "--nocapture", "--test-threads=1"])
        .env(APPENDER_ENV, home)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn appender");
    let out = child.stdout.take().unwrap();
    let last_ckpt = Arc::new(AtomicU64::new(0));
    let ready = Arc::new(Mutex::new(None));
    let (lc, rd) = (Arc::clone(&last_ckpt), Arc::clone(&ready));
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some(id) = line.strip_prefix("ready ") {
                *rd.lock().unwrap() = Some(id.to_string());
            } else if let Some(n) = line.strip_prefix("ckpt ") {
                lc.store(n.trim().parse().unwrap_or(0), Ordering::SeqCst);
            }
        }
    });
    Appender { child, last_ckpt, ready, reader: Some(reader) }
}

impl Appender {
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

#[test]
fn killing_the_writer_during_heavy_appends_never_corrupts_the_store() {
    let _g = serial();
    let iterations = 24;
    let mut resumed = 0;
    for i in 0..iterations {
        let h = home();
        let mut a = start_appender(h.path());
        wait_for("appender ready", 20, || a.ready.lock().unwrap().is_some() && a.last_ckpt.load(Ordering::SeqCst) > 0);
        // Vary where in the write/checkpoint/rotation cycle the kill lands.
        std::thread::sleep(Duration::from_millis(5 + (i * 37) % 220));
        a.kill();
        let reported = a.last_ckpt.load(Ordering::SeqCst);
        let id = hypsicare_core::SessionId(a.ready.lock().unwrap().clone().unwrap());

        let store = store_of(h.path());
        let info = store.list_sessions().unwrap().into_iter().find(|s| s.id == id).expect("the session is listed");
        assert_eq!(info.state(), SessionState::Unterminated, "iteration {i}");

        let reader = open(&store, &id);
        let rep = reader.recovery();
        assert_eq!(rep.corrupt_regions, 0, "iteration {i}: {rep:?}");
        assert_eq!(rep.undecodable_frames, 0, "iteration {i}: {rep:?}");
        assert!(rep.torn_bytes < 8 * 1024, "iteration {i}: at most one torn frame, got {rep:?}");
        let numbers: Vec<u64> = all_records(&reader)
            .into_iter()
            .filter_map(|r| match r {
                Record::Event(e) if e.origin.locator.starts_with('n') => e.origin.locator[1..].parse().ok(),
                _ => None,
            })
            .collect();
        // Strictly consecutive from zero: nothing in the middle is missing, only a tail can be lost.
        assert!(numbers.iter().copied().eq(0..numbers.len() as u64), "iteration {i}: records are not a prefix");
        // Everything up to the last checkpoint the child reported survives a process kill.
        assert!(
            numbers.len() as u64 >= reported,
            "iteration {i}: {} records, checkpoint said {reported}",
            numbers.len()
        );

        if i % 2 == 1 {
            // The session can be resumed and ended cleanly after the kill.
            let boot = reader.boot_ids().into_iter().next().unwrap_or_else(|| BootId("0".repeat(32)));
            drop(reader);
            let mut w = SessionWriter::open_append(&store, &id, boot, writer_config()).expect("resume");
            w.append(&numbered_event(numbers.len() as u64)).expect("append after resume");
            w.finish(EndReason::CleanStop).expect("finish");
            let after = store.list_sessions().unwrap().into_iter().find(|s| s.id == id).unwrap();
            assert_eq!(after.state(), SessionState::EndedCleanly(EndReason::CleanStop), "iteration {i}");
            resumed += 1;
        }
    }
    assert_eq!(resumed, iterations / 2);
}

// ---- kill the real daemon during heavy appends, again and again -----------------------------------------

/// Floods the daemon with annotations (each is an event the daemon's writer thread appends) until the
/// connection breaks, which is what the kill does.
fn start_flood(home: &Path, tag: usize) -> std::thread::JoinHandle<u64> {
    let paths = Paths::under(home);
    std::thread::spawn(move || {
        let Ok(mut c) = RecorderClient::connect_paths(&paths) else { return 0 };
        let mut n = 0_u64;
        loop {
            let text = format!("flood {tag} {n:08} {}", "q".repeat(200 + usize::try_from(n % 5).unwrap() * 100));
            if c.annotate(&text).is_err() {
                return n;
            }
            n += 1;
            std::thread::sleep(Duration::from_millis(2)); // a few hundred records a second, 250 B to 650 B each
        }
    })
}

/// The annotation numbers a session holds for one tag.
fn flood_numbers(recs: &[Record], tag: usize) -> Vec<u64> {
    let prefix = format!("flood {tag} ");
    recs.iter()
        .filter_map(|r| match r {
            Record::Event(e) => e.message.strip_prefix(&prefix)?.split(' ').next()?.parse().ok(),
            _ => None,
        })
        .collect()
}

#[test]
fn killing_the_real_daemon_during_heavy_appends_twenty_times_always_recovers() {
    let _g = serial();
    let h = home();
    let store = store_of(h.path());
    let iterations = 20;
    let mut killed_ids: Vec<hypsicare_core::SessionId> = Vec::new();
    for i in 0..iterations {
        let mut daemon = start_daemon(h.path());
        let st = status(h.path());
        let id = st.session.as_ref().expect("a session").id.clone();
        if let Some(prev) = killed_ids.last() {
            // Every restart names the session that was killed just before, and starts a new one.
            let p = st.previous_session.as_ref().expect("the killed session is reported");
            assert_eq!(&p.id, prev, "iteration {i}");
            assert_ne!(&id, prev);
            assert!(p.note.contains("does not show"), "{}", p.note);
        } else {
            assert!(st.previous_session.is_none());
        }
        let flood = start_flood(h.path(), i);
        // Vary where in the append/checkpoint cycle the kill lands (checkpoint period 1 s).
        std::thread::sleep(Duration::from_millis(40 + u64::try_from((i * 97) % 1100).unwrap()));
        let killed_at = Timestamp::now();
        daemon.kill().unwrap();
        let _ = wait_exit(&mut daemon, 5);
        let sent = flood.join().unwrap();
        assert!(sent > 0, "iteration {i}: the flood never reached the daemon");

        let info = store.list_sessions().unwrap().into_iter().find(|s| s.id == id).expect("listed");
        assert_eq!(info.state(), SessionState::Unterminated, "iteration {i}");
        let reader = open(&store, &id);
        let rep = reader.recovery();
        assert_eq!(rep.corrupt_regions, 0, "iteration {i}: {rep:?}");
        assert_eq!(rep.undecodable_frames, 0, "iteration {i}: {rep:?}");
        assert!(rep.torn_bytes < 16 * 1024, "iteration {i}: at most one torn frame, got {rep:?}");
        let recs = all_records(&reader);
        assert!(matches!(recs.first(), Some(Record::SessionStart { .. })), "iteration {i}");
        // One writer thread appends in arrival order: what survived is a gapless prefix of what was sent.
        let nums = flood_numbers(&recs, i);
        assert!(nums.iter().copied().eq(0..nums.len() as u64), "iteration {i}: annotations are not a prefix");
        if let Some(last) = reader.last_sample_time() {
            let lag = killed_at.wall_delta_ms(&last);
            assert!(lag < 1500, "iteration {i}: the last sample is {lag} ms older than the kill");
        }
        killed_ids.push(id);
    }
    // After all that: every killed session is still readable and unterminated, and the daemon ends cleanly.
    let mut last = start_daemon(h.path());
    let all = sessions(&store);
    assert_eq!(all.len(), iterations + 1);
    for id in &killed_ids {
        let info = all.iter().find(|s| &s.id == id).expect("kept");
        assert_eq!(info.state(), SessionState::Unterminated);
        assert_eq!(open(&store, id).recovery().corrupt_regions, 0);
    }
    let out = command(h.path(), &["stop"]).output().unwrap();
    assert!(out.status.success());
    assert!(wait_exit(&mut last, 10).success());
}
