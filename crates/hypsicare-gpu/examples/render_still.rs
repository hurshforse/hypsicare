//! Renders Moose Bench stills at chosen turntable angles to PNG files on the software adapter, for art review.
//!
//! ```text
//! LP_NUM_THREADS=2 cargo run --release -p hypsicare-gpu --example render_still -- OUT_DIR \
//!     [--scale 4.0] [--width 960] [--height 540] [--mesh low|medium|high] [--angles 0,45,90] [--no-sim] [--hardware] \
//!     [--shot head|shoulder|hoof|face]... [--eye X,Y,Z --target X,Y,Z --fov DEG --name NAME]
//! ```
//!
//! Without `--shot` or `--eye` it renders the benchmark camera at each angle (`moose_NNN.png`, default angles
//! 0, 90, 180, 270). `--shot head` (the head turned slightly off head-on so that both eyes and their catchlights show,
//! `moose_head.png`), `--shot shoulder` (shoulder and mane fur detail, `moose_shoulder.png`), `--shot hoof`
//! (front hoof, stocking and the floor reflection beneath, `moose_hoof.png`) and `--shot face` (head-on face,
//! `moose_face.png`) are review close-ups with their own camera and default
//! angle; `--eye/--target/--fov` set a custom review camera (world space, after the turntable) for the angles
//! given. The review camera is for art review only: the benchmark camera is fixed and cannot be set from
//! settings.
//!
//! Never opens a window: it creates a headless Vulkan device on the CPU rasteriser (lavapipe) and renders
//! offscreen.

use glam::Vec3;
use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::render::{MooseAssets, MooseRenderer, RendererOptions};
use hypsicare_gpu::moose::scene::ReviewCamera;
use hypsicare_gpu::moose::settings::{LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode};
use std::path::PathBuf;
use std::time::Instant;

/// Rotates a body-frame point by the turntable angle (degrees), as the shaders do.
fn turntable(p: Vec3, deg: f32) -> Vec3 {
    let (s, c) = deg.to_radians().sin_cos();
    Vec3::new(c * p.x + s * p.z, p.y, -s * p.x + c * p.z)
}

fn parse_vec3(s: &str) -> Option<Vec3> {
    let v: Vec<f32> = s.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    (v.len() == 3).then(|| Vec3::new(v[0], v[1], v[2]))
}

/// One still to render: file stem, turntable angle in degrees and an optional review camera.
struct Shot {
    name: String,
    deg: u32,
    camera: Option<ReviewCamera>,
}

fn named_shot(name: &str) -> Option<Shot> {
    let (deg, target, offset, fov) = match name {
        // Head three-quarter view, turned 12 degrees off head-on so that both eyes and their catchlights show.
        "head" => (284, Vec3::new(1.68, 1.66, 0.0), Vec3::new(0.0, 0.03, 2.6), 21.0),
        // Shoulder hump and mane fur from the side.
        "shoulder" => (10, Vec3::new(0.70, 1.90, 0.05), Vec3::new(0.0, 0.10, 2.4), 24.0),
        // Front hooves, lower legs and the floor reflection beneath them.
        "hoof" => (0, Vec3::new(0.60, 0.22, 0.0), Vec3::new(0.0, 0.25, 2.6), 22.0),
        // Face seen head-on: both eyes with their catchlights, the muzzle and the nostrils.
        "face" => (275, Vec3::new(1.74, 1.72, 0.0), Vec3::new(0.0, 0.05, 3.0), 18.0),
        _ => return None,
    };
    let t = turntable(target, deg as f32);
    Some(Shot { name: name.to_string(), deg, camera: Some(ReviewCamera { eye: t + offset, target: t, fov_deg: fov }) })
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out = PathBuf::from("target/moose-stills");
    let (mut scale, mut width, mut height) = (4.0f32, 960u32, 540u32);
    let mut mesh = MeshQuality::Medium;
    let mut sim = SimMode::Guard;
    let mut hardware = false;
    let mut angles: Option<Vec<u32>> = None;
    let mut shots: Vec<Shot> = Vec::new();
    let (mut eye, mut target, mut fov, mut custom_name) = (None, None, 28.0f32, None::<String>);
    let mut first = true;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--scale" => scale = args.next().and_then(|v| v.parse().ok()).unwrap_or(scale),
            "--width" => width = args.next().and_then(|v| v.parse().ok()).unwrap_or(width),
            "--height" => height = args.next().and_then(|v| v.parse().ok()).unwrap_or(height),
            "--mesh" => {
                mesh = match args.next().as_deref() {
                    Some("high") => MeshQuality::High,
                    Some("low") => MeshQuality::Low,
                    _ => MeshQuality::Medium,
                }
            }
            "--no-sim" => sim = SimMode::Off,
            "--hardware" => hardware = true,
            "--angles" => {
                angles =
                    Some(args.next().unwrap_or_default().split(',').filter_map(|v| v.trim().parse().ok()).collect());
            }
            "--shot" => {
                let n = args.next().unwrap_or_default();
                match named_shot(&n) {
                    Some(sh) => shots.push(sh),
                    None => eprintln!("unknown shot {n:?} (head, shoulder, hoof, face)"),
                }
            }
            "--eye" => eye = args.next().and_then(|v| parse_vec3(&v)),
            "--target" => target = args.next().and_then(|v| parse_vec3(&v)),
            "--fov" => fov = args.next().and_then(|v| v.parse().ok()).unwrap_or(fov),
            "--name" => custom_name = args.next(),
            _ if first => out = PathBuf::from(a),
            other => eprintln!("ignoring argument {other}"),
        }
        first = false;
    }
    std::fs::create_dir_all(&out).expect("create output dir");
    if let (Some(eye), Some(target)) = (eye, target) {
        let cam = ReviewCamera { eye, target, fov_deg: fov };
        for deg in angles.clone().unwrap_or_else(|| vec![0]) {
            let name = custom_name.clone().unwrap_or_else(|| "custom".to_string());
            shots.push(Shot { name: format!("{name}_{:03}", deg % 360), deg: deg % 360, camera: Some(cam) });
        }
    } else if shots.is_empty() {
        for deg in angles.clone().unwrap_or_else(|| vec![0, 90, 180, 270]) {
            shots.push(Shot { name: format!("{:03}", deg % 360), deg: deg % 360, camera: None });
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
    let t = Instant::now();
    let assets = MooseAssets::build(mesh, 4);
    eprintln!("meshes: {} triangles in {:.1}s", assets.meshes.triangle_count(), t.elapsed().as_secs_f64());
    let settings = QualitySettings {
        width,
        height,
        density: DensityPreset::Low,
        strand_scale: scale,
        sim,
        shadows: ShadowSettings { resolution: 2048, key_and_rims: true },
        reflection: ReflectionMode::BodyAndFur,
        msaa: 4,
        lighting: LightingQuality::High,
        mesh,
    };
    let opts = RendererOptions { gen_threads: 4 };
    let mut r = MooseRenderer::new(&gpu, &settings, &assets, &opts, None).expect("renderer");
    eprintln!("renderer: {:?}", r.info());
    for shot in shots {
        let frame = shot.deg * 10; // 3600 frames per 360 degrees
        let t = Instant::now();
        r.set_review_camera(shot.camera);
        r.reset();
        r.simulate(frame.saturating_sub(90)..frame);
        r.render_frame_blocking(frame, None).expect("render");
        let img = r.read_output(None).expect("readback");
        let path = out.join(format!("moose_{}.png", shot.name));
        img.save_png(&path).expect("save png");
        eprintln!("{} ({:.1}s)", path.display(), t.elapsed().as_secs_f64());
    }
}
