//! Renders Hypsi Bench stills at chosen turntable angles to PNG files on the software adapter, for art review.
//!
//! ```text
//! LP_NUM_THREADS=2 cargo run --release -p hypsicare-gpu --example render_still -- OUT_DIR \
//!     [--preset 720p|1080p|1440p|4k|8k] [--scale 4.0] [--width 960] [--height 540] [--mesh low|medium|high] \
//!     [--angles 0,45,90] [--no-sim] [--hardware] [--shot head|torso|feet|tail|belly]... \
//!     [--eye X,Y,Z --target X,Y,Z --fov DEG --name NAME] [--pitch DEG] [--zoom LOG2]
//! ```
//!
//! `--pitch` and `--zoom` draw the benchmark camera's stills through the user's view, as dragging and zooming do.
//!
//! Without `--preset` the stills use a 960x540 review configuration (Low density, MSAA x4, 2048 shadow maps).
//! `--preset` uses exactly the settings of that benchmark preset; `--scale`, `--width`, `--height`, `--mesh` and
//! `--no-sim` still override single values when given.
//!
//! Without `--shot` or `--eye` it renders the benchmark camera at each angle (`moose_NNN.png`, default angles
//! 0, 90, 180, 270). The shots `head`, `torso`, `feet`, `tail` and `belly` (`moose_NAME.png`) are review
//! close-ups with their own camera, all of the animal at angle 0; `--eye/--target/--fov` set a custom review
//! camera (world space, after the turntable) for the angles given. The review camera is for art review only:
//! the benchmark camera is fixed and cannot be set from settings.
//!
//! Never opens a window: it creates a headless Vulkan device on the CPU rasteriser (lavapipe) and renders
//! offscreen.

use glam::Vec3;
use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
use hypsicare_gpu::moose::coat::DensityPreset;
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::render::{MooseAssets, MooseRenderer, RendererOptions};
use hypsicare_gpu::moose::scene::ReviewCamera;
use hypsicare_gpu::moose::settings::{
    BenchPreset, LightingQuality, QualitySettings, ReflectionMode, ShadowSettings, SimMode,
};
use hypsicare_gpu::moose::view::ViewOffset;
use std::path::PathBuf;
use std::time::Instant;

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

/// Review close-ups, all of the animal at angle 0: eye, target and vertical field of view.
fn named_shot(name: &str) -> Option<Shot> {
    let (eye, target, fov_deg) = match name {
        "head" => (Vec3::new(1.05, 2.33, 2.6), Vec3::new(1.2, 2.22, 0.0), 18.0),
        "torso" => (Vec3::new(0.6, 1.5, 4.0), Vec3::new(0.5, 1.3, 0.0), 26.0),
        "feet" => (Vec3::new(0.7, 0.5, 3.0), Vec3::new(0.5, 0.25, 0.0), 22.0),
        "tail" => (Vec3::new(-1.6, 1.2, 3.2), Vec3::new(-1.2, 0.7, 0.0), 30.0),
        "belly" => (Vec3::new(1.6, 0.15, 2.6), Vec3::new(0.4, 1.1, 0.0), 36.0),
        _ => return None,
    };
    Some(Shot { name: name.to_string(), deg: 0, camera: Some(ReviewCamera { eye, target, fov_deg }) })
}

/// The benchmark preset called `name`.
fn preset_by_name(name: &str) -> Option<BenchPreset> {
    BenchPreset::ALL.into_iter().find(|p| p.name().eq_ignore_ascii_case(name))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut out = PathBuf::from("target/moose-stills");
    let (mut scale, mut width, mut height) = (None::<f32>, None::<u32>, None::<u32>);
    let mut mesh = None::<MeshQuality>;
    let mut no_sim = false;
    let mut preset = None::<BenchPreset>;
    let mut hardware = false;
    let mut view = ViewOffset::default();
    let mut angles: Option<Vec<u32>> = None;
    let mut shots: Vec<Shot> = Vec::new();
    let (mut eye, mut target, mut fov, mut custom_name) = (None, None, 28.0f32, None::<String>);
    let mut first = true;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--preset" => {
                let n = args.next().unwrap_or_default();
                preset = preset_by_name(&n);
                if preset.is_none() {
                    eprintln!("unknown preset {n:?} (720p, 1080p, 1440p, 4k, 8k)");
                    std::process::exit(2);
                }
            }
            "--scale" => scale = args.next().and_then(|v| v.parse().ok()).or(scale),
            "--width" => width = args.next().and_then(|v| v.parse().ok()).or(width),
            "--height" => height = args.next().and_then(|v| v.parse().ok()).or(height),
            "--mesh" => {
                mesh = Some(match args.next().as_deref() {
                    Some("high") => MeshQuality::High,
                    Some("low") => MeshQuality::Low,
                    _ => MeshQuality::Medium,
                })
            }
            "--no-sim" => no_sim = true,
            "--hardware" => hardware = true,
            "--pitch" => view.pitch = args.next().and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0).to_radians(),
            "--zoom" => view.zoom = args.next().and_then(|v| v.parse().ok()).unwrap_or(0.0),
            "--angles" => {
                angles =
                    Some(args.next().unwrap_or_default().split(',').filter_map(|v| v.trim().parse().ok()).collect());
            }
            "--shot" => {
                let n = args.next().unwrap_or_default();
                match named_shot(&n) {
                    Some(sh) => shots.push(sh),
                    None => eprintln!("unknown shot {n:?} (head, torso, feet, tail, belly)"),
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
    let mut settings = preset.map_or(
        QualitySettings {
            width: 960,
            height: 540,
            density: DensityPreset::Low,
            strand_scale: 4.0,
            sim: SimMode::Guard,
            shadows: ShadowSettings { resolution: 2048, key_and_rims: true },
            reflection: ReflectionMode::BodyAndFur,
            msaa: 4,
            lighting: LightingQuality::High,
            mesh: MeshQuality::Medium,
        },
        BenchPreset::settings,
    );
    settings.width = width.unwrap_or(settings.width);
    settings.height = height.unwrap_or(settings.height);
    settings.strand_scale = scale.unwrap_or(settings.strand_scale);
    settings.mesh = mesh.unwrap_or(settings.mesh);
    if no_sim {
        settings.sim = SimMode::Off;
    }
    let t = Instant::now();
    let assets = MooseAssets::build(settings.mesh, 4);
    eprintln!("meshes: {} triangles in {:.1}s", assets.meshes.triangle_count(), t.elapsed().as_secs_f64());
    let opts = RendererOptions { gen_threads: 4 };
    let mut r = MooseRenderer::new(&gpu, &settings, &assets, &opts, None).expect("renderer");
    eprintln!("renderer: {:?}", r.info());
    for shot in shots {
        // 3600 frames per 360 degrees. Angle 0 is taken a turn later, so that it too has been simulated.
        let frame = if shot.deg == 0 { 3600 } else { shot.deg * 10 };
        let t = Instant::now();
        r.set_review_camera(shot.camera);
        r.set_view((view != ViewOffset::default()).then_some(view));
        r.reset();
        r.simulate(frame.saturating_sub(90)..frame);
        r.render_frame_blocking(frame, None).expect("render");
        let img = r.read_output(None).expect("readback");
        let path = out.join(format!("moose_{}.png", shot.name));
        img.save_png(&path).expect("save png");
        eprintln!("{} ({:.1}s)", path.display(), t.elapsed().as_secs_f64());
    }
}
