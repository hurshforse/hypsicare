//! Headless Hypsi Bench smoke run: Calf preset, 120 frames, software adapter, result as JSON on stdout.
//!
//! ```text
//! LP_NUM_THREADS=2 cargo run --release -p hypsicare-gpu --example bench_headless
//! ```
//!
//! This is a **shortened, non-comparable run**: the standard Calf benchmark renders 1800 frames, this
//! one 120 (with a 5-frame warm-up and no integrity pass), and it executes on a CPU rasteriser. Its
//! scores must never be compared with, or stored as, a real benchmark result. The printed JSON says so
//! in its `comparable` and `warning` fields. No window or surface is created.

use hypsicare_core::{CancelToken, DiagnosticTest, NullSink};
use hypsicare_gpu::bench::{BenchConfig, MooseBench};
use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
use hypsicare_gpu::moose::settings::BenchPreset;

const FRAMES: u32 = 120;

fn main() {
    let ctx = match create_headless_device(&AdapterSelect::Software) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("no software Vulkan adapter available: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("adapter: {}", ctx.info.summary());
    let gpu = GpuHandle::from_context(&ctx);
    let mut cfg = BenchConfig::preset(BenchPreset::Calf);
    cfg.frames = FRAMES;
    cfg.warmup_frames = 5;
    cfg.integrity_pass = false;
    cfg.gen_threads = 2;
    let spec = MooseBench::spec_for(&cfg, "Hypsi Bench headless smoke run (Calf, shortened)".into());
    let mut bench = MooseBench::new(gpu, spec, false);
    let result = bench.run(&CancelToken::new(), &NullSink);
    let doc = serde_json::json!({
        "comparable": false,
        "warning": format!(
            "SHORTENED RUN, NOT COMPARABLE: {FRAMES} frames instead of {}, software adapter, no integrity pass",
            BenchPreset::Calf.frames()
        ),
        "preset": "Calf",
        "adapter": ctx.info.summary(),
        "result": result,
    });
    match serde_json::to_string_pretty(&doc) {
        Ok(s) => println!("{s}"),
        Err(e) => {
            eprintln!("cannot serialise the result: {e}");
            std::process::exit(1);
        }
    }
}
