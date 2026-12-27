//! Per-pass GPU times of the Hypsi Bench presets, from timestamp queries.
//!
//! ```text
//! cargo run --release -p hypsicare-gpu --example frame_profile -- [--preset 720p|1080p|1440p|4k|8k|all] \
//!     [--frames 300] [--stride 12] [--warm-ms 1000] [--max-seconds 8] [--hardware] [--counts] [--integrity] \
//!     [--zoom LOG2] [--json]
//! ```
//!
//! `--zoom` draws through the user's view, zoomed in by that power of two, as the wheel does.
//!
//! Headless, on the software adapter unless `--hardware` is given. Profiled frame `k` is turntable frame
//! `k * stride`, so the defaults cover one full turn; `--max-seconds` may end a preset earlier, which the
//! output states. Two frames are in flight, as in the benchmark. `--counts` adds one frame (turntable frame 0)
//! with pipeline statistics per render pass. `--integrity` runs the benchmark's integrity pass (two renders on
//! fresh resources, compared bit for bit) at its own 480x270 settings and again at the preset's.

use hypsicare_core::CancelToken;
use hypsicare_gpu::bench::run_integrity_pass;
use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
use hypsicare_gpu::moose::profile::{FrameProfile, MAIN_PARTS, PassStatistics, ProfiledPass};
use hypsicare_gpu::moose::render::{MooseAssets, MooseRenderer, RendererOptions};
use hypsicare_gpu::moose::settings::BenchPreset;
use hypsicare_gpu::moose::view::ViewOffset;
use hypsicare_gpu::util::wait_submission;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::time::Instant;

const IN_FLIGHT: usize = 2;

struct Options {
    presets: Vec<BenchPreset>,
    frames: u32,
    stride: u32,
    warm_ms: u64,
    max_seconds: f64,
    counts: bool,
    integrity: bool,
    zoom: f32,
}

/// Median and 95th percentile (nearest rank), `None` without values.
fn summary(mut v: Vec<f64>) -> Option<(f64, f64)> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let median = if n.is_multiple_of(2) { (v[n / 2 - 1] + v[n / 2]) / 2.0 } else { v[n / 2] };
    Some((median, v[(n * 95).div_ceil(100).clamp(1, n) - 1]))
}

/// Renders frames with [`IN_FLIGHT`] of them queued, while `next` yields frame numbers.
/// Returns the CPU time of each encode and submit, in milliseconds.
fn run(r: &mut MooseRenderer, mut next: impl FnMut() -> Option<u32>) -> Result<Vec<f64>, String> {
    let gpu = r.gpu().clone();
    let wait = |i| wait_submission(&gpu.device, Some(i), None, Some(&gpu.faults)).map_err(|e| e.to_string());
    let mut pending: VecDeque<wgpu::SubmissionIndex> = VecDeque::new();
    let mut cpu = Vec::new();
    while let Some(frame) = next() {
        let t = Instant::now();
        pending.push_back(r.render_frame(frame));
        cpu.push(t.elapsed().as_secs_f64() * 1000.0);
        while pending.len() >= IN_FLIGHT {
            let Some(i) = pending.pop_front() else { break };
            wait(i)?;
        }
    }
    for i in pending {
        wait(i)?;
    }
    Ok(cpu)
}

