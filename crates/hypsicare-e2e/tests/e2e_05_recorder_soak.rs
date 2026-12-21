//! CRITERION: "The recorder is a good citizen over time: disk use stays within its caps, memory does not grow,
//! the sample rate stays steady, the writer never lags further and further behind, checkpoints arrive on
//! schedule, and none of this costs more than a few percent of one core."
//!
//! Evidence: the real `hypsicared` samples CPU and memory every 0.25 s (the daemon's minimum interval: 0.1 s is refused by
//! its configuration validation) into a store capped at 1 MiB (tiny retention
//! caps, so segments and sessions are rotated and swept constantly) while a client adds log-like annotations at
//! ~50 per second; the recording is cycled into a new session every few seconds. Once per second the test reads the
//! daemon's own status and its disk and memory use. The default run takes about 45 s; the ten-minute variant is
//! `#[ignore]`d and runs with `HYPSICARE_SOAK=1 cargo test -p hypsicare-e2e --test e2e_05_recorder_soak -- --ignored soak_
//! --nocapture`. Overhead numbers are printed. Default: `cargo test -p hypsicare-e2e --test e2e_05_recorder_soak -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::{Query, Scope};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CAP_MIB: u64 = 1;
const INTERVAL_MS: u64 = 250;
const CHECKPOINT_SECS: u64 = 2;

