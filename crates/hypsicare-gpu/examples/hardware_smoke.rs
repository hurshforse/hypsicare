//! One bounded smoke pass on the real GPU: Moose Bench (Calf preset, at most 300 frames, offscreen, with the
//! integrity pass), a 64 MiB VRAM test and a short sustained GPU compute test. Prints one JSON document.
//!
//! ```text
//! cargo run --release -p hypsicare-gpu --example hardware_smoke -- [--frames 300] [--compute-ms 2000] [--vram-mib 64]
//! ```
//!
//! This is a **shortened, non-comparable** Moose Bench run (the standard Calf run renders 1800 frames); the
//! printed JSON says so. No window or surface is created. The limits are clamped: at most 300 frames, 5 s of
//! compute and 256 MiB of VRAM, so the example cannot be turned into a stress run by accident.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use hypsicare_core::{CancelToken, DiagnosticTest, NullSink};
use hypsicare_gpu::bench::{BenchConfig, MooseBench};
use hypsicare_gpu::compute::{ComputeMode, ComputeParams, GpuComputeTest};
use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
use hypsicare_gpu::moose::settings::BenchPreset;
use hypsicare_gpu::vram::VramTest;

fn main() {
    let (mut frames, mut compute_ms, mut vram_mib) = (300_u32, 2000_u64, 64_u64);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--frames" => frames = args.next().and_then(|v| v.parse().ok()).unwrap_or(frames),
            "--compute-ms" => compute_ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(compute_ms),
            "--vram-mib" => vram_mib = args.next().and_then(|v| v.parse().ok()).unwrap_or(vram_mib),
            other => eprintln!("ignoring {other}"),
        }
    }
    let (frames, compute_ms, vram_mib) = (frames.clamp(10, 300), compute_ms.clamp(100, 5000), vram_mib.clamp(1, 256));
    let ctx = match create_headless_device(&AdapterSelect::Hardware) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("no hardware adapter available: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("adapter: {}", ctx.info.summary());
    let gpu = GpuHandle::from_context(&ctx);
    let cancel = CancelToken::new();

    let mut cfg = BenchConfig::preset(BenchPreset::Calf);
    cfg.frames = frames;
    cfg.warmup_frames = 10;
    cfg.integrity_pass = true;
    cfg.gen_threads = 4;
    let spec = MooseBench::spec_for(&cfg, "Moose Bench hardware smoke run (Calf, shortened)".into());
    let bench = MooseBench::new(gpu.clone(), spec, false).run(&cancel, &NullSink);

    let vram_spec = VramTest::default_spec(Some(vram_mib * 1024 * 1024));
    let vram = VramTest::new(gpu.clone(), vram_spec, false).run(&cancel, &NullSink);

    let mut compute_spec = GpuComputeTest::default_spec(ComputeMode::Sustained);
    let params = ComputeParams { mode: ComputeMode::Sustained, duration_ms: compute_ms, ..ComputeParams::default() };
    compute_spec.params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
    let compute = GpuComputeTest::new(gpu, compute_spec, false).run(&cancel, &NullSink);

    let doc = serde_json::json!({
        "comparable": false,
        "warning": format!(
            "SHORTENED RUNS, NOT COMPARABLE: Moose Bench {frames} frames instead of {}",
            BenchPreset::Calf.frames()
        ),
        "adapter": ctx.info.summary(),
        "moose_bench_calf": bench,
        "vram": vram,
        "gpu_compute": compute,
    });
    match serde_json::to_string_pretty(&doc) {
        Ok(s) => println!("{s}"),
        Err(e) => {
            eprintln!("cannot serialise the result: {e}");
            std::process::exit(1);
        }
    }
}
