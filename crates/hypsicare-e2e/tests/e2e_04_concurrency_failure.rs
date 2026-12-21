//! CRITERION: "Tests are bounded and well behaved: combined CPU, RAM and storage load does not starve the recorder;
//! stopping a test releases its memory and its temp file and takes well under half a second; a panicking test is
//! one failed test, not a lost session; RAM tests keep their safety margin; a storage write test refuses a full
//! disk; a sensor that disappears mid-recording shows up as unavailable, never as zero."
//!
//! Evidence: real `hypsicared` children recording at 0.25 s, real engines run through `TestRunner` and forwarded
//! to the recorder the way the GUI does, injected `/proc/meminfo` and free-space values, and a fixture sysroot
//! with a deleted sensor file. Everything here stays inside 64 MiB of RAM and 16 MiB of temp files (all under
//! `/tmp`). Tests take a process-wide lock because they measure resident memory.
//!
//! DECISION on ARCHITECTURE section 9 ("routine workloads: at most 2 worker threads"): the scenarios "CPU + RAM +
//! storage together" and "stop one of them, the others continue" are about concurrency of three kinds of
//! test, so they need three runs at once, one worker thread each (3 in total, of which the storage run is
//! mostly blocked in I/O). Each such run is limited to a few seconds and the tests are serialised, so the
//! peak is 3 threads for a few seconds, never more. Every other test here stays at 2 or fewer. If that
//! exception is not wanted, section 9 must say what the combined-load scenario may use instead; the
//! scenarios cannot be expressed with fewer runs.
//! Run with `cargo test -p hypsicare-e2e --test e2e_04_concurrency_failure -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{
    BootId, CancelToken, DiagnosticTest, NullSink, Reading, Record, ResourceBudget, SysRoot, TestKind, TestResult,
    TestSink, TestSpec, Timestamp, Verdict,
};
use hypsicare_engines::ram::{RamParams, RamTest, plan_memory};
use hypsicare_engines::storage::StorageWriteTest;
use hypsicare_engines::{RunnerConfig, RunnerEvent, RunnerEvents, TestRunner};
use hypsicare_recorder::client::RecorderClient;
use serde_json::json;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const BOOT_A: &str = "0123456789abcdef0123456789abcdef";

fn runner_event_record(ev: &RunnerEvent) -> Option<Record> {
    Some(match ev {
        RunnerEvent::Started { run, spec } => {
            Record::TestStarted { run: run.clone(), spec: (**spec).clone(), ts: Timestamp::now() }
        }
        RunnerEvent::Progress(p) => Record::TestProgress(p.clone()),
        RunnerEvent::Mismatch { run, m } => Record::TestMismatch { run: run.clone(), m: m.clone() },
        RunnerEvent::Finished(r) => Record::TestFinished((**r).clone()),
        _ => return None,
    })
}

fn forward(events: &RunnerEvents, client: &mut RecorderClient) -> usize {
    let mut n = 0;
    for e in events.drain() {
        if let Some(r) = runner_event_record(&e) {
            client.test_record(r).expect("the recorder accepts test records");
            n += 1;
        }
    }
    n
}

fn budget(workers: usize, memory: Option<u64>, disk: Option<u64>) -> ResourceBudget {
    ResourceBudget { workers: Some(workers), memory_bytes: memory, disk_bytes: disk, intensity: 1.0 }
}

fn cpu_spec(secs: u64) -> TestSpec {
    let mut s = TestSpec::new(TestKind::CpuStress, "e2e combined cpu");
    s.params = json!({"kernels": ["sha256", "mersenne_ll"], "working_set": "small", "progress_interval_ms": 200});
    s.duration_limit = Some(Duration::from_secs(secs));
    s.budget = budget(1, None, None);
    s
}

fn ram_spec(secs: Option<u64>, mib: u64) -> TestSpec {
    let mut s = TestSpec::new(TestKind::Ram, "e2e combined ram");
    s.params = json!({"patterns": ["solid_0", "solid_1"], "mlock": false, "progress_interval_ms": 200, "threads": 1});
    if secs.is_none() {
        s.params["passes"] = json!(1_000_000);
    }
    s.duration_limit = secs.map(Duration::from_secs);
    s.budget = budget(1, Some(mib * MIB), None);
    s
}

