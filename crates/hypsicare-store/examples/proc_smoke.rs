//! Smoke run against this machine's real `/proc` (read-only): records a couple of seconds of load and
//! memory samples into a temporary store, then reads them back and prints what the store reports.
//!
//! Metrics that cannot be read are stored as `Unavailable` readings, never as zero. Bounded: 30 samples
//! at 50 ms, a few kilobytes. Run with `cargo run -p hypsicare-store --example proc_smoke`.

use hypsicare_core::{
    BootId, CancelToken, Confidence, EndReason, HostIdent, MetricDesc, MetricId, Reading, Record, RecorderConfig,
    SysRoot, TimeRange, Timestamp, Unavailable, Unit,
};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use std::time::Duration;

fn load1(root: &SysRoot) -> Reading<f64> {
    root.read_to_string("/proc/loadavg").and_then(|t| {
        t.split_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .map_or_else(|| Reading::missing_with(Unavailable::Error, "unparsable /proc/loadavg"), Reading::Value)
    })
}

fn mem_available_kib(root: &SysRoot) -> Reading<f64> {
    root.read_to_string("/proc/meminfo").and_then(|t| {
        t.lines()
            .find_map(|l| l.strip_prefix("MemAvailable:"))
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
            .map_or_else(|| Reading::missing_with(Unavailable::NotPresent, "no MemAvailable"), Reading::Value)
    })
}

fn main() {
    let root = SysRoot::real();
    let tmp = tempfile::tempdir().expect("temp dir");
    let store = Store::at(tmp.path().join("sessions"));
    let boot = BootId::read(&root);
    println!("boot id: {}", boot.label());
    let boot_id = boot.value().cloned().unwrap_or_else(|| BootId("0".repeat(32)));
    let mut w = SessionWriter::create(
        &store,
        NewSession {
            session: None,
            boot_id,
            ts: Timestamp::now(),
            app_version: "smoke".into(),
            host: HostIdent::detect(&root),
            recorder_config: RecorderConfig::default(),
        },
        WriterConfig::default(),
    )
    .expect("create");
    for (i, (id, unit, src)) in
        [("load.1min", Unit::Ratio, "/proc/loadavg"), ("mem.available", Unit::Bytes, "/proc/meminfo")]
            .into_iter()
            .enumerate()
    {
        let desc = MetricDesc {
            id: MetricId::new(id),
            unit,
            label: id.into(),
            source: src.into(),
            mapping_confidence: Confidence::Verified,
        };
        w.append(&Record::MetricTable { index: i as u32, desc }).expect("table");
    }
    for _ in 0..30 {
        let kib = mem_available_kib(&root).map(|k| k * 1024.0);
        w.append(&Record::Metrics { ts: Timestamp::now(), values: vec![(0, load1(&root)), (1, kib)] }).expect("append");
        std::thread::sleep(Duration::from_millis(50));
    }
    let id = w.id().clone();
    w.finish(EndReason::CleanStop).expect("finish");

    let r = store.open_session(&id).expect("open");
    let info = r.info();
    println!(
        "session {} state {:?}, {} bytes, last sample {:?}",
        info.id.as_str(),
        info.state(),
        info.size_bytes,
        info.last_sample
    );
    let range = TimeRange::new(info.start_ms.unwrap_or(0), Timestamp::now().wall_ms + 1);
    for m in ["load.1min", "mem.available"] {
        let s = r.metric_series(&MetricId::new(m), range, 5, &CancelToken::new()).expect("series");
        let line: Vec<String> = s
            .buckets
            .iter()
            .map(|b| b.stats.map_or_else(|| format!("{:?}", b.status()), |x| format!("{:.2}..{:.2}", x.min, x.max)))
            .collect();
        println!("{m} ({:?}): {}", s.unit, line.join(" | "));
    }
    println!("recovery: clean = {}", r.recovery().is_clean());
}
