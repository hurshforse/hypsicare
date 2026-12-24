//! Renderer tests on the software adapter: small frames, no window, no surface.

use hypsicare_gpu::device::GpuHandle;
use hypsicare_gpu::moose::motion::{co_rotating_camera, measure_step};
use hypsicare_gpu::moose::render::{MooseRenderer, RendererOptions, RgbaFrame};
use hypsicare_gpu::moose::scene::FACING_THRESHOLD;
use hypsicare_gpu::moose::settings::{QualitySettings, ReflectionMode, SimMode};
use hypsicare_gpu::moose::view::{ViewDriver, ViewHandle, ViewOffset, ViewTarget};
use hypsicare_gpu::testutil::{shared_assets, software_gpu};

const OPTS: RendererOptions = RendererOptions { gen_threads: 2 };

fn render(gpu: &GpuHandle, s: &QualitySettings, frame: u32, warm: u32) -> RgbaFrame {
    let mut r = MooseRenderer::new(gpu, s, &shared_assets(), &OPTS, None).expect("renderer");
    r.simulate(frame.saturating_sub(warm)..frame);
    r.render_frame_blocking(frame, None).expect("render");
    r.read_output(None).expect("readback")
}

fn lum(p: [u8; 4]) -> f32 {
    0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2])
}

#[test]
fn identical_settings_give_identical_images() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let s = QualitySettings::tiny_test();
    let a = render(&gpu, &s, 3, 3);
    let b = render(&gpu, &s, 3, 3);
    assert_eq!(a.hash(), b.hash());
    assert_eq!(a.differing_pixels(&b), 0);
    // A different frame is a different picture (turntable + simulation move).
    let c = render(&gpu, &s, 900, 3);
    assert_ne!(a.hash(), c.hash());
    assert!(a.differing_pixels(&c) > 200);
}

#[test]
fn the_same_renderer_repeats_after_reset() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let s = QualitySettings::tiny_test();
    let mut r = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect("renderer");
    let run = |r: &mut MooseRenderer| {
        r.reset();
        for f in 0..4 {
            r.render_frame_blocking(f, None).expect("render");
        }
        r.read_output(None).expect("readback")
    };
    let a = run(&mut r);
    let b = run(&mut r);
    assert_eq!(a.hash(), b.hash());
}

#[test]
fn the_studio_frame_shows_green_plumage_and_warm_accents() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 480;
    s.height = 270;
    let img = render(&gpu, &s, 0, 4);
    let (w, h) = (img.width, img.height);

    for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
        let p = img.pixel(x, y);
        assert!(p[2] > p[0] && lum(p) < 90.0, "studio corner {x},{y}: {p:?}");
    }
    assert_ne!(img.pixel(0, 0), img.pixel(w / 2, 0), "the backdrop should have a gradient");

    let mut green = 0;
    let mut warm = 0;
    for y in h / 8..h * 7 / 8 {
        for x in w / 5..w * 4 / 5 {
            let [r, g, b, _] = img.pixel(x, y).map(i16::from);
            green += usize::from(g > r + 10 && g > b + 10);
            warm += usize::from(r > b + 20 && g > b + 12);
        }
    }
    assert!(green > 500, "only {green} green plumage pixels");
    assert!(warm > 50, "only {warm} warm accent pixels");
}

#[test]
fn the_floor_reflection_changes_pixels_below_the_mascot() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 480;
    s.height = 270;
    let on = render(&gpu, &s, 0, 0);
    s.reflection = ReflectionMode::Off;
    let off = render(&gpu, &s, 0, 0);

    let (w, h) = (off.width, off.height);
    let mut changed = 0;
    for y in h / 2..h {
        for x in w / 5..w * 4 / 5 {
            changed += usize::from((lum(on.pixel(x, y)) - lum(off.pixel(x, y))).abs() > 1.0);
        }
    }
    assert!(changed > 40, "only {changed} floor pixels change with reflections");
}

#[test]
fn simulation_moves_the_plumage() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.reflection = ReflectionMode::Off;
    s.sim = SimMode::Full;
    let mut r = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect("renderer");
    r.render_frame_blocking(0, None).expect("render");
    let rest = r.read_output(None).expect("readback");
    r.simulate(1..400);
    r.render_frame_blocking(0, None).expect("render");
    let moved = r.read_output(None).expect("readback");
    assert!(rest.differing_pixels(&moved) > 20, "400 simulated steps must visibly move some strands");
}