fn profile(gpu: &GpuHandle, preset: BenchPreset, o: &Options) -> Result<Value, String> {
    let settings = preset.settings();
    let t = Instant::now();
    let assets = MooseAssets::build(settings.mesh, 4);
    let mut r =
        MooseRenderer::new(gpu, &settings, &assets, &RendererOptions::default(), None).map_err(|e| e.to_string())?;
    let setup_seconds = t.elapsed().as_secs_f64();
    r.set_view((o.zoom != 0.0).then_some(ViewOffset { zoom: o.zoom, ..ViewOffset::default() }));
    let info = r.info().clone();
    let mut out = json!({
        "preset": preset.name(),
        "width": settings.width,
        "height": settings.height,
        "msaa": info.msaa,
        "strands": info.strands,
        "mesh_triangles": info.triangles,
        "setup_seconds": setup_seconds,
        "notes": info.notes,
    });

    if o.frames > 0 {
        let warm = Instant::now();
        let mut k = 0u32;
        run(&mut r, || {
            (warm.elapsed().as_millis() < u128::from(o.warm_ms)).then(|| {
                k += 1;
                (k - 1) * o.stride
            })
        })?;
        let timestamps = r.enable_profiler(o.frames);
        let start = Instant::now();
        let mut k = 0u32;
        let cpu = run(&mut r, || {
            (k < o.frames && (k == 0 || start.elapsed().as_secs_f64() < o.max_seconds)).then(|| {
                k += 1;
                (k - 1) * o.stride
            })
        })?;
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(k);
        let frames: Vec<FrameProfile> = r.read_profile().map_err(|e| e.to_string())?;
        let stat = |v: Vec<f64>| match summary(v) {
            Some((median, p95)) => json!({ "median_ms": median, "p95_ms": p95 }),
            None => Value::Null,
        };
        let ms = |pick: &dyn Fn(&FrameProfile) -> Option<f64>| {
            stat(frames.iter().filter_map(pick).map(|ns| ns / 1e6).collect())
        };
        let mut passes = Vec::new();
        for p in ProfiledPass::ALL {
            let v = ms(&|f| f.pass_ns[p as usize]);
            if !v.is_null() {
                passes.push(json!({ "pass": p.name(), "time": v }));
            }
        }
        for (i, name) in MAIN_PARTS.iter().enumerate() {
            let v = ms(&|f| f.main_parts_ns[i]);
            if !v.is_null() {
                passes.push(json!({ "pass": name, "time": v }));
            }
        }
        out["timestamps"] = json!(timestamps);
        out["frames"] = json!(k);
        out["frames_requested"] = json!(o.frames);
        out["last_frame_number"] = json!((k - 1) * o.stride);
        out["passes"] = json!(passes);
        out["whole_frame"] = ms(&|f| Some(f.whole_ns()));
        out["frames_overlapping_previous"] = json!(frames.windows(2).filter(|w| w[1].begin_ns < w[0].end_ns).count());
        out["wall_ms_per_frame"] = json!(wall_ms);
        out["cpu_encode_submit"] = stat(cpu);
    }

    if o.counts {
        if r.enable_statistics() {
            r.reset();
            r.render_frame_blocking(0, None).map_err(|e| e.to_string())?;
            let counts: Vec<(ProfiledPass, PassStatistics)> = r.read_statistics().map_err(|e| e.to_string())?;
            out["counts"] = counts
                .iter()
                .map(|(p, s)| {
                    json!({
                        "pass": p.name(),
                        "vertex_invocations": s.vertex_invocations,
                        "clipper_invocations": s.clipper_invocations,
                        "clipper_primitives": s.clipper_primitives,
                        "fragment_invocations": s.fragment_invocations,
                    })
                })
                .collect();
        } else {
            out["counts"] = json!("unavailable: the device has no PIPELINE_STATISTICS_QUERY");
        }
    }
    if o.integrity {
        drop(r);
        let mut notes = Vec::new();
        for s in [None, Some(&settings)] {
            let report =
                run_integrity_pass(gpu, &assets, s, 4, &CancelToken::new(), None).map_err(|e| e.to_string())?;
            notes.push(report.note());
        }
        out["integrity"] = json!(notes);
    }
    let faults = gpu.faults.snapshot();
    if faults.any() {
        return Err(faults.messages.join("; "));
    }
    Ok(out)
}

