//! Micro benchmark of the store's write and read overhead (no external benchmark framework).
//!
//! Writes a realistic mix (a 40-metric sample batch per tick, one event for every 10th tick, a checkpoint
//! every 500 ticks; frame sizes are measured on the first tick) into a temporary directory, then reads it back through the index. Bounded to about
//! 8 MiB of data. Run with `cargo run --release -p hypsicare-store --example store_overhead`.

use hypsicare_core::{
    BootId, CancelToken, EndReason, Event, EventOrigin, EventSource, HostIdent, MetricDesc, MetricId, Reading, Record,
    RecorderConfig, Severity, TimeRange, Timestamp, Unit,
};
use hypsicare_store::{EventQuery, KindSet, NewSession, RecordKind, SessionWriter, Store, WriterConfig};
use std::time::{Duration, Instant};

const TICKS: i64 = 5_000;
const METRICS: u32 = 40;

fn main() {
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

    let started = Instant::now();
    let (mut metric_bytes, mut metric_recs, mut event_bytes, mut event_recs) = (0_u64, 0_u64, 0_u64, 0_u64);
    let framed = |r: &Record| hypsicare_store::format::encode_record(r).map_or(0, |p| p.len() as u64 + 8);
    for tick in 0..TICKS {
        let ts = Timestamp::new(t0 + tick * 100, u64::try_from(tick).unwrap_or(0) * 100_000_000);
        let values =
            (0..METRICS).map(|i| (i, Reading::Value(f64::from(i) * 1.5 + (tick % 100) as f64 / 7.0))).collect();
        let rec = Record::Metrics { ts, values };
        if tick == 0 {
            // Size of one frame, measured outside the timed loop's hot path only once.
            metric_bytes = framed(&rec);
            metric_recs = 1;
        }
        w.append(&rec).expect("append metrics");
        if tick % 10 == 0 {
            let ev = Event::new(
                ts,
                Severity::Notice,
                EventSource::Journal,
                format!("systemd[1]: Started synthetic unit number {tick}.service - benchmark"),
                EventOrigin::new("journal", format!("s=bench;i={tick}")),
            );
            let rec = Record::Event(ev);
            if tick == 0 {
                event_bytes = framed(&rec);
                event_recs = 1;
            }
            w.append(&rec).expect("append event");
        }
        if tick % 500 == 499 {
            w.checkpoint().expect("checkpoint");
        }
    }
    let elapsed = started.elapsed();
    let id = w.id().clone();
    let report = w.finish(EndReason::CleanStop).expect("finish");
    let s = report.stats;
    println!("write: {} records in {:.3} s", s.records_written, elapsed.as_secs_f64());
    println!("  records/s       : {:.0}", s.records_written as f64 / elapsed.as_secs_f64());
    println!("  bytes/s         : {:.1} MiB/s", s.bytes_written as f64 / elapsed.as_secs_f64() / 1_048_576.0);
    println!(
        "  bytes/record    : metrics batch ({METRICS} values) {} B, event {} B",
        metric_bytes / metric_recs,
        event_bytes / event_recs
    );
    println!("  bytes/value     : {:.1} B", metric_bytes as f64 / (metric_recs * u64::from(METRICS)) as f64);
    println!(
        "  append latency  : p50 {:?}  p99 {:?}  max {:?}",
        s.write_latency_p50, s.write_latency_p99, s.write_latency_max
    );
    println!("  fdatasync       : {} calls, total {:?}, max {:?}", s.fsync_count, s.fsync_total, s.fsync_max);
    println!("  session size    : {} B in {} segment(s)", s.session_bytes, s.segment_seq);

    let t = Instant::now();
    let r = store.open_session(&id).expect("open");
    println!("read: open {:?} (sidecar indexes, nothing scanned)", t.elapsed());
    let never = CancelToken::new();
    let range = TimeRange::new(t0, t0 + TICKS * 100);
    let t = Instant::now();
    let series = r.metric_series(&MetricId::new("cpu.core.7.util"), range, 200, &never).expect("series");
    println!("  one metric, whole session -> {} buckets: {:?}", series.buckets.len(), t.elapsed());
    let t = Instant::now();
    let narrow = TimeRange::new(t0 + TICKS * 50, t0 + TICKS * 50 + 2_000);
    let n = r.records(Some(narrow), KindSet::of(&[RecordKind::Metrics])).count();
    println!("  2 s window ({n} batches): {:?}", t.elapsed());
    let t = Instant::now();
    let page = r.events(&EventQuery { limit: 100, ..EventQuery::default() }, &never).expect("events");
    println!("  first 100 events: {} found in {:?}", page.events.len(), t.elapsed());
    println!("  recovery: {:?}", r.recovery());
}
