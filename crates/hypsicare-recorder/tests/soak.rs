//! Long-running soak test, opt-in: `HYPSICARE_SOAK=1 cargo test -p hypsicare-recorder --test soak -- --ignored`.
//!
//! About three minutes of recording with the real collectors at 250 ms and a synthetic stream of events
//! (about 100 per second, 1 KiB each), split into twelve sessions by StopRecording/StartRecording. The store is
//! capped at 8 MiB, so retention has to remove old sessions. It checks that disk use stays near the cap,
//! that the recorder's memory does not keep growing, that the queue never reports drops, and that every
//! session is readable at the end.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, Event, EventOrigin, EventSource, Missing, Reading, Severity, Timestamp};
use hypsicare_recorder::client::RecorderClient;
use hypsicare_recorder::collectors::default_factory;
use hypsicare_recorder::config::{CollectorKind, EventRate};
use hypsicare_recorder::recorder::Recorder;
use hypsicare_recorder::session::EventSourceSpec;
use hypsicare_store::{SessionState, WriterMode};
use hypsicare_sysmgmt::events::{EventBatch, EventQuery, EventSourceReader, FollowSummary};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CYCLES: usize = 12;
const CYCLE: Duration = Duration::from_secs(15);
const TOTAL_CAP: u64 = 8 * 1024 * 1024;

/// Produces 10 events every 100 ms until cancelled.
struct Firehose;

impl EventSourceReader for Firehose {
    fn name(&self) -> &str {
        "firehose"
    }
    fn read(&self, _q: &EventQuery, _c: &CancelToken) -> Reading<EventBatch> {
        Reading::Unavailable(Missing::unsupported("soak source"))
    }
    fn follow(
        &self,
        _q: &EventQuery,
        cancel: &CancelToken,
        _poll: Duration,
        sink: &mut dyn FnMut(Event) -> bool,
    ) -> Reading<FollowSummary> {
        let mut n = 0_u64;
        loop {
            for _ in 0..10 {
                n += 1;
                let mut e = Event::new(
                    Timestamp::now(),
                    Severity::Notice,
                    EventSource::Journal,
                    format!("soak event {n} {}", "x".repeat(900)),
                    EventOrigin::new("soak", format!("n{n}")),
                );
                e.unit = Some(format!("soak{}.service", n % 5));
                if !sink(e) {
                    break;
                }
            }
            if cancel.sleep(Duration::from_millis(100)) {
                return Reading::Value(FollowSummary {
                    delivered: n,
                    polls: 0,
                    last_cursor: None,
                    cancelled: true,
                    malformed: 0,
                });
            }
        }
    }
}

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