fn print_table(v: &Value) {
    let integrity = v["integrity"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let f = |v: &Value| v.as_f64().map_or_else(|| "-".to_string(), |x| format!("{x:.3}"));
    println!(
        "\n== {} ({}x{}, MSAA x{}, {} strands, {} mesh triangles) setup {} s",
        v["preset"].as_str().unwrap_or("?"),
        v["width"],
        v["height"],
        v["msaa"],
        v["strands"],
        v["mesh_triangles"],
        f(&v["setup_seconds"])
    );
    for n in v["notes"].as_array().into_iter().flatten() {
        println!("note: {}", n.as_str().unwrap_or("?"));
    }
    if !v["frames"].is_null() {
        println!(
            "frames {} of {} (turntable frames 0..={})",
            v["frames"], v["frames_requested"], v["last_frame_number"]
        );
        if v["timestamps"] == json!(false) {
            println!("GPU timestamps are unavailable on this device (no TIMESTAMP_QUERY)");
        } else {
            println!("{:<14} {:>10} {:>10}", "pass", "median ms", "p95 ms");
            for p in v["passes"].as_array().into_iter().flatten() {
                let t = &p["time"];
                println!(
                    "{:<14} {:>10} {:>10}",
                    p["pass"].as_str().unwrap_or("?"),
                    f(&t["median_ms"]),
                    f(&t["p95_ms"])
                );
            }
            let w = &v["whole_frame"];
            println!("{:<14} {:>10} {:>10}", "whole frame", f(&w["median_ms"]), f(&w["p95_ms"]));
            println!("frames begun before the previous one ended: {}", v["frames_overlapping_previous"]);
        }
        println!("wall clock per frame: {} ms", f(&v["wall_ms_per_frame"]));
        let c = &v["cpu_encode_submit"];
        println!("CPU encode+submit:    {} ms median, {} ms p95", f(&c["median_ms"]), f(&c["p95_ms"]));
    }
    if let Some(counts) = v["counts"].as_array() {
        println!(
            "{:<12} {:>14} {:>14} {:>14} {:>14}",
            "counts", "vertex inv.", "clipper in", "clipper out", "fragment inv."
        );
        for c in counts {
            println!(
                "{:<12} {:>14} {:>14} {:>14} {:>14}",
                c["pass"].as_str().unwrap_or("?"),
                c["vertex_invocations"],
                c["clipper_invocations"],
                c["clipper_primitives"],
                c["fragment_invocations"]
            );
        }
    } else if let Some(s) = v["counts"].as_str() {
        println!("counts {s}");
    }
    for note in integrity {
        println!("{note}");
    }
}

fn usage(problem: &str) -> ! {
    eprintln!("{problem}");
    eprintln!(
        "usage: frame_profile [--preset 720p|1080p|1440p|4k|8k|all] [--frames N] [--stride N] [--warm-ms N] \
         [--max-seconds S] [--hardware] [--counts] [--integrity] [--zoom LOG2] [--json]"
    );
    std::process::exit(2);
}

fn main() {
    let mut o = Options {
        presets: BenchPreset::ALL.to_vec(),
        frames: 300,
        stride: 12,
        warm_ms: 1000,
        max_seconds: 8.0,
        counts: false,
        integrity: false,
        zoom: 0.0,
    };
    let (mut hardware, mut as_json) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage(&format!("{a} needs a value")));
        macro_rules! number {
            () => {
                value().parse().unwrap_or_else(|_| usage(&format!("{a} needs a number")))
            };
        }
        match a.as_str() {
            "--preset" => {
                let n = value();
                if !n.eq_ignore_ascii_case("all") {
                    o.presets = BenchPreset::ALL.into_iter().filter(|p| p.name().eq_ignore_ascii_case(&n)).collect();
                    if o.presets.is_empty() {
                        usage(&format!("unknown preset {n:?}"));
                    }
                }
            }
            "--frames" => o.frames = number!(),
            "--stride" => o.stride = number!(),
            "--warm-ms" => o.warm_ms = number!(),
            "--max-seconds" => o.max_seconds = number!(),
            "--zoom" => o.zoom = number!(),
            "--hardware" => hardware = true,
            "--counts" => o.counts = true,
            "--integrity" => o.integrity = true,
            "--json" => as_json = true,
            other => usage(&format!("unknown argument {other}")),
        }
    }
    let select = if hardware { AdapterSelect::Hardware } else { AdapterSelect::Software };
    let ctx = match create_headless_device(&select) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot create a headless device: {e}");
            std::process::exit(2);
        }
    };
    eprintln!("adapter: {}", ctx.info.summary());
    let gpu = GpuHandle::from_context(&ctx);
    let mut results = Vec::new();
    for preset in &o.presets {
        match profile(&gpu, *preset, &o) {
            Ok(v) => {
                if !as_json {
                    print_table(&v);
                }
                results.push(v);
            }
            Err(e) => {
                eprintln!("{}: {e}", preset.name());
                std::process::exit(1);
            }
        }
    }
    if as_json {
        println!("{}", json!({ "adapter": ctx.info.summary(), "presets": results }));
    }
}
