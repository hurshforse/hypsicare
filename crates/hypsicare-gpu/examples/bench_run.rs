//! Runs a short Hypsi Bench on a chosen adapter and prints the adapters, progress and scores.
//!
//! ```text
//! LP_NUM_THREADS=2 cargo run --release -p hypsicare-gpu --example bench_run -- [--software|--hardware] [--frames 120] [--width 640] [--height 360]
//! ```
//!
//! Headless: no window, no surface. The default is the software adapter; `--hardware` is meant for a
//! single short smoke run (keep `--frames` small) and renders at low density.

use hypsicare_core::{CancelToken, DiagnosticTest, TestMismatch, TestProgress, TestSink};
use hypsicare_gpu::bench::{BenchConfig, MooseBench};
use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device, enumerate_adapters};
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::settings::{LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode};

struct PrintSink;

impl TestSink for PrintSink {
    fn progress(&self, p: TestProgress) {
        let fps = p.metrics.iter().find(|(k, _)| k == "fps").map_or(String::new(), |(_, v)| format!("{v:.1} fps"));
        eprintln!("[{}] {:?} {fps}", p.phase, p.fraction);
    }
    fn mismatch(&self, _m: TestMismatch) {}
    fn note(&self, s: String) {
        eprintln!("note: {s}");
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut frames, mut width, mut height) = (120u32, 640u32, 360u32);
    let mut select = AdapterSelect::Software;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--hardware" => select = AdapterSelect::Hardware,
            "--software" => select = AdapterSelect::Software,
            "--frames" => frames = args.next().and_then(|v| v.parse().ok()).unwrap_or(frames),
            "--width" => width = args.next().and_then(|v| v.parse().ok()).unwrap_or(width),
            "--height" => height = args.next().and_then(|v| v.parse().ok()).unwrap_or(height),
            other => eprintln!("ignoring {other}"),
        }
    }
    for a in enumerate_adapters() {
        eprintln!(
            "adapter: {} | vendor {} | {} | {} | driver {} {} | max buffer {} MiB",
            a.name,
            a.vendor_name,
            a.device_type,
            a.backend,
            a.driver,
            a.driver_info,
            a.max_buffer_size / (1024 * 1024)
        );
    }
    let ctx = match create_headless_device(&select) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot create a headless device: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("using: {}", ctx.info.summary());
    let gpu = GpuHandle::from_context(&ctx);
    let mut cfg = BenchConfig::tiny_test();
    cfg.integrity_settings = None;
    cfg.settings = QualitySettings {
        width,
        height,
        density: DensityPreset::Low,
        strand_scale: 1.0,
        sim: SimMode::Guard,
        shadows: ShadowSettings { resolution: 1024, key_and_rims: false },
        reflection: ReflectionMode::Off,
        msaa: 2,
        lighting: LightingQuality::Basic,
        mesh: MeshQuality::Medium,
    };
    cfg.frames = frames.min(300);
    cfg.warmup_frames = 10;
    cfg.gen_threads = 4;
    let spec = MooseBench::spec_for(&cfg, "bench_run".into());
    let mut bench = MooseBench::new(gpu, spec, false);
    let r = bench.run(&CancelToken::new(), &PrintSink);
    eprintln!("verdict: {:?}", r.verdict);
    for s in &r.scores {
        eprintln!("{:>34}: {:.3} {}", s.name, s.value, s.unit);
    }
    for n in &r.notes {
        eprintln!("note: {n}");
    }
}