fn dir_bytes(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    rd.filter_map(Result::ok)
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

#[derive(Debug, Default)]
struct Poll {
    rss: u64,
    disk: u64,
    lag_ms: i64,
    ckpt_age_ms: i64,
    cpu_percent: Option<f64>,
    bytes_per_sec: Option<f64>,
}

fn run_soak(total: Duration, cycle: Duration, label: &str, stall_allowance_percent: usize, prove_caps: bool) {
    let _g = serial();
    let home = Home::new();
    let cfg = home.path().join("soak.toml");
    std::fs::write(
        &cfg,
        format!("max_total_mib = {CAP_MIB}\nmax_session_mib = {CAP_MIB}\nmin_free_mib = 16\nretention_days = 1\nrecord_events = false\nservice_poll_secs = 0\ninventory_check_secs = 0\n"),
    )
    .unwrap();
    let mut d = Daemon::spawn(
        &home,
        &DaemonOpts {
            interval: &format!("{INTERVAL_MS}ms"),
            checkpoint_secs: CHECKPOINT_SECS as u32,
            collectors: "cpu,memory",
            extra: vec!["--config".into(), cfg.display().to_string()],
            ..DaemonOpts::default()
        },
    );
    let mut c = d.client();
    let settings = c.status().unwrap().settings.recorder.clone();
    assert_eq!(settings.metrics_interval_ms, INTERVAL_MS);
    assert_eq!(settings.max_total_bytes, Some(CAP_MIB * 1024 * 1024), "the config file was applied");

    // log-like traffic: ~50 annotations per second of ~1 KB
    let stop = Arc::new(AtomicBool::new(false));
    let sent = Arc::new(AtomicU64::new(0));
    let feeder = {
        let (stop, sent, paths) = (stop.clone(), sent.clone(), home.paths.clone());
        std::thread::spawn(move || {
            let mut c = hypsicare_recorder::client::RecorderClient::connect_paths(&paths).expect("feeder connect");
            let filler = "x".repeat(1000);
            let mut n = 0_u64;
            while !stop.load(Ordering::SeqCst) {
                n += 1;
                // a restart of the recording between two cycles may refuse one annotation; that is not a failure
                if c.annotate(format!("soak note {n} {filler}")).is_ok() {
                    sent.fetch_add(1, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };

    let begin = Instant::now();
    let mut polls: Vec<Poll> = Vec::new();
    let mut produced = 0_u64;
    let mut sessions_cycled = 0;
    let mut cycle_start = Instant::now();
    let mut metrics_marks: Vec<(f64, u64)> = Vec::new(); // (seconds, metrics records in the current session) per window start
    let mut window_rates: Vec<f64> = Vec::new();
    let mut ckpt_ratios: Vec<f64> = Vec::new();
    let mut prev_poll: Option<(Instant, u64)> = None;
    while begin.elapsed() < total {
        std::thread::sleep(Duration::from_secs(1));
        let st = c.status().expect("status");
        let s = st.session.as_ref().expect("a session is open");
        assert_eq!(st.queue.as_ref().map(|q| q.records_lost), Some(0), "queue lost records: {:?}", st.queue);
        assert!(
            s.degradations.is_empty() || s.degradations.iter().all(|x| !x.to_lowercase().contains("disk")),
            "{:?}",
            s.degradations
        );
        let now = now_ms();
        if let Some(t) = s.last_sample.value()
            && now - t.wall_ms >= 1500
        {
            // printed at once, with the machine's load, so that a host hiccup can be told from a recorder stall
            let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
            println!(
                "STALL | {label}: at {:.0} s the newest sample was {} ms old (host load average: {}); session {} B, degradations {:?}, gaps {}",
                begin.elapsed().as_secs_f64(),
                now - t.wall_ms,
                load.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
                s.session_bytes.value().copied().unwrap_or(0),
                s.degradations,
                s.gaps_recorded
            );
        }
        let metrics = s.records_by_kind.iter().find(|(k, _)| k == "metrics").map_or(0, |x| x.1);
        if let Some((t, m)) = prev_poll
            && metrics >= m
            && t.elapsed() < Duration::from_millis(1800)
        {
            window_rates.push((metrics - m) as f64 / t.elapsed().as_secs_f64());
        }
        prev_poll = Some((Instant::now(), metrics));
        metrics_marks.push((begin.elapsed().as_secs_f64(), metrics));
        polls.push(Poll {
            rss: st.overhead.rss_bytes.value().copied().unwrap_or(0),
            disk: dir_bytes(&home.paths.sessions_dir()),
            lag_ms: s.last_sample.value().map_or(i64::MAX, |t| now - t.wall_ms),
            ckpt_age_ms: s.last_checkpoint.value().map_or(i64::MAX, |t| now - t.wall_ms),
            cpu_percent: st.overhead.cpu_percent.value().copied(),
            bytes_per_sec: st.overhead.bytes_per_sec.value().copied(),
        });
        if cycle_start.elapsed() >= cycle && begin.elapsed() + cycle / 2 < total {
            let bytes = s.session_bytes.value().copied().unwrap_or(0);
            if let Some(n) = s.checkpoints.value() {
                let secs = (now - s.started.wall_ms) as f64 / 1000.0;
                if secs > 4.0 {
                    ckpt_ratios.push(*n as f64 / (secs / CHECKPOINT_SECS as f64));
                }
            }
            produced += bytes;
            c.stop_recording().expect("stop");
            c.start_recording(settings.clone()).expect("start");
            sessions_cycled += 1;
            cycle_start = Instant::now();
            prev_poll = None;
        }
    }
    stop.store(true, Ordering::SeqCst);
    feeder.join().unwrap();
    let final_st = c.status().unwrap();
    produced += final_st.session.as_ref().and_then(|s| s.session_bytes.value().copied()).unwrap_or(0);
    let daemon_pid = d.pid();
    let daemon_rss_end = rss_kib_of(daemon_pid).unwrap_or(0);
    d.stop_clean(&home);

    // ---- assertions -------------------------------------------------------------------------------
    let cap = CAP_MIB * 1024 * 1024;
    let worst_disk = polls.iter().map(|p| p.disk).max().unwrap();
    // Without retention the store would grow to everything that was produced; with the whole-store cap the
    // sweeps keep old sessions at (cap - room for one session), and the session being written is held to the
    // cap by the writer (events-only above the cap, stopped at cap + 12.5% + 4 KiB). So the bound is the cap
    // plus that margin plus one segment's worth of sidecar and slack, and the run must have produced a multiple
    // of it for the bound to mean something.
    let bound = cap + cap / 8 + 4096 + 128 * 1024;
    // (annotations stop at three quarters of a byte cap, so a session writes less than the cap; the cap proof
    // needs enough cycled sessions, which the short-cycle runs have and the three-session stall run has not)
    if prove_caps {
        assert!(
            produced >= 3 * cap,
            "the soak must write several times the cap to prove anything: {produced} B vs cap {cap} B"
        );
        assert!(produced > 2 * bound, "produced {produced} B is not far enough above the disk bound {bound} B");
    }
    assert!(worst_disk <= bound, "disk use {worst_disk} B is above the bound {bound} B (cap {cap} B + 12.5% + slack)");
    let third = polls.len() / 3;
    let mean = |v: &[&Poll], f: &dyn Fn(&Poll) -> f64| v.iter().map(|p| f(p)).sum::<f64>() / v.len().max(1) as f64;
    let early: Vec<&Poll> = polls.iter().take(third.max(1)).collect();
    let late: Vec<&Poll> = polls.iter().rev().take(third.max(1)).collect();
    let (rss_early, rss_late) = (mean(&early, &|p| p.rss as f64), mean(&late, &|p| p.rss as f64));
    assert!(
        rss_late < rss_early + 8.0 * 1048576.0,
        "RSS grew from {:.1} to {:.1} MiB",
        rss_early / 1048576.0,
        rss_late / 1048576.0
    );
    assert!(rss_late < 64.0 * 1048576.0, "RSS {:.1} MiB", rss_late / 1048576.0);
    // The newest sample is never more than 1.5 s old. The long variant tolerates a few host stalls (a polled
    // second in which the whole machine, not the recorder, stood still: they are printed as STALL lines with
    // the load average), at most `stall_allowance_percent` of the polls and none beyond 15 s.
    let stalls: Vec<i64> = polls.iter().map(|p| p.lag_ms).filter(|l| *l >= 1500).collect();
    assert!(polls.iter().all(|p| p.lag_ms >= 0), "a sample from the future");
    assert!(
        stalls.len() * 100 <= polls.len() * stall_allowance_percent && stalls.iter().all(|l| *l < 15_000),
        "the newest sample was more than 1.5 s old in {} of {} polls (allowed {stall_allowance_percent}%): {stalls:?}",
        stalls.len(),
        polls.len()
    );
    let quiet_max = |v: &[&Poll]| v.iter().map(|p| p.lag_ms).filter(|l| *l < 1500).max().unwrap_or(0);
    let (lag_early, lag_late) = (quiet_max(&early), quiet_max(&late));
    assert!(lag_late <= lag_early + 500, "lag grew: early max {lag_early} ms, late max {lag_late} ms");
    // one `metrics` record per collector (cpu, memory) per tick
    let nominal = 2.0 * 1000.0 / INTERVAL_MS as f64;
    let skip = 2.min(window_rates.len() / 4);
    let steady = &window_rates[skip..];
    let (rmin, rmax) = steady.iter().fold((f64::MAX, 0.0_f64), |(a, b), r| (a.min(*r), b.max(*r)));
    let rate_mean = steady.iter().sum::<f64>() / steady.len() as f64;
    // a busy host may stretch one 1 s window, so the per-window floor is loose; the mean and the median over the
    // whole run are the tight checks
    let mut sorted = steady.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rate_median = sorted[sorted.len() / 2];
    assert!(
        rmin >= nominal * 0.4 && rmax <= nominal * 1.6,
        "sample rate not steady: min {rmin:.1}/s max {rmax:.1}/s (nominal {nominal}/s)"
    );
    assert!((rate_mean - nominal).abs() < nominal * 0.15, "mean sample rate {rate_mean:.1}/s vs nominal {nominal}/s");
    assert!(
        (rate_median - nominal).abs() < nominal * 0.15,
        "median sample rate {rate_median:.1}/s vs nominal {nominal}/s"
    );
    let worst_ckpt = polls.iter().map(|p| p.ckpt_age_ms).max().unwrap();
    assert!(
        worst_ckpt <= (CHECKPOINT_SECS as i64 * 2 + 1) * 1000,
        "a checkpoint was {worst_ckpt} ms old (every {CHECKPOINT_SECS} s expected)"
    );
    for r in &ckpt_ratios {
        assert!((0.6..=1.4).contains(r), "checkpoints per scheduled checkpoint: {ckpt_ratios:?}");
    }
    assert!(sessions_cycled >= 2, "{sessions_cycled} cycles");
    // the store is readable and consistent afterwards
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let sessions = q.list_sessions().unwrap();
    assert!(
        !sessions.is_empty() && sessions.len() <= sessions_cycled + 1,
        "{} sessions after {} cycles",
        sessions.len(),
        sessions_cycled
    );
    assert!(
        sessions.len() < sessions_cycled + 1,
        "retention must have removed old sessions ({} of {} remain)",
        sessions.len(),
        sessions_cycled + 1
    );
    for s in &sessions {
        let r = store.open_session(&s.id).expect("opens");
        assert_eq!(r.recovery().corrupt_regions, 0, "{:?}", r.recovery());
        assert_eq!(r.recovery().skipped_frames, 0);
    }
    let cpu: Vec<f64> = polls.iter().filter_map(|p| p.cpu_percent).collect();
    let cpu_mean = cpu.iter().sum::<f64>() / cpu.len().max(1) as f64;
    assert!(cpu_mean < 10.0, "recorder CPU {cpu_mean:.1}% of a core at {INTERVAL_MS} ms");
    let bps: Vec<f64> = polls.iter().filter_map(|p| p.bytes_per_sec).collect();
    println!(
        "OVERHEAD | {label}: {} s, {} polls, {} sessions cycled ({} remain); recorder CPU mean {cpu_mean:.2}% of a core; RSS early {:.1} / late {:.1} MiB (end {} MiB); disk worst {:.2} MiB vs cap {CAP_MIB} MiB (wrote {:.1} MiB in total); store write rate mean {:.0} KiB/s; sample rate {rate_mean:.2}/s (min {rmin:.2}, max {rmax:.2}); newest-sample lag max {} ms ({} stall polls); checkpoint age max {worst_ckpt} ms; {} annotations sent",
        total.as_secs(),
        polls.len(),
        sessions_cycled,
        sessions.len(),
        rss_early / 1048576.0,
        rss_late / 1048576.0,
        daemon_rss_end / 1024,
        worst_disk as f64 / 1048576.0,
        produced as f64 / 1048576.0,
        bps.iter().sum::<f64>() / bps.len().max(1) as f64 / 1024.0,
        polls.iter().map(|p| p.lag_ms).max().unwrap(),
        stalls.len(),
        sent.load(Ordering::SeqCst)
    );
    let _ = metrics_marks;
    evidence!(
        "recorder-soak",
        "[{label}] {} s at {INTERVAL_MS} ms with a {CAP_MIB} MiB cap: disk peaked at {:.2} MiB after writing {:.1} MiB; RSS {:.1} -> {:.1} MiB; sample rate {rate_mean:.1}/s (nominal {nominal}); lag <= {} ms and not growing; checkpoints <= {worst_ckpt} ms old; CPU {cpu_mean:.1}%",
        total.as_secs(),
        worst_disk as f64 / 1048576.0,
        produced as f64 / 1048576.0,
        rss_early / 1048576.0,
        rss_late / 1048576.0,
        polls.iter().map(|p| p.lag_ms).max().unwrap()
    );
}

#[test]
fn forty_five_seconds_of_recording_with_tiny_caps_stay_within_bounds() {
    run_soak(Duration::from_secs(45), Duration::from_secs(5), "45s", 0, true);
}

#[test]
#[ignore = "ten-minute soak; run with HYPSICARE_SOAK=1 and --ignored soak_"]
fn soak_ten_minutes_of_recording_with_tiny_caps_stay_within_bounds() {
    // an `--ignored` run without the variable must not report a ten-minute soak that never ran
    assert!(std::env::var_os("HYPSICARE_SOAK").is_some_and(|v| v == "1"), "the ten-minute soak needs HYPSICARE_SOAK=1");
    run_soak(Duration::from_secs(600), Duration::from_secs(20), "10min", 1, true);
}

/// Regression for the former "sampling stalls late in a session" observation. Root cause: the annotation feeder
/// (1 KB every 20 ms) filled the 1 MiB session cap after about 12 s, the store went `Stopped(SessionCap)` and no
/// sample was recorded until the session was cycled (not a starved writer thread, not rotation or retention
/// blocking the append path). Annotations are now admitted only up to three quarters of a byte cap and never wait
/// in the writer queue, so the sampling keeps its cadence for the whole 20 s session however hard they are
/// pushed. Runs 60 s.
#[test]
fn sampling_keeps_its_cadence_late_in_a_long_session_under_annotation_load() {
    run_soak(Duration::from_secs(60), Duration::from_secs(20), "stall-regression", 0, false);
}

/// Segment rotation and the retention that runs with it, which the daemon's command line cannot reach (its
/// segment size is the store's 16 MiB default). The library recorder is started in this process on a fixture
/// `/proc` and `/sys` tree (so nothing real is read) with 64 KiB segments, a 512 KiB per-session cap and a 1 MiB
/// whole-store cap, fed with 4 KiB annotations, and its recording is cycled every 3 s. The disk must stay
/// within cap + the writer's overshoot margin however much is written, and rotation must really happen.
#[test]
fn segment_rotation_and_retention_keep_the_disk_bounded_with_small_segments() {
    use hypsicare_core::{EndReason, RecorderConfig, SysRoot};
    use hypsicare_recorder::config::CollectorKind;
    use hypsicare_recorder::recorder::{HousekeepingTiming, Recorder, RecorderOptions};
    let _g = serial();
    let home = Home::new();
    let sys = SysFixture::new("0123456789abcdef0123456789abcdef");
    let recorder_cfg = RecorderConfig {
        metrics_interval_ms: INTERVAL_MS,
        checkpoint_interval_secs: 1,
        record_events: false,
        record_metrics: true,
        max_session_bytes: Some(512 * 1024),
        max_total_bytes: Some(CAP_MIB * 1024 * 1024),
        retention_days: None,
        min_free_bytes: 0,
    };
    let mut o = RecorderOptions::new(home.paths.clone()).hermetic();
    o.sys_root = SysRoot::new(sys.path());
    o.settings.collectors = vec![CollectorKind::Cpu, CollectorKind::Memory];
    o.settings.recorder = recorder_cfg.clone();
    o.settings.service_poll_secs = 0;
    o.settings.inventory_check_secs = 0;
    o.segment_bytes = Some(64 * 1024);
    o.housekeeping = HousekeepingTiming {
        first_sweep: Duration::from_millis(300),
        cap_check: Duration::from_millis(300),
        cap_sweep_min_gap: Duration::from_millis(600),
    };
    let rec = Recorder::start(o).expect("start the recorder in process");
    let mut c = hypsicare_recorder::client::RecorderClient::connect_paths(&home.paths).expect("connect");
    let sessions_dir = home.paths.sessions_dir();
    let total = Duration::from_secs(24);
    let begin = Instant::now();
    let filler = "r".repeat(4000);
    let (mut n, mut accepted, mut cycles) = (0_u64, 0_u64, 0_usize);
    let mut cycle_start = Instant::now();
    let (mut worst_disk, mut max_segments, mut produced) = (0_u64, 0_usize, 0_u64);
    let mut last_poll = Instant::now();
    while begin.elapsed() < total {
        n += 1;
        if c.annotate(format!("rot {n} {filler}")).is_ok() {
            accepted += 1;
        }
        std::thread::sleep(Duration::from_millis(10));
        if last_poll.elapsed() >= Duration::from_millis(250) {
            last_poll = Instant::now();
            worst_disk = worst_disk.max(dir_bytes(&sessions_dir));
            if let Ok(rd) = std::fs::read_dir(&sessions_dir) {
                for d in rd.filter_map(Result::ok) {
                    let segs = std::fs::read_dir(d.path())
                        .map(|r| {
                            r.filter_map(Result::ok)
                                .filter(|e| e.path().extension().is_some_and(|x| x == "hyc"))
                                .count()
                        })
                        .unwrap_or(0);
                    max_segments = max_segments.max(segs);
                }
            }
        }
        if cycle_start.elapsed() >= Duration::from_secs(2) && begin.elapsed() + Duration::from_secs(3) < total {
            if let Ok(st) = c.status()
                && let Some(s) = st.session.as_ref()
            {
                produced += s.session_bytes.value().copied().unwrap_or(0);
            }
            c.stop_recording().expect("stop");
            c.start_recording(recorder_cfg.clone()).expect("start");
            cycles += 1;
            cycle_start = Instant::now();
        }
    }
    if let Ok(st) = c.status()
        && let Some(s) = st.session.as_ref()
    {
        produced += s.session_bytes.value().copied().unwrap_or(0);
    }
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");
    worst_disk = worst_disk.max(dir_bytes(&sessions_dir));

    let cap = CAP_MIB * 1024 * 1024;
    let bound = cap + cap / 8 + 4096 + 2 * 64 * 1024; // whole-store overshoot margin + sidecars and one segment of slack
    assert!(accepted > 500, "only {accepted} annotations were accepted");
    assert!(produced >= 2 * bound, "produced {produced} B: not enough to prove a bound of {bound} B");
    assert!(
        max_segments >= 4,
        "no session ever had more than {max_segments} segment(s): rotation did not happen at 64 KiB"
    );
    assert!(worst_disk <= bound, "disk use {worst_disk} B exceeded the bound {bound} B (cap {cap} B)");
    let store = home.store();
    let sessions = store.list_sessions().unwrap();
    assert!(cycles >= 4, "{cycles} cycles");
    assert!(
        sessions.len() < cycles + 1,
        "retention removed nothing: {} sessions remain after {} cycles",
        sessions.len(),
        cycles + 1
    );
    for s in &sessions {
        let r = store.open_session(&s.id).expect("opens");
        assert_eq!((r.recovery().corrupt_regions, r.recovery().skipped_frames), (0, 0), "{:?}", r.recovery());
    }
    evidence!(
        "recorder-soak/rotation-retention",
        "{} s, 64 KiB segments, 512 KiB session cap, {CAP_MIB} MiB store cap: wrote {:.1} MiB in {} sessions, up to {max_segments} segments in one session, disk peaked at {:.2} MiB (bound {:.2} MiB), {} sessions remain, none damaged",
        total.as_secs(),
        produced as f64 / 1048576.0,
        cycles + 1,
        worst_disk as f64 / 1048576.0,
        bound as f64 / 1048576.0,
        sessions.len()
    );
}