fn write_spec(dir: &std::path::Path, mib: u64, patterns: usize) -> TestSpec {
    let mut s = TestSpec::new(TestKind::StorageWrite, "e2e combined storage write");
    let pats: Vec<&str> = ["random", "alternating", "zeros", "ones"].iter().copied().cycle().take(patterns).collect();
    s.params = json!({"dir": dir, "free_reserve_bytes": 0, "block_bytes": 65536, "patterns": pats, "direct_readback": false, "size_bytes": mib * MIB});
    s.budget = budget(1, None, Some(mib * MIB));
    s.duration_limit = Some(Duration::from_secs(30));
    s
}

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir_in("/tmp").unwrap()
}

#[test]
fn combined_cpu_ram_and_storage_load_does_not_starve_a_recorder_sampling_at_a_quarter_second() {
    let _g = serial();
    let home = Home::new();
    let mut d = Daemon::spawn(
        &home,
        &DaemonOpts { interval: "250ms", checkpoint_secs: 1, collectors: "cpu,memory", ..DaemonOpts::default() },
    );
    let mut client = d.client();
    std::thread::sleep(Duration::from_millis(1500)); // a quiet baseline first
    let wdir = temp_dir("e4w");
    let (runner, events) = TestRunner::new(RunnerConfig::default());
    let t_start = now_ms();
    let handles = [
        runner.start_spec(cpu_spec(3)).expect("cpu"),
        runner.start_spec(ram_spec(Some(3), 32)).expect("ram"),
        runner.start_spec(write_spec(wdir.path(), 8, 3)).expect("write"),
    ];
    assert_eq!(runner.active_runs().len(), 3, "three tests run at the same time");
    let begin = Instant::now();
    let mut forwarded = 0;
    while handles.iter().any(|h| !h.is_finished()) {
        forwarded += forward(&events, &mut client);
        assert!(begin.elapsed() < Duration::from_secs(40), "combined run did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
    forwarded += forward(&events, &mut client);
    let t_end = now_ms();
    let results: Vec<TestResult> = handles.iter().map(|h| h.wait()).collect();
    for r in &results {
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{}: {:?}", r.spec.name, r);
    }
    assert_eq!(std::fs::read_dir(wdir.path()).unwrap().count(), 0, "the write test left its temp file");
    std::thread::sleep(Duration::from_millis(1500)); // quiet again, so the tail of the load is inside the recording
    let daemon_rss = rss_kib_of(d.pid()).unwrap_or(0);
    d.stop_clean(&home);

    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let session = q.list_sessions().unwrap().pop().expect("session").id;
    let sq = q.session(&session).unwrap();
    let tests = sq.tests().unwrap();
    let finished = tests.tests.iter().filter(|t| t.verdict == Verdict::CompletedNoErrors).count();
    assert_eq!(
        finished,
        3,
        "all three runs are recorded as completed: {:?}",
        tests.tests.iter().map(|t| (&t.name, &t.verdict)).collect::<Vec<_>>()
    );
    let cat = sq.catalogue().unwrap();
    let metric = cat.iter().find(|m| m.id.0.contains("cpu")).expect("a cpu metric").id.clone();
    let window = hypsicare_core::TimeRange::new(t_start, t_end);
    let series = sq.series(&metric, Some(window), 4000).unwrap();
    let times: Vec<i64> = series.series.buckets.iter().filter(|b| b.stats.is_some()).map(|b| b.start_ms).collect();
    assert!(times.len() >= 8, "only {} samples during a {} ms load window", times.len(), t_end - t_start);
    let max_gap = times.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    let mean_gap = (times.last().unwrap() - times[0]) / (times.len() as i64 - 1);
    assert!(
        max_gap <= 1000,
        "the recorder stalled for {max_gap} ms while three tests ran (interval 250 ms, samples {})",
        times.len()
    );
    assert!((200..=400).contains(&mean_gap), "mean sample interval {mean_gap} ms under load");
    assert!(daemon_rss < 96 * 1024, "daemon RSS {daemon_rss} KiB");
    evidence!(
        "concurrency/combined-load",
        "CPU+RAM(32 MiB)+storage(8 MiB) ran together for {} ms; recorder at 250 ms took {} samples, mean interval {mean_gap} ms, worst gap {max_gap} ms; {forwarded} test records forwarded, all 3 recorded CompletedNoErrors; temp file removed; daemon RSS {} MiB",
        t_end - t_start,
        times.len(),
        daemon_rss / 1024
    );
}

#[test]
fn stopping_tests_under_load_is_fast_and_releases_memory_and_the_temp_file() {
    let _g = serial();
    let baseline = rss_kib();
    let wdir = temp_dir("e4s");
    let (runner, _events) = TestRunner::new(RunnerConfig::default());
    let ram = runner.start_spec(ram_spec(None, 48)).expect("ram");
    let cpu = runner.start_spec(cpu_spec(30)).expect("cpu");
    let write = runner.start_spec(write_spec(wdir.path(), 12, 4000)).expect("write");
    wait_for("the write test creates its temp file", 15, || {
        std::fs::read_dir(wdir.path()).map(|d| d.count()).unwrap_or(0) > 0
    });
    std::thread::sleep(Duration::from_millis(800));
    let loaded = rss_kib();
    assert!(
        loaded >= baseline + 30 * 1024,
        "the RAM test did not allocate (baseline {baseline} KiB, loaded {loaded} KiB)"
    );
    for (n, h) in [("ram", &ram), ("cpu", &cpu), ("write", &write)] {
        assert!(!h.is_finished(), "{n} ended early: {:?}", h.try_result().map(|r| (r.verdict, r.notes)));
    }
    let files_before = std::fs::read_dir(wdir.path()).unwrap().count();
    assert!(files_before >= 1);

    let t0 = Instant::now();
    for h in [&ram, &cpu, &write] {
        h.stop();
    }
    let mut latencies = Vec::new();
    let mut verdicts = Vec::new();
    for (name, h) in [("ram", &ram), ("cpu", &cpu), ("write", &write)] {
        let r = h.wait_timeout(Duration::from_secs(5)).unwrap_or_else(|| panic!("{name} did not stop within 5 s"));
        latencies.push((name, t0.elapsed()));
        verdicts.push((name, format!("{:?}", r.verdict)));
        assert!(
            !matches!(r.verdict, Verdict::CompletedNoErrors),
            "{name}: a stopped test must not claim completion: {:?}",
            r.verdict
        );
        assert!(
            !matches!(r.verdict, Verdict::VerifiedErrors { .. }),
            "{name}: stopping created errors: {:?}",
            r.verdict
        );
    }
    let worst = latencies.iter().map(|l| l.1).max().unwrap();
    assert!(worst < Duration::from_millis(500), "cancel latency under load: {latencies:?}");
    assert!(runner.wait_idle(Duration::from_secs(2)));
    assert!(runner.active_runs().is_empty());
    assert_eq!(std::fs::read_dir(wdir.path()).unwrap().count(), 0, "the temp file survived the stop");
    std::thread::sleep(Duration::from_millis(300));
    let after = rss_kib();
    assert!(
        after <= baseline + 16 * 1024,
        "RSS did not return to the baseline: {baseline} -> loaded {loaded} -> after stop {after} KiB"
    );
    evidence!(
        "concurrency/stop-releases",
        "3 tests under load stopped in {:.0} ms worst case ({:?}); verdicts {:?}; RSS {} -> {} -> {} MiB (baseline/loaded/after); temp file removed",
        worst.as_secs_f64() * 1000.0,
        latencies.iter().map(|(n, d)| format!("{n} {}ms", d.as_millis())).collect::<Vec<_>>(),
        verdicts.iter().map(|(n, v)| format!("{n}={}", v.split(['{', ' ']).next().unwrap())).collect::<Vec<_>>(),
        baseline / 1024,
        loaded / 1024,
        after / 1024
    );
}

/// Stopping ONE of three concurrent tests while the recorder samples: the other two keep running (and keep being
/// recorded), the stopped test's memory is released while they run, its verdict is not a pass, and the temp
/// file of the still running write test is untouched until that one is stopped too.
#[test]
fn stopping_one_test_leaves_the_others_running_and_the_recording_intact() {
    let _g = serial();
    let home = Home::new();
    let mut d = Daemon::spawn(
        &home,
        &DaemonOpts { interval: "250ms", checkpoint_secs: 1, collectors: "cpu,memory", ..DaemonOpts::default() },
    );
    let mut client = d.client();
    let session = d.status().session.expect("recording").id;
    std::thread::sleep(Duration::from_millis(1000));
    let baseline = rss_kib();
    let wdir = temp_dir("e4o");
    let (runner, events) = TestRunner::new(RunnerConfig::default());
    let ram = runner.start_spec(ram_spec(None, 40)).expect("ram");
    let cpu = runner.start_spec(cpu_spec(30)).expect("cpu");
    let write = runner.start_spec(write_spec(wdir.path(), 8, 4000)).expect("write");
    wait_for("the write test creates its temp file", 15, || {
        std::fs::read_dir(wdir.path()).map(|d| d.count()).unwrap_or(0) > 0
    });
    std::thread::sleep(Duration::from_millis(800));
    let loaded = rss_kib();
    assert!(
        loaded >= baseline + 30 * 1024,
        "the RAM test did not allocate (baseline {baseline} KiB, loaded {loaded} KiB)"
    );
    let mut forwarded = forward(&events, &mut client);

    // stop the RAM test only
    let t_stop = now_ms();
    let t0 = Instant::now();
    ram.stop();
    let ram_result = ram.wait_timeout(Duration::from_secs(5)).expect("the stopped RAM test ends");
    let latency = t0.elapsed();
    assert!(latency < Duration::from_millis(500), "cancel latency {latency:?}");
    assert!(
        !matches!(ram_result.verdict, Verdict::CompletedNoErrors | Verdict::VerifiedErrors { .. }),
        "{:?}",
        ram_result.verdict
    );
    // the others are untouched: still running, producing progress, the temp file still there
    for k in 0..6 {
        std::thread::sleep(Duration::from_millis(250));
        forwarded += forward(&events, &mut client);
        assert!(
            !cpu.is_finished() && !write.is_finished(),
            "a neighbour ended after the RAM test was stopped (after {} ms): cpu {:?} write {:?}",
            (k + 1) * 250,
            cpu.try_result().map(|r| r.verdict),
            write.try_result().map(|r| r.verdict)
        );
    }
    assert!(
        std::fs::read_dir(wdir.path()).unwrap().count() >= 1,
        "the write test's temp file vanished while it was still running"
    );
    let active: Vec<_> = runner.active_runs();
    assert_eq!(active.len(), 2, "exactly the two untouched tests are active: {active:?}");
    // the stopped test's memory is back while the others run (the write test holds a 64 KiB buffer, the CPU test a small set)
    let after_ram_stop = rss_kib();
    assert!(
        after_ram_stop <= baseline + 16 * 1024,
        "RSS did not drop after stopping the RAM test: baseline {baseline}, loaded {loaded}, now {after_ram_stop} KiB"
    );
    // and the recorder sampled throughout
    let st = d.status();
    assert_eq!(st.session.as_ref().map(|s| s.id.clone()), Some(session.clone()));
    for h in [&cpu, &write] {
        h.stop();
    }
    let others: Vec<TestResult> =
        [&cpu, &write].iter().map(|h| h.wait_timeout(Duration::from_secs(5)).expect("stops")).collect();
    assert!(runner.wait_idle(Duration::from_secs(2)));
    assert_eq!(std::fs::read_dir(wdir.path()).unwrap().count(), 0, "the temp file survived the last stop");
    forwarded += forward(&events, &mut client);
    std::thread::sleep(Duration::from_millis(500));
    forwarded += forward(&events, &mut client);
    let t_end = now_ms();
    d.stop_clean(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let sq = q.session(&session).unwrap();
    let tests = sq.tests().unwrap();
    assert_eq!(tests.tests.len(), 3, "{:?}", tests.tests.iter().map(|t| (&t.name, &t.verdict)).collect::<Vec<_>>());
    assert!(
        tests.tests.iter().all(|t| t.verdict_recorded && !matches!(t.verdict, Verdict::CompletedNoErrors)),
        "no stopped test may be recorded as passed"
    );
    let metric = sq.catalogue().unwrap().iter().find(|m| m.id.0.contains("cpu")).expect("cpu metric").id.clone();
    let series = sq.series(&metric, Some(hypsicare_core::TimeRange::new(t_stop, t_end - 500)), 4000).unwrap();
    let times: Vec<i64> = series.series.buckets.iter().filter(|b| b.stats.is_some()).map(|b| b.start_ms).collect();
    assert!(times.len() >= 6, "samples after the stop: {}", times.len());
    let max_gap = times.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(max_gap <= 1000, "the recorder stalled for {max_gap} ms while the neighbours ran on");
    evidence!(
        "concurrency/stop-one-others-continue",
        "RAM test stopped in {} ms (RSS {} -> {} -> {} MiB baseline/loaded/after); CPU and write tests ran on for 1.5 s more with their temp file intact, then stopped ({:?}); {forwarded} records forwarded, 3 runs stored (none as a pass), recorder worst sample gap {max_gap} ms",
        latency.as_millis(),
        baseline / 1024,
        loaded / 1024,
        after_ram_stop / 1024,
        others
            .iter()
            .map(|r| format!("{:?}", r.verdict).split([' ', '{']).next().unwrap().to_string())
            .collect::<Vec<_>>()
    );
}

/// Memory the panicking test holds when it panics.
const HELD_MIB: u64 = 32;

struct Boom {
    spec: TestSpec,
}

impl DiagnosticTest for Boom {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }
    fn run(&mut self, _cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        // allocate and hold memory, long enough for the test to see it, so that "the unwinding released it"
        // means something
        let hold = vec![0xA5_u8; HELD_MIB as usize * MIB as usize];
        sink.note(format!("about to panic holding {} bytes", hold.len()));
        std::thread::sleep(Duration::from_millis(500));
        panic!("e2e injected panic (hold {})", hold.len());
    }
}

#[test]
fn a_panicking_test_is_one_failed_test_and_the_recording_session_stays_intact() {
    let _g = serial();
    let home = Home::new();
    let mut d = Daemon::spawn(
        &home,
        &DaemonOpts { interval: "250ms", checkpoint_secs: 1, collectors: "cpu,memory", ..DaemonOpts::default() },
    );
    let mut client = d.client();
    let session = d.status().session.expect("recording").id;
    let (runner, events) = TestRunner::new(RunnerConfig::default());
    // With RUST_BACKTRACE set (as `cargo xtask check` does) the first panic symbolises its backtrace, which maps
    // the debug information of this binary (tens of MiB of RSS that stay mapped). That is not memory the test
    // holds, so it is loaded before the baseline is taken.
    drop(std::backtrace::Backtrace::force_capture().to_string());
    let baseline = rss_kib();
    let other = runner.start_spec(cpu_spec(2)).expect("a healthy neighbour");
    let mut spec = TestSpec::new(TestKind::CpuStress, "e2e panicker");
    spec.budget = budget(1, None, None);
    let boom = runner.start(Box::new(Boom { spec })).expect("starts");
    std::thread::sleep(Duration::from_millis(250));
    let held = rss_kib();
    assert!(
        held >= baseline + (HELD_MIB - 6) * 1024,
        "the panicking test did not hold its memory (baseline {baseline} KiB, now {held} KiB)"
    );
    let r = boom.wait_timeout(Duration::from_secs(10)).expect("the panicking test ends");
    match &r.verdict {
        Verdict::Failed { reason } => {
            assert!(reason.contains("panicked") && reason.contains("e2e injected panic"), "{reason}")
        }
        v => panic!("a panicking test must end Failed, got {v:?}"),
    }
    assert!(r.notes.iter().any(|n| n.contains("isolated")), "{:?}", r.notes);
    let mut forwarded = forward(&events, &mut client);
    // the neighbour keeps running and completes
    let nr = loop {
        forwarded += forward(&events, &mut client);
        if let Some(r) = other.wait_timeout(Duration::from_millis(100)) {
            break r;
        }
    };
    assert_eq!(nr.verdict, Verdict::CompletedNoErrors, "{nr:?}");
    forwarded += forward(&events, &mut client);
    // memory held by the panicking test is gone
    std::thread::sleep(Duration::from_millis(300));
    let after = rss_kib();
    let held_mib = held / 1024;
    assert!(
        after <= baseline + 12 * 1024,
        "RSS {baseline} -> held {held} -> {after} KiB after the panic: the {HELD_MIB} MiB it held must be gone"
    );
    // the runner can start another test afterwards
    let again = runner.start_spec(cpu_spec(1)).expect("still usable");
    assert_eq!(again.wait().verdict, Verdict::CompletedNoErrors);
    forwarded += forward(&events, &mut client);
    // the recording session is the same one, still recording, still sampling, and holds the Failed verdict
    let st = d.status();
    assert_eq!(st.session.as_ref().map(|s| s.id.clone()), Some(session.clone()), "the session id changed");
    std::thread::sleep(Duration::from_millis(1200));
    d.stop_clean(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let sq = q.session(&session).unwrap();
    let tests = sq.tests().unwrap();
    let boom_entry =
        tests.tests.iter().find(|t| t.name.as_deref() == Some("e2e panicker")).expect("the panicking test is recorded");
    assert!(
        matches!(&boom_entry.verdict, Verdict::Failed { reason } if reason.contains("panicked")),
        "{:?}",
        boom_entry.verdict
    );
    assert!(boom_entry.verdict_recorded);
    assert_eq!(tests.tests.iter().filter(|t| t.verdict == Verdict::CompletedNoErrors).count(), 2);
    assert_eq!(tests.skipped_frames, 0);
    let summary = q.list_sessions().unwrap().into_iter().find(|s| s.id == session).unwrap();
    assert!(
        summary.recovery.as_ref().is_none_or(|r| r.torn_bytes == 0 && r.skipped_frames == 0),
        "{:?}",
        summary.recovery
    );
    evidence!(
        "concurrency/panicking-test",
        "panic -> Verdict::Failed(\"test panicked: ...\") with an isolation note; neighbour completed; RSS {} -> {held_mib} (holding {HELD_MIB} MiB) -> {} MiB; runner reusable; same session recorded all {forwarded} test records with the Failed verdict and no damaged frames",
        baseline / 1024,
        after / 1024
    );
}

#[test]
fn ram_tests_keep_their_safety_margin_under_every_reading_of_meminfo() {
    let _g = serial();
    // (a) the planner never exceeds MemAvailable minus the margin, for a few thousand seeded cases
    let mut rng = Rng(0xE2E0_0004);
    let mut ok = 0;
    let mut refused = 0;
    let mut clamped = 0;
    for _ in 0..5000 {
        let total = rng.range(1, 256) * 1024 * MIB;
        let avail = rng.range(0, total / MIB) * MIB;
        let requested = if rng.range(0, 3) == 0 { None } else { Some(rng.range(1, 400_000) * 1024) };
        let margin = if rng.range(0, 2) == 0 { None } else { Some(rng.range(0, 4096) * MIB) };
        let params = RamParams { size_bytes: requested, safety_margin_bytes: margin, ..RamParams::default() };
        let eff_margin = margin.unwrap_or_else(|| (256 * MIB).max(total / 20));
        match plan_memory(&params, None, &Reading::Value(total), &Reading::Value(avail)) {
            Ok(p) => {
                ok += 1;
                assert!(
                    p.bytes + eff_margin <= avail,
                    "plan {p:?} breaks the margin {eff_margin} with MemAvailable {avail}"
                );
                assert!(p.bytes <= requested.unwrap_or(u64::MAX), "{p:?} exceeds the request {requested:?}");
                // a request that had to be shrunk says so, in words that name the reason
                if p.bytes < p.requested {
                    clamped += 1;
                    assert!(
                        p.notes.iter().any(|n| n.contains("reduced") && n.contains("safety margin")),
                        "plan {p:?} was clamped without an explicit note"
                    );
                } else {
                    assert!(p.notes.is_empty(), "an unclamped plan carries no notes here: {p:?}");
                }
            }
            Err(e) => {
                refused += 1;
                assert!(!e.is_empty());
            }
        }
    }
    assert!(
        ok > 100 && refused > 100 && clamped > 50,
        "all outcomes were exercised ({ok} granted, {refused} refused, {clamped} clamped)"
    );
    // unreadable readings are refused, never guessed
    let params = RamParams { size_bytes: Some(64 * MIB), ..RamParams::default() };
    let unreadable = hypsicare_core::Missing::new(hypsicare_core::Unavailable::NotPresent);
    assert!(
        plan_memory(&params, None, &Reading::Value(16 * 1024 * MIB), &Reading::Unavailable(unreadable.clone()))
            .is_err()
    );
    assert!(
        plan_memory(
            &RamParams::default(),
            None,
            &Reading::Unavailable(unreadable.clone()),
            &Reading::Unavailable(unreadable)
        )
        .is_err()
    );
    // an explicit request is capped by the memory budget
    let capped = plan_memory(
        &RamParams { size_bytes: Some(900 * MIB), ..RamParams::default() },
        Some(10 * MIB),
        &Reading::Value(64 * 1024 * MIB),
        &Reading::Value(60 * 1024 * MIB),
    )
    .unwrap();
    assert_eq!(capped.bytes, 10 * MIB);

    // (b) the real engine, with an injected /proc/meminfo that leaves no room: refuses, allocates nothing
    let root_dir = temp_dir("e4m");
    std::fs::create_dir_all(root_dir.path().join("proc")).unwrap();
    std::fs::write(
        root_dir.path().join("proc/meminfo"),
        "MemTotal:       16777216 kB\nMemFree:           51200 kB\nMemAvailable:     102400 kB\n",
    )
    .unwrap();
    let mut s = ram_spec(None, 64);
    s.duration_limit = Some(Duration::from_secs(5));
    let before = rss_kib();
    let t = Instant::now();
    let r = RamTest::new(s).with_sysroot(SysRoot::new(root_dir.path())).run(&CancelToken::new(), &NullSink);
    let after = rss_kib();
    assert!(
        matches!(&r.verdict, Verdict::Failed { reason } | Verdict::Unsupported { reason } if reason.contains("memory")),
        "{:?}",
        r.verdict
    );
    assert!(t.elapsed() < Duration::from_secs(2), "a refusal must be immediate");
    assert!(after < before + 8 * 1024, "the refused test allocated memory ({before} -> {after} KiB)");
    assert!(r.mismatches.is_empty());

    // (b2) room for part of the request: the engine runs on the clamped size and the result says so
    std::fs::write(
        root_dir.path().join("proc/meminfo"),
        "MemTotal:        4194304 kB\nMemFree:          300000 kB\nMemAvailable:     307200 kB\n",
    )
    .unwrap();
    let mut s = ram_spec(None, 64);
    s.params["passes"] = json!(1);
    s.params["patterns"] = json!(["solid_0"]);
    let r = RamTest::new(s).with_sysroot(SysRoot::new(root_dir.path())).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert!(
        r.notes.iter().any(|n| n.contains("reduced") && n.contains("safety margin")),
        "300 MiB available, 256 MiB margin, 64 MiB requested: the result must say that the size was reduced: {:?}",
        r.notes
    );
    // (c) with room, the same engine runs and stays inside its budget
    std::fs::write(
        root_dir.path().join("proc/meminfo"),
        "MemTotal:       16777216 kB\nMemFree:         9000000 kB\nMemAvailable:   12000000 kB\n",
    )
    .unwrap();
    let mut s = ram_spec(None, 16);
    s.params["passes"] = json!(1);
    let r = RamTest::new(s).with_sysroot(SysRoot::new(root_dir.path())).run(&CancelToken::new(), &NullSink);
    assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{r:?}");
    assert!(
        !r.notes.iter().any(|n| n.contains("reduced")),
        "an unclamped run carries no reduction note: {:?}",
        r.notes
    );
    evidence!(
        "concurrency/ram-margin",
        "5000 seeded plans: {ok} granted (all <= MemAvailable - margin and <= the request; {clamped} clamped, each with an explicit note), {refused} refused; a 64 MiB request with 44 MiB usable runs clamped and says so; unreadable meminfo refused; budget caps the request; engine with 100 MiB available refused at once without allocating ({} KiB growth)",
        after.saturating_sub(before)
    );
}

#[test]
fn the_storage_write_test_refuses_a_full_disk_and_cleans_up_after_enospc() {
    let _g = serial();
    // low free space: refused before a byte is written
    let dir = temp_dir("e4d");
    let mut s = write_spec(dir.path(), 8, 2);
    s.params["free_reserve_bytes"] = json!(64 * MIB);
    let r = StorageWriteTest::new(s.clone()).with_free_space_override(10 * MIB).run(&CancelToken::new(), &NullSink);
    assert!(
        matches!(&r.verdict, Verdict::Failed { reason } | Verdict::Unsupported { reason } if reason.to_lowercase().contains("free") || reason.to_lowercase().contains("space")),
        "{:?}",
        r.verdict
    );
    assert!(!matches!(r.verdict, Verdict::VerifiedErrors { .. } | Verdict::CompletedNoErrors));
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "nothing may be written when the disk is nearly full"
    );
    // exactly one byte short of size + reserve: still refused, nothing written
    let one_short =
        StorageWriteTest::new(s.clone()).with_free_space_override(72 * MIB - 1).run(&CancelToken::new(), &NullSink);
    assert!(
        matches!(&one_short.verdict, Verdict::Failed { reason } | Verdict::Unsupported { reason } if reason.to_lowercase().contains("free")),
        "8 MiB + 64 MiB reserve do not fit into 72 MiB - 1 byte: {:?}",
        one_short.verdict
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "nothing may be written below size + reserve");
    // with exactly size + reserve free the same request runs (so the refusals above are about the reserve, not about anything else)
    let mut fits = s.clone();
    fits.params["patterns"] = json!(["zeros"]);
    let fit = StorageWriteTest::new(fits).with_free_space_override(72 * MIB).run(&CancelToken::new(), &NullSink);
    assert_eq!(fit.verdict, Verdict::CompletedNoErrors, "{:?} {:?}", fit.verdict, fit.notes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "the temp file is removed after a run");
    // ENOSPC in the middle of a write: a clean failure, no false verified error, the temp file is removed
    let r3 = StorageWriteTest::new(write_spec(dir.path(), 8, 2))
        .with_simulated_enospc_after(2 * MIB)
        .run(&CancelToken::new(), &NullSink);
    assert!(
        !matches!(r3.verdict, Verdict::VerifiedErrors { .. } | Verdict::CompletedNoErrors),
        "ENOSPC must not look like a data error or a success: {:?}",
        r3.verdict
    );
    assert!(r3.mismatches.is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "the temp file survived ENOSPC");
    evidence!(
        "concurrency/low-disk-refusal",
        "10 MiB free with a 64 MiB reserve -> refused ({}), nothing written; size + reserve - 1 byte free -> refused, size + reserve free -> {}; simulated ENOSPC after 2 MiB -> {} (no mismatch, temp file removed)",
        match &r.verdict {
            Verdict::Failed { reason } | Verdict::Unsupported { reason } => reason.chars().take(60).collect::<String>(),
            v => format!("{v:?}"),
        },
        "runs",
        format!("{:?}", r3.verdict).chars().take(70).collect::<String>()
    );
}

#[test]
fn a_sensor_that_disappears_mid_recording_is_unavailable_never_zero() {
    let _g = serial();
    let home = Home::new();
    let sys = SysFixture::new(BOOT_A);
    let mut d = Daemon::spawn(
        &home,
        &DaemonOpts {
            interval: "250ms",
            checkpoint_secs: 1,
            collectors: "cpu,memory,hwmon",
            sysroot: Some(sys.path()),
            ..DaemonOpts::default()
        },
    );
    std::thread::sleep(Duration::from_millis(2000));
    let lost_at = now_ms();
    sys.remove("sys/class/hwmon/hwmon0/temp1_input");
    std::thread::sleep(Duration::from_millis(2500));
    d.stop_clean(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let session = q.list_sessions().unwrap().pop().unwrap().id;
    let sq = q.session(&session).unwrap();
    let cat = sq.catalogue().unwrap();
    let temp = cat
        .iter()
        .find(|m| m.id.0.starts_with("hwmon."))
        .unwrap_or_else(|| panic!("no temperature metric in {:?}", cat.iter().map(|m| &m.id.0).collect::<Vec<_>>()))
        .id
        .clone();
    let series = sq.series(&temp, None, 400).unwrap();
    let mut with_value = 0;
    let mut unavailable_after = 0;
    let mut missing_after = 0;
    for b in &series.series.buckets {
        if let Some(s) = &b.stats {
            assert!(s.min > 0.0, "a zero reading was recorded for a sensor: {b:?}");
            assert!((s.avg - 45.0).abs() < 0.01, "values before the loss are the fixture's 45 C: {b:?}");
            assert!(b.start_ms < lost_at + 600, "a value appeared long after the sensor file was deleted: {b:?}");
            with_value += 1;
        } else if b.start_ms > lost_at + 800 {
            missing_after += 1;
            if b.missing > 0 && b.unavailable.is_some() {
                unavailable_after += 1;
            }
            assert!(b.stats.is_none());
        }
    }
    assert!(with_value >= 4, "samples before the loss: {with_value}");
    assert!(missing_after >= 4, "the series must show missing buckets after the loss ({missing_after})");
    assert!(
        unavailable_after >= 3,
        "after the loss the samples must be recorded as Unavailable (found {unavailable_after} such buckets, {missing_after} missing)"
    );
    assert!(
        series.missing_buckets > 0 && series.stats.as_ref().is_some_and(|s| s.min > 0.0 && s.n as usize >= with_value)
    );
    evidence!(
        "concurrency/sensor-loss",
        "hwmon temp1_input deleted mid-recording: {with_value} buckets with 45 C before, {missing_after} missing buckets after ({unavailable_after} explicitly Unavailable), no zero ever stored; series stats count values only"
    );
    let _ = BootId::parse(BOOT_A).unwrap();
}
