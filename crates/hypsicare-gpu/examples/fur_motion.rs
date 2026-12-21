//! Renders a short fur-motion sequence on the software adapter and reports where the strands move.
//!
//! ```text
//! LP_NUM_THREADS=2 cargo run --release -p hypsicare-gpu --example fur_motion -- OUT_DIR \
//!     [--frames 24] [--step 10] [--start 1800] [--scale 0.3] [--width 640] [--height 360]
//! ```
//!
//! Frame `k` (1-based) is rendered after `k * step` fixed 1/60 s simulation steps, so the defaults (24 frames,
//! 10 steps apart) span 4 s of simulated time. The review camera turns with the animal, so it lands on the same
//! pixels in every frame. Every frame is rendered twice,
//! once with the fur simulation on and once with it off, and the two are differenced: the result is fur
//! motion alone, without the turntable's rotation. Writes `fur_heat.png` (summed frame-to-frame change of the fur's contribution over the
//! sequence) and the last frame's on/off pair, and prints per-frame statistics.
//!
//! Never opens a window: headless Vulkan on the CPU rasteriser.

use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::motion::{co_rotating_camera, mane_and_bell_discs, measure_step};
use hypsicare_gpu::moose::render::{MooseAssets, MooseRenderer, RendererOptions, RgbaFrame};
use hypsicare_gpu::moose::settings::{LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode};
use std::path::PathBuf;

fn settings(sim: SimMode, scale: f32, width: u32, height: u32) -> QualitySettings {
    QualitySettings {
        width,
        height,
        density: DensityPreset::Low,
        strand_scale: scale,
        sim,
        shadows: ShadowSettings { resolution: 1024, key_and_rims: true },
        reflection: ReflectionMode::Off,
        msaa: 4,
        lighting: LightingQuality::Standard,
        mesh: MeshQuality::Medium,
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out = PathBuf::from("target/moose-stills/fur-motion");
    let (mut frames, mut step, mut start, mut scale, mut width, mut height) = (24u32, 10u32, 1800u32, 0.3f32, 640, 360);
    let mut first = true;
    while let Some(a) = args.next() {
        let mut num = |dst: &mut u32| *dst = args.next().and_then(|v| v.parse().ok()).unwrap_or(*dst);
        match a.as_str() {
            "--frames" => num(&mut frames),
            "--step" => num(&mut step),
            "--start" => num(&mut start),
            "--width" => num(&mut width),
            "--height" => num(&mut height),
            "--scale" => scale = args.next().and_then(|v| v.parse().ok()).unwrap_or(scale),
            _ if first => out = PathBuf::from(a),
            other => eprintln!("ignoring argument {other}"),
        }
        first = false;
    }
    std::fs::create_dir_all(&out).expect("create output dir");
    let ctx = match create_headless_device(&AdapterSelect::Software) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot create a headless device: {e}");
            std::process::exit(2);
        }
    };
    let gpu = GpuHandle::from_context(&ctx);
    let assets = MooseAssets::build(MeshQuality::Medium, 4);
    let opts = RendererOptions { gen_threads: 4 };
    let mut on = MooseRenderer::new(&gpu, &settings(SimMode::Guard, scale, width, height), &assets, &opts, None)
        .expect("renderer (sim on)");
    let mut off = MooseRenderer::new(&gpu, &settings(SimMode::Off, scale, width, height), &assets, &opts, None)
        .expect("renderer (sim off)");
    on.reset();
    let mut heat = vec![0u32; (width * height) as usize];
    let (mut last_on, mut last_off): (Option<RgbaFrame>, Option<RgbaFrame>) = (None, None);
    println!(
        "frame  sim_s  lit  moved_blocks  in_mane_bell  silhouette_drift  dens_regions dens_elsewhere (moved: fur contribution changed since the previous sample)"
    );
    for k in 1..=frames {
        let f = start + k * step;
        on.simulate(start + (k - 1) * step + 1..f);
        on.set_review_camera(Some(co_rotating_camera(f)));
        off.set_review_camera(Some(co_rotating_camera(f)));
        on.render_frame_blocking(f, None).expect("render on");
        let a = on.read_output(None).expect("read on");
        off.render_frame_blocking(f, None).expect("render off");
        let b = off.read_output(None).expect("read off");
        let m = match (&last_on, &last_off) {
            (Some(pa), Some(pb)) => measure_step((pa, pb), (&a, &b), 0, 12, 3.0),
            _ => measure_step((&a, &b), (&a, &b), 0, 12, 3.0),
        };
        let (pa, pb) = (last_on.as_ref().unwrap_or(&a), last_off.as_ref().unwrap_or(&b));
        println!(
            "{f:5}  {:5.2}  {:5}  {:7}  {:12}  {:5}  {:6.3} {:6.3}",
            (k * step) as f32 / 60.0,
            m.lit,
            m.changed,
            m.changed_in_regions,
            m.silhouette_changed,
            m.density_in_regions(),
            m.density_elsewhere()
        );
        for (i, h) in heat.iter_mut().enumerate() {
            let d = |f: &RgbaFrame, g: &RgbaFrame| {
                (0..3).map(|c| i32::from(f.rgba[i * 4 + c]) - i32::from(g.rgba[i * 4 + c])).sum::<i32>()
            };
            *h += (d(&a, &b) - d(pa, pb)).unsigned_abs();
        }
        last_on = Some(a);
        last_off = Some(b);
    }
    let peak = heat.iter().copied().max().unwrap_or(1).max(1);
    let mut rgba = Vec::with_capacity(heat.len() * 4);
    for h in &heat {
        let v = ((*h as f32 / peak as f32).sqrt() * 255.0) as u8;
        rgba.extend_from_slice(&[v, v, v, 255]);
    }
    let heat_img = RgbaFrame { width, height, rgba };
    heat_img.save_png(&out.join("fur_heat.png")).expect("save heat map");
    if let (Some(a), Some(b)) = (last_on, last_off) {
        a.save_png(&out.join("last_sim_on.png")).expect("save");
        b.save_png(&out.join("last_sim_off.png")).expect("save");
        for (i, d) in mane_and_bell_discs(0, width, height).iter().enumerate() {
            println!("region {i}: centre ({:.0}, {:.0}) radius {:.0} px", d.x, d.y, d.r);
        }
    }
}