/// Renders the sequence of the plumage-motion test: `FRAMES` samples, `STEP` fixed 1/60 s steps apart (8 x 30 steps
/// = 4 s of simulated time), with a camera that turns with the animal so that it always covers the same pixels.
/// Returns the sequence of (simulation on, simulation off) frames.
fn motion_sequence(gpu: &GpuHandle, off_twice: bool) -> Vec<(RgbaFrame, RgbaFrame)> {
    const START: u32 = 1800;
    const STEP: u32 = 30;
    const FRAMES: u32 = 8;
    let mut s = QualitySettings::tiny_test();
    s.strand_scale = 0.1;
    s.reflection = ReflectionMode::Off;
    s.sim = SimMode::Guard;
    let mut off_s = s;
    off_s.sim = SimMode::Off;
    let assets = shared_assets();
    let mut on = MooseRenderer::new(gpu, &s, &assets, &OPTS, None).expect("renderer (on)");
    let mut off = MooseRenderer::new(gpu, &off_s, &assets, &OPTS, None).expect("renderer (off)");
    on.reset();
    let mut out = Vec::new();
    for k in 1..=FRAMES {
        let f = START + k * STEP;
        // Every frame in between is simulated too: one fixed step per frame, like a running benchmark.
        on.simulate(START + (k - 1) * STEP + 1..f);
        on.set_review_camera(Some(co_rotating_camera(f)));
        off.set_review_camera(Some(co_rotating_camera(f)));
        on.render_frame_blocking(f, None).expect("render (on)");
        off.render_frame_blocking(f, None).expect("render (off)");
        let a = on.read_output(None).expect("readback (on)");
        let b = off.read_output(None).expect("readback (off)");
        if off_twice && k == FRAMES {
            // Simulate calls and a second render at the same frame must not change a simulation-off picture.
            off.simulate(f - 5..f);
            off.render_frame_blocking(f, None).expect("render (off, again)");
            let again = off.read_output(None).expect("readback (off, again)");
            assert_eq!(again.differing_pixels(&b), 0, "a simulation-off frame depends on more than its number");
        }
        out.push((a, b));
    }
    out
}

#[test]
fn plumage_motion_is_visible_but_bounded_during_rotation() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let seq = motion_sequence(&gpu, true);
    let mut moved = 0;
    for pair in seq.windows(2) {
        let (prev, cur) = (&pair[0], &pair[1]);
        // Averaging over blocks smooths out strand coverage changes smaller than a pixel.
        let m = measure_step((&prev.0, &prev.1), (&cur.0, &cur.1), 0, 8, 0.5);
        let blocks = m.lit_blocks_in_regions + m.lit_blocks_elsewhere;
        assert!(m.changed * 5 < blocks, "{} of {blocks} blocks moved between samples", m.changed);
        let mean_delta = (m.energy_in_regions + m.energy_elsewhere) / blocks as f32;
        assert!(mean_delta < 3.0, "mean luminance change {mean_delta}");
        moved += m.changed;
    }
    assert!(moved > 0, "no plumage moved during the sequence");
}

#[test]
fn without_simulation_the_plumage_does_not_move() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.reflection = ReflectionMode::Off;
    s.sim = SimMode::Off;
    let assets = shared_assets();
    let mut r = MooseRenderer::new(&gpu, &s, &assets, &OPTS, None).expect("renderer");
    r.set_review_camera(Some(co_rotating_camera(2000)));
    r.render_frame_blocking(2000, None).expect("render");
    let first = r.read_output(None).expect("readback");
    // Hundreds of simulation steps requested, a reset, and 4 s later: the same picture, bit for bit.
    r.simulate(2001..2240);
    r.reset();
    r.render_frame_blocking(2000, None).expect("render");
    let again = r.read_output(None).expect("readback");
    assert_eq!(first.differing_pixels(&again), 0);
    let m = measure_step((&first, &first), (&again, &again), 0, 4, 1.0);
    assert_eq!((m.changed, m.silhouette_changed), (0, 0));
}

#[test]
fn msaa_is_clamped_to_the_device() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.msaa = 8;
    let r = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect("renderer");
    assert!(r.info().msaa <= 8 && gpu.render_caps().msaa.contains(&r.info().msaa));
    assert_eq!(r.settings().msaa, r.info().msaa);
}

#[test]
fn png_readback_round_trips() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let s = QualitySettings::tiny_test();
    let img = render(&gpu, &s, 1, 0);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mascot.png");
    img.save_png(&path).expect("png");
    let back = image::open(&path).expect("decode").to_rgb8();
    assert_eq!((back.width(), back.height()), (img.width, img.height));
    let p = img.pixel(160, 90);
    assert_eq!(back.get_pixel(160, 90).0, [p[0], p[1], p[2]]);
}

#[test]
fn zero_sized_or_oversized_targets_are_refused_cleanly() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 1_000_000;
    let e = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect_err("must refuse");
    assert!(matches!(e, hypsicare_gpu::error::GpuError::Unsupported(_)), "{e}");
    // Zero sizes used to be clamped to 1x1 silently while the caller believed it rendered its size.
    for edit in [
        |s: &mut QualitySettings| s.width = 0,
        |s: &mut QualitySettings| s.height = 0,
        |s: &mut QualitySettings| s.shadows.resolution = 0,
        |s: &mut QualitySettings| s.msaa = 3,
        |s: &mut QualitySettings| s.msaa = 0,
    ] {
        let mut s = QualitySettings::tiny_test();
        edit(&mut s);
        let e = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect_err("must refuse");
        assert!(matches!(e, hypsicare_gpu::error::GpuError::Unsupported(_)), "{e}");
    }
}

