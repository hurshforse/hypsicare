//! Measures what the recorder costs on this machine: runs the real collectors for a while at a given
//! interval, writing to a temporary store, and prints the recorder's own measurements next to an
//! independent one (process CPU time over wall time).
//!
//! ```text
//! cargo run --release -p hypsicare-recorder --example overhead -- [interval_ms] [seconds] [--process] [--full]
//! ```
//!
//! By default only the collectors run (no journal, kernel log, service manager or inventory tool is touched):
//! that is the cost of sampling. With `--full` the recorder runs as `hypsicared run` does by default: it also
//! follows the journal and `/dev/kmsg`, polls the service manager and takes the inventory snapshot, which
//! reads the real machine (read-only). The printed scope line says which one was measured. Everything is
//! written to a temporary directory, and the control socket lives there too.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use hypsicare_core::Paths;
use hypsicare_recorder::config::CollectorKind;
use hypsicare_recorder::recorder::{Recorder, RecorderOptions};
use std::time::{Duration, Instant};

/// `utime + stime` of this process in seconds, straight from `/proc/self/stat` (a different source than the
/// recorder's own `CLOCK_PROCESS_CPUTIME_ID` reading).
fn proc_stat_cpu_seconds() -> f64 {
    let text = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let rest = text.rsplit_once(')').map_or("", |(_, r)| r);
    let f: Vec<&str> = rest.split_whitespace().collect();
    let get = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (get(11) + get(12)) / rustix::param::clock_ticks_per_second() as f64
}

fn main() {
    let mut interval_ms = 1000_u64;
    let mut seconds = 10_u64;
    let mut with_process = false;
    let mut full = false;
    let mut numbers = Vec::new();
    for a in std::env::args().skip(1) {
        if a == "--process" {
            with_process = true;
        } else if a == "--full" {
            full = true;
        } else if let Ok(n) = a.parse::<u64>() {
            numbers.push(n);
        } else {
            eprintln!("usage: overhead [interval_ms] [seconds] [--process] [--full]");
            std::process::exit(2);
        }
    }
    if let Some(n) = numbers.first() {
        interval_ms = *n;
    }
    if let Some(n) = numbers.get(1) {
        seconds = *n;
    }

    let dir = tempfile::Builder::new().prefix("hy").tempdir_in("/tmp").expect("temporary directory");
    let paths = Paths::under(dir.path());
    paths.ensure_dirs().expect("state directories");
    let mut opts = RecorderOptions::new(paths);
    if !full {
        opts = opts.hermetic();
        opts.settings.recorder.record_events = false;
    }
    opts.settings.recorder.metrics_interval_ms = interval_ms;
    if with_process {
        opts.settings.collectors.push(CollectorKind::Process);
    }
    let kinds: Vec<&str> = opts.settings.collectors.iter().map(|k| k.name()).collect();

    let cpu0 = proc_stat_cpu_seconds();
    let t0 = Instant::now();
    let rec = Recorder::start(opts).expect("start the recorder");
    std::thread::sleep(Duration::from_secs(seconds));
    let st = rec.status();
    let wall = t0.elapsed().as_secs_f64();
    let cpu = proc_stat_cpu_seconds() - cpu0;
    let report = rec.stop(hypsicare_core::EndReason::CleanStop);

    println!("interval {interval_ms} ms, {seconds} s, collectors: {}", kinds.join(","));
    println!(
        "  scope: {}",
        if full {
            "full default daemon (collectors + journal and kmsg followers + service polling + inventory at start and fingerprint checks)"
        } else {
            "collectors only (no event followers, no service polling, no inventory)"
        }
    );
    println!(
        "  independent CPU (utime+stime from /proc/self/stat over wall time, one core = 100 %, includes start-up): {:.2} %",
        100.0 * cpu / wall
    );
    let show = |name: &str, v: Option<f64>, unit: &str| match v {
        Some(x) => println!("  {name}: {x:.2} {unit}"),
        None => println!("  {name}: unavailable"),
    };
    show("recorder-reported CPU", st.overhead.cpu_percent.value().copied(), "%");
    show("RSS", st.overhead.rss_bytes.value().map(|b| *b as f64 / 1048576.0), "MiB");
    show("write rate", st.overhead.bytes_per_sec.value().copied(), "B/s");
    show("records", st.overhead.records_per_sec.value().copied(), "/s");
    show("write latency p99", st.overhead.write_latency_p99_ms.value().copied(), "ms");
    show("last fsync", st.overhead.last_fsync_ms.value().copied(), "ms");
    if let Some(s) = &st.session {
        println!(
            "  session bytes: {} in {} checkpoint(s), writer mode {:?}",
            s.session_bytes.value().copied().unwrap_or(0),
            s.checkpoints.value().copied().unwrap_or(0),
            s.writer_mode
        );
    }
    if let Some(q) = &st.queue {
        println!(
            "  queue: depth {:?}/{:?}, lagged sends {:?}, records lost {}",
            q.depth.value(),
            q.capacity.value(),
            q.lagged_sends.value(),
            q.records_lost
        );
    }
    for c in &st.collectors {
        println!(
            "  collector {:<10} cycles {:>4}  mean {:>6.2} ms  max {:>6.2} ms  overruns {}",
            c.name, c.cycles, c.mean_ms, c.max_ms, c.overruns
        );
    }
    println!("  clean end: {}", report.session_end_written);
}