#[test]
#[ignore = "three-minute soak; run with HYPSICARE_SOAK=1 and --ignored"]
fn three_minutes_of_recording_stay_within_bounds() {
    if std::env::var_os("HYPSICARE_SOAK").is_none_or(|v| v != "1") {
        eprintln!("HYPSICARE_SOAK=1 is not set: skipping");
        return;
    }
    let _g = serial();
    let env = TestEnv::new();
    let mut o = env.options();
    o.sys_root = hypsicare_core::SysRoot::real();
    o.collector_factory = default_factory();
    o.settings.collectors = vec![CollectorKind::Cpu, CollectorKind::Memory, CollectorKind::Disk, CollectorKind::Net];
    o.event_sources = EventSourceSpec::Custom(vec![Arc::new(Firehose)]);
    o.settings.event_rate = EventRate { per_sec: 1_000.0, burst: 2_000, summary_interval_ms: 5_000 };
    o.settings.recorder.record_events = true;
    o.settings.recorder.max_total_bytes = Some(TOTAL_CAP);
    o.settings.recorder.max_session_bytes = Some(TOTAL_CAP);
    let config = o.settings.recorder.clone();
    let rec = Recorder::start(o).expect("start");
    let mut c = RecorderClient::connect_paths(&env.paths).expect("connect");

    let started = Instant::now();
    let mut rss_samples = Vec::new();
    let mut worst_disk = 0_u64;
    let mut produced = 0_u64;
    let (mut polls, mut degraded_polls) = (0_u32, 0_u32);
    let metrics_of = |st: &hypsicare_recorder::status::Status| {
        st.session
            .as_ref()
            .and_then(|s| s.records_by_kind.iter().find(|(k, _)| k == "metrics").map(|x| x.1))
            .unwrap_or(0)
    };
    let mut last_cycle_start_metrics = 0;
    for cycle in 0..CYCLES {
        let cycle_end = Instant::now() + CYCLE;
        if cycle + 1 == CYCLES {
            last_cycle_start_metrics = metrics_of(&c.status().expect("status"));
        }
        while Instant::now() < cycle_end {
            std::thread::sleep(Duration::from_secs(1));
            let st = c.status().expect("status");
            worst_disk = worst_disk.max(dir_bytes(&env.paths.sessions_dir()));
            polls += 1;
            if st.session.as_ref().is_some_and(|s| s.writer_mode != WriterMode::Normal) {
                degraded_polls += 1;
            }
            assert_eq!(st.queue.as_ref().map(|q| q.records_lost), Some(0), "queue lost records: {:?}", st.queue);
            if let Some(r) = st.overhead.rss_bytes.value() {
                rss_samples.push((started.elapsed(), *r));
            }
        }
        produced += c.status().expect("status").session.map_or(0, |s| s.session_bytes.value().copied().unwrap_or(0));
        if cycle + 1 < CYCLES {
            c.stop_recording().expect("stop");
            c.start_recording(config.clone()).expect("start");
        }
    }
    let final_status = c.status().expect("status");
    assert_eq!(final_status.session.as_ref().unwrap().writer_mode, WriterMode::Normal, "{:?}", final_status.session);
    assert!(
        metrics_of(&final_status) > last_cycle_start_metrics,
        "metrics were still being recorded in the last cycle"
    );
    eprintln!("{degraded_polls} of {polls} status polls saw a degraded writer");
    assert!(
        degraded_polls * 10 < polls,
        "the writer was degraded for {degraded_polls} of {polls} polls: retention is not keeping up"
    );
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written && report.problems.is_empty(), "{report:?}");

    // Memory: compare the second minute with the last minute; the recorder must not keep growing.
    let mean = |lo: u64, hi: u64| {
        let v: Vec<f64> =
            rss_samples.iter().filter(|(t, _)| (lo..hi).contains(&t.as_secs())).map(|(_, r)| *r as f64).collect();
        v.iter().sum::<f64>() / v.len().max(1) as f64
    };
    let early = mean(30, 90);
    let late = mean(120, 180);
    eprintln!(
        "rss early {:.1} MiB, late {:.1} MiB, worst disk {:.1} MiB",
        early / 1048576.0,
        late / 1048576.0,
        worst_disk as f64 / 1048576.0
    );
    assert!(late < early + 16.0 * 1048576.0, "rss grew from {early} to {late}");
    assert!(late < 128.0 * 1048576.0, "rss is {late}");
    // Disk: the cap, plus the session being written (which is exempt from deletion) and the sweep cadence.
    assert!(worst_disk < TOTAL_CAP + 12 * 1024 * 1024, "disk use {worst_disk} B is far above the {TOTAL_CAP} B cap");
    let store = env.store();
    let all = sessions(&store);
    eprintln!(
        "{produced} bytes written over {CYCLES} sessions; {} session(s) remain, {} B on disk",
        all.len(),
        dir_bytes(&env.paths.sessions_dir())
    );
    assert!(all.len() < CYCLES, "retention removed old sessions: {} of {CYCLES} remain", all.len());
    assert!(produced > 2 * TOTAL_CAP, "the soak must write much more than the cap to prove anything: {produced} B");
    assert!(
        dir_bytes(&env.paths.sessions_dir()) <= TOTAL_CAP + 4 * 1024 * 1024,
        "retention keeps the store near its cap"
    );
    for i in &all {
        let r = open(&store, &i.id);
        assert_eq!(r.recovery().corrupt_regions, 0);
        assert!(matches!(i.state(), SessionState::EndedCleanly(_)), "{:?}", i.state());
    }
    assert!(final_status.overhead.cpu_percent.value().is_some_and(|c| *c < 25.0), "{:?}", final_status.overhead);
}