#[test]
fn memory_budget_estimate_is_in_the_right_ballpark() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let s = QualitySettings::tiny_test();
    let r = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect("renderer");
    let est = hypsicare_gpu::moose::settings::memory_budget(&s).total();
    let actual = r.gpu_bytes();
    // The estimate reserves 64 MiB for meshes; the two must agree within a factor of three.
    assert!(actual < est * 3 && est < actual * 3 + 64 * 1024 * 1024, "estimate {est} vs actual {actual}");
}

#[test]
fn benchmark_output_supports_direct_egui_sampling() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let s = QualitySettings::tiny_test();
    let mut renderer = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect("renderer");
    let output = renderer.output_texture().clone();
    assert!(output.usage().contains(wgpu::TextureUsages::TEXTURE_BINDING));
    let _view = output.create_view(&wgpu::TextureViewDescriptor {
        format: Some(wgpu::TextureFormat::Rgba8Unorm),
        ..Default::default()
    });
    for frame in [0, 1] {
        renderer.render_frame_blocking(frame, None).expect("render");
        assert_eq!(renderer.output_texture(), &output);
    }
}

// ---- The user's view ----

/// Settings with every strand simulated, so that any leak of the view into the simulation would show.
fn view_settings() -> QualitySettings {
    let mut s = QualitySettings::tiny_test();
    s.sim = SimMode::Full;
    s
}

fn some_view() -> ViewOffset {
    ViewOffset { yaw: 2.0, pitch: 0.6, zoom: 0.8, pan: [0.4, -0.2] }
}

/// Renders `frames`, drawing those inside `moved` from another view, and returns the last picture.
fn render_moving(r: &mut MooseRenderer, frames: std::ops::Range<u32>, moved: std::ops::Range<u32>) -> RgbaFrame {
    for f in frames {
        r.set_view(moved.contains(&f).then(some_view));
        r.render_frame_blocking(f, None).expect("render");
    }
    r.read_output(None).expect("readback")
}

#[test]
fn a_view_that_was_reset_leaves_no_trace() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let new = || MooseRenderer::new(&gpu, &view_settings(), &shared_assets(), &OPTS, None).expect("renderer");
    let untouched = render_moving(&mut new(), 0..4, 0..0);

    let mut r = new();
    let moved = render_moving(&mut r, 0..4, 0..4);
    assert!(moved.differing_pixels(&untouched) > 500, "the view must change the picture");
    // The way the interface does it: move, then reset, until the driver reports the fixed view again.
    let handle = ViewHandle::open();
    let mut driver = ViewDriver::default();
    handle.set(ViewTarget { yaw: 1.0, zoom: 1.0, held: true, ..ViewTarget::default() });
    r.set_view(driver.step(&handle, 0.0, 0.1));
    r.render_frame_blocking(0, None).expect("render");
    handle.set(ViewTarget { home: true, ..ViewTarget::default() });
    let mut view = driver.step(&handle, 0.0, 0.1);
    for _ in 0..100 {
        view = driver.step(&handle, 0.0, 0.1);
    }
    assert_eq!(view, None);
    r.set_view(view);
    r.reset();
    let again = render_moving(&mut r, 0..4, 0..0);
    assert_eq!(again.hash(), untouched.hash());
}

#[test]
fn moving_the_view_does_not_change_the_simulation() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let new = || MooseRenderer::new(&gpu, &view_settings(), &shared_assets(), &OPTS, None).expect("renderer");
    let untouched = render_moving(&mut new(), 0..11, 0..0);
    let moved = render_moving(&mut new(), 0..11, 5..10);
    assert_eq!(moved.hash(), untouched.hash(), "the frame after five moved frames is the untouched one");
}

/// Barbs that face away are skipped: the picture must be the one with every barb drawn.
#[test]
fn skipping_barbs_that_face_away_leaves_the_picture_alone() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 480;
    s.height = 270;
    // All the strands: with only a few, even skipping nearly every barb barely shows.
    s.strand_scale = 1.0;
    let mut r = MooseRenderer::new(&gpu, &s, &shared_assets(), &OPTS, None).expect("renderer");
    let mut shot = |frame, threshold: f32| {
        r.set_facing_threshold(threshold);
        r.reset();
        r.render_frame_blocking(frame, None).expect("render");
        r.read_output(None).expect("readback")
    };
    for frame in [0, 900, 1800, 2700] {
        let every = shot(frame, -2.0);
        let skipped = shot(frame, FACING_THRESHOLD);
        let (mut sum, mut worst, mut blocks) = (0.0f32, 0.0f32, 0u32);
        for by in 0..s.height / 8 {
            for bx in 0..s.width / 8 {
                let d: f32 = (0..64)
                    .map(|i| {
                        let (x, y) = (bx * 8 + i % 8, by * 8 + i / 8);
                        lum(skipped.pixel(x, y)) - lum(every.pixel(x, y))
                    })
                    .sum::<f32>()
                    .abs()
                    / 64.0;
                sum += d;
                worst = worst.max(d);
                blocks += 1;
            }
        }
        let mean = sum / blocks as f32;
        eprintln!("frame {frame}: mean {mean}, worst block {worst}");
        assert!(mean < 0.002 && worst < 1.0, "frame {frame}: mean {mean}, worst block {worst}");
    }
}
