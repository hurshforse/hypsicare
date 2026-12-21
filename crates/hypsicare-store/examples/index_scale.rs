//! Measures what the sidecar index buys on a large session (no external benchmark framework).
//!
//! Writes about `MIB` mebibytes (first argument, default 16, clamped to 1..=256) of mixed metric and event
//! records into a temporary directory, then times: opening with sidecars, a narrow time-range query, a
//! full metric series, an event page; and the same queries after deleting every sidecar (full scan). Run
//! with `cargo run --release -p hypsicare-store --example index_scale -- 32`.

use hypsicare_core::{
    BootId, CancelToken, EndReason, Event, EventOrigin, EventSource, HostIdent, MetricDesc, MetricId, Reading, Record,
    RecorderConfig, Severity, TimeRange, Timestamp, Unit,
};
use hypsicare_store::{EventQuery, KindSet, NewSession, RecordKind, SessionWriter, Store, WriterConfig};
use std::time::{Duration, Instant};

const METRICS: u32 = 40;

fn timed<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let v = f();
    println!("  {label:<34} {:>9.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    v
}

fn main() {
    let mib: u64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(16).clamp(1, 256);
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = Store::at(tmp.path().join("sessions"));
    let t0 = Timestamp::now().wall_ms;
    let cfg = WriterConfig { checkpoint_interval: Duration::from_secs(5), ..WriterConfig::default() };
    let mut w = SessionWriter::create(
        &store,
        NewSession {
            session: None,
            boot_id: BootId("0".repeat(32)),
            ts: Timestamp::new(t0, 0),
            app_version: "bench".into(),
            host: HostIdent::detect(&hypsicare_core::SysRoot::real()),
            recorder_config: RecorderConfig::default(),
        },
        cfg,
    )
    .expect("create session");
    for i in 0..METRICS {
        let desc = MetricDesc {
            id: MetricId::new(format!("cpu.core.{i}.util")),
            unit: Unit::Percent,
            label: format!("CPU core {i}"),
            source: "/proc/stat".into(),
            mapping_confidence: hypsicare_core::Confidence::Verified,
        };
        w.append(&Record::MetricTable { index: i, desc }).expect("table");
    }
    let id = w.id().clone();
    let target = mib * 1024 * 1024;
    let mut tick = 0_i64;
    let written = timed("write", || {
        while w.stats().session_bytes < target {
            let ts = Timestamp::new(t0 + tick * 100, u64::try_from(tick).unwrap_or(0) * 100_000_000);
            let values = (0..METRICS).map(|i| (i, Reading::Value(f64::from(i) + (tick % 100) as f64 / 7.0))).collect();
            w.append(&Record::Metrics { ts, values }).expect("append");
            if tick % 10 == 0 {
                let mut e = Event::new(
                    ts,
                    Severity::Info,
                    EventSource::Journal,
                    format!("event {tick}"),
                    EventOrigin::new("journal", format!("c-{tick}")),
                );
                e.component = Some("bench".into());
                w.append(&Record::Event(e)).expect("append event");
            }
            tick += 1;
        }
        w.stats().session_bytes
    });
    w.finish(EndReason::CleanStop).expect("finish");
    println!("session: {:.1} MiB, {tick} ticks", written as f64 / 1_048_576.0);

    let never = CancelToken::new();
    let metric = MetricId::new("cpu.core.3.util");
    let narrow = TimeRange::new(t0 + tick * 50, t0 + tick * 50 + 10_000);
    let whole = TimeRange::new(t0, t0 + tick * 100);
    let run = |title: &str| {
        println!("{title}");
        let r = timed("open (index load / scan)", || store.open_session(&id).expect("open"));
        let n = timed("narrow range (10 s) records", || r.records(Some(narrow), KindSet::ALL).count());
        let s = timed("narrow range series", || r.metric_series(&metric, narrow, 100, &never).expect("series"));
        timed("whole-session series (500 b.)", || r.metric_series(&metric, whole, 500, &never).expect("series"));
        let page = timed("event page (100, newest)", || {
            r.events(&EventQuery { limit: 100, order: hypsicare_store::Order::Newest, ..EventQuery::default() }, &never)
                .expect("events")
        });
        println!(
            "  -> {n} records in window, {} samples, {} events, unverified {} B",
            s.samples,
            page.events.len(),
            r.recovery().unverified_bytes
        );
        assert!(r.info().count(RecordKind::Metrics) > 0);
    };
    run("with sidecar indexes:");
    let dir = store.session_dir(&id);
    for e in std::fs::read_dir(&dir).expect("dir").flatten() {
        if e.path().extension().is_some_and(|x| x == "idx") {
            std::fs::remove_file(e.path()).expect("rm idx");
        }
    }
    run("without sidecars (full scan on open):");
}
