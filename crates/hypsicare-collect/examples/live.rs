//! Samples this machine twice through every collector and prints each metric with its state.
//!
//! Read-only: it only reads `/proc`, `/sys` and (if present) loads NVML for read-only queries.
//! Run with `cargo run -p hypsicare-collect --example live`. With `-- --overhead [seconds] [interval ms]` it only
//! runs the sampler and reports what the collectors cost (use `--release` for real numbers).

use hypsicare_collect::sampler::{Sampler, SamplerConfig};
use hypsicare_collect::{
    Collector, CpuCollector, DiskCollector, GpuCollector, HwmonCollector, MemoryCollector, NetCollector,
    ProcessCollector, ProcessFilter,
};
use hypsicare_core::{CancelToken, MetricDesc, Reading, Sample, SysRoot};
use std::collections::HashMap;
use std::time::Duration;

fn show(name: &str, descs: &[MetricDesc], samples: &[Sample]) {
    let by_id: HashMap<&str, &MetricDesc> = descs.iter().map(|d| (d.id.0.as_str(), d)).collect();
    println!("== {name}: {} metrics", samples.len());
    for s in samples {
        let unit = by_id.get(s.metric.0.as_str()).map_or("", |d| d.unit.symbol());
        let conf = by_id.get(s.metric.0.as_str()).map_or_else(String::new, |d| format!("{:?}", d.mapping_confidence));
        match &s.value {
            Reading::Value(v) => println!("  {:<46} {:>16.3} {unit:<5} [{conf}]", s.metric.0, v),
            Reading::Unavailable(m) => println!("  {:<46} {:>16} {:<5} {}", s.metric.0, "-", "", m),
        }
    }
}

fn run(mut c: impl Collector) {
    let _ = c.sample();
    std::thread::sleep(Duration::from_millis(500));
    let s = c.sample();
    show(c.name(), &c.describe(), &s);
}

/// Runs every collector in the sampler for `run_for` and prints the wall and CPU time a round of each takes. The first
/// two rounds are left out of the averages: everything is new to the collectors then.
fn overhead(root: &SysRoot, run_for: Duration, interval: Duration) {
    let cancel = CancelToken::new();
    let gpu = GpuCollector::new(root);
    let mut procs = ProcessCollector::new(root);
    procs.set_gpu_source(gpu.usage_share());
    let sampler = Sampler::new(SamplerConfig { interval, ..SamplerConfig::default() })
        .with(CpuCollector::new(root))
        .with(MemoryCollector::new(root))
        .with(HwmonCollector::new(root))
        .with(NetCollector::new(root))
        .with(DiskCollector::new(root))
        .with(gpu)
        .with(procs);
    let handle = sampler.start(&cancel).expect("start sampler");
    std::thread::sleep(handle.interval() * 3 / 2);
    let start = handle.overhead();
    std::thread::sleep(run_for);
    let o = handle.overhead();
    let secs = (o.uptime - start.uptime).as_secs_f64();
    println!("== sampler overhead over {secs:.1}s at {} ms", handle.interval().as_millis());
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    for (a, b) in start.collectors.iter().zip(&o.collectors) {
        let rounds = (b.cycles - a.cycles).max(1) as f64;
        let wall = ms(b.mean_duration) * b.cycles as f64 - ms(a.mean_duration) * a.cycles as f64;
        println!(
            "  {:<8} rounds {rounds:>3} panics {} overruns {} wall/round {:>7.2} ms cpu/round {:>7.3} ms (first {:>7.2} ms) max {:>7.2} ms",
            b.name,
            b.panics,
            b.overruns,
            wall / rounds,
            ms(b.cpu_time.saturating_sub(a.cpu_time)) / rounds,
            ms(a.cpu_time) / a.cycles.max(1) as f64,
            ms(b.max_duration),
        );
    }
    println!(
        "  collector threads used {:.2}% of one CPU; live queue dropped {} batches",
        (o.collector_cpu - start.collector_cpu).as_secs_f64() / secs * 100.0,
        o.live.dropped
    );
    let t = std::time::Instant::now();
    handle.join();
    println!("  stopped in {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
}

fn main() {
    let root = SysRoot::real();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--overhead") {
        let num = |i: usize, default: u64| args.get(i).and_then(|v| v.parse().ok()).unwrap_or(default);
        overhead(&root, Duration::from_secs(num(1, 10)), Duration::from_millis(num(2, 1000)));
        return;
    }
    run(CpuCollector::new(&root));
    run(MemoryCollector::new(&root));
    run(HwmonCollector::new(&root));
    run(NetCollector::new(&root));
    run(DiskCollector::new(&root));
    let gpu = GpuCollector::new(&root);
    println!("== gpus: {:#?}", gpu.gpus());
    match gpu.nvml_status() {
        None => println!("== nvml: loaded"),
        Some(m) => println!("== nvml: unavailable ({m:?})"),
    }
    for i in gpu.driver_info() {
        println!("== driver info: {i:#?}");
    }
    run(gpu);
    let mut pc = ProcessCollector::new(&root);
    let _ = pc.snapshot();
    std::thread::sleep(Duration::from_millis(500));
    let snap = pc.snapshot();
    println!("== processes: {} (skipped {})", snap.processes.len(), snap.skipped);
    for p in snap.top_by_cpu(5) {
        println!(
            "  pid {:>7} {:<20} cpu {:>6.1}% rss {:>8} KiB user {} unit {:?}",
            p.pid,
            p.name,
            p.cpu_percent.value().copied().unwrap_or(f64::NAN),
            p.rss_bytes / 1024,
            p.user,
            p.unit()
        );
    }
    let own = snap.filter(&ProcessFilter { text: Some("live".into()), ..ProcessFilter::default() });
    println!("  search \"live\": {} hit(s); tree rows {}", own.len(), snap.tree().len());

    // Per-process GPU usage joined into the process table (NVML process list plus DRM fdinfo).
    let mut gpu2 = GpuCollector::new(&root);
    let mut pc2 = ProcessCollector::new(&root);
    pc2.set_gpu_source(gpu2.usage_share());
    let _ = gpu2.sample();
    std::thread::sleep(Duration::from_millis(500));
    let _ = gpu2.sample();
    let joined = pc2.snapshot();
    let mut users: Vec<_> = joined.processes.iter().filter(|p| !p.gpu.is_empty()).collect();
    users.sort_by_key(|p| std::cmp::Reverse(p.vram_bytes().unwrap_or(0)));
    println!("== processes using a GPU: {}", users.len());
    for p in users.iter().take(6) {
        for u in &p.gpu {
            println!(
                "  pid {:>7} {:<18} gpu {} via {:<6} vram {:?} util {:?}",
                p.pid, p.name, u.gpu_index, u.source, u.vram_bytes, u.gpu_percent
            );
        }
    }

    // Run the real sampler for a few seconds at the fastest allowed rate and report its own overhead.
    overhead(&root, Duration::from_secs(3), Duration::from_millis(250));
}
