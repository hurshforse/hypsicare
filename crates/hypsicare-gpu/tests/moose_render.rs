//! Renderer tests on the software adapter: small frames, no window, no surface.

use hypsicare_gpu::device::GpuHandle;
use hypsicare_gpu::moose::motion::{co_rotating_camera, measure_step};
use hypsicare_gpu::moose::render::{MooseRenderer, RendererOptions, RgbaFrame};
use hypsicare_gpu::moose::settings::{QualitySettings, ReflectionMode, SimMode};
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

fn is_black(p: [u8; 4]) -> bool {
    p[0] == 0 && p[1] == 0 && p[2] == 0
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
fn the_picture_has_the_structure_of_the_concept() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 480;
    s.height = 270;
    s.strand_scale = 0.3;
    let img = render(&gpu, &s, 1800, 4);
    let (w, h) = (img.width, img.height);
    // Background corners are pure black.
    for (x0, y0) in [(0, 0), (w - 12, 0), (0, h - 12), (w - 12, h - 12)] {
        for y in y0..y0 + 12 {
            for x in x0..x0 + 12 {
                assert!(is_black(img.pixel(x, y)), "corner pixel ({x},{y}) is {:?}", img.pixel(x, y));
            }
        }
    }
    // The animal occupies the centre.
    let mut lit_centre = 0;
    let mut total_centre = 0;
    for y in h / 4..h * 3 / 4 {
        for x in w * 3 / 10..w * 7 / 10 {
            total_centre += 1;
            if !is_black(img.pixel(x, y)) {
                lit_centre += 1;
            }
        }
    }
    assert!(lit_centre * 100 > total_centre * 45, "{lit_centre}/{total_centre} centre pixels are lit");
    // Rim light: the silhouette band (animal pixels within 3 px of the pure-black background) is brighter on
    // average than the body. At 180 degrees the key light is in front and the two rim lights are behind
    // the animal, so the band is what they draw.
    let (mean_band, mean_body) = band_and_body(&img);
    eprintln!("silhouette band {mean_band:.1}, body {mean_body:.1}");
    assert!(mean_band > mean_body * 1.12, "silhouette band {mean_band} vs body {mean_body}");
}

/// Mean luminance of the silhouette band and of the body interior (rows above the floor area only).
fn band_and_body(img: &RgbaFrame) -> (f32, f32) {
    let (w, h) = (img.width, img.height);
    let (mut band, mut body) = (Vec::new(), Vec::new());
    for y in 3..h - 3 {
        for x in 3..w - 3 {
            let p = img.pixel(x, y);
            if is_black(p) || y > h * 3 / 4 {
                continue;
            }
            let near_black = (1..=3i32).any(|d| {
                [(-d, 0), (d, 0), (0, -d), (0, d)]
                    .iter()
                    .any(|(dx, dy)| is_black(img.pixel((x as i32 + dx) as u32, (y as i32 + dy) as u32)))
            });
            if near_black {
                band.push(lum(p));
            } else {
                body.push(lum(p));
            }
        }
    }
    assert!(body.len() > 5000 && band.len() > 300, "{} body, {} band pixels", body.len(), band.len());
    (band.iter().sum::<f32>() / band.len() as f32, body.iter().sum::<f32>() / body.len() as f32)
}

#[test]
fn the_floor_reflects_the_hooves() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 480;
    s.height = 270;
    s.strand_scale = 0.3;
    let on = render(&gpu, &s, 0, 0);
    let mut off_s = s;
    off_s.reflection = ReflectionMode::Off;
    let off = render(&gpu, &off_s, 0, 0);
    // Where the hooves touch the floor on screen (frame 0: the animal faces +X).
    let (w, h) = (off.width, off.height);
    let vp = hypsicare_gpu::moose::scene::camera_view_proj(w, h);
    let project = |x: f32, z: f32| {
        let c = vp * glam::Vec3::new(x, 0.0, z).extend(1.0);
        let n = c.truncate() / c.w;
        (((n.x * 0.5 + 0.5) * w as f32) as i32, ((0.5 - n.y * 0.5) * h as f32) as i32)
    };
    let mut brighter = 0;
    let mut checked = 0;
    for (fx, fz) in [(0.58, 0.22), (0.58, -0.22), (-0.92, 0.24), (-0.92, -0.24)] {
        let (cx, cy) = project(fx, fz);
        for y in (cy + 3)..(cy + 30).min(h as i32) {
            for x in (cx - 12).max(0)..(cx + 12).min(w as i32) {
                checked += 1;
                let (a, b) = (lum(on.pixel(x as u32, y as u32)), lum(off.pixel(x as u32, y as u32)));
                if a > b + 6.0 {
                    brighter += 1;
                }
            }
        }
    }
    assert!(checked > 1000);
    assert!(brighter > 60, "only {brighter} of {checked} pixels below the hooves gain a reflection");
}

/// Pixel of the world point `(x, y, z)` for the benchmark camera.
fn project_point(w: u32, h: u32, x: f32, y: f32, z: f32) -> (i32, i32) {
    let vp = hypsicare_gpu::moose::scene::camera_view_proj(w, h);
    let c = vp * glam::Vec3::new(x, y, z).extend(1.0);
    let n = c.truncate() / c.w;
    (((n.x * 0.5 + 0.5) * w as f32) as i32, ((0.5 - n.y * 0.5) * h as f32) as i32)
}

/// The four feet at turntable frame 0 (the animal faces +X): front pair, hind pair.
const FEET: [(f32, f32); 4] = [(0.58, 0.22), (0.58, -0.22), (-0.92, 0.24), (-0.92, -0.24)];

#[test]
fn stockings_are_muted_and_the_floor_under_the_hooves_is_dim() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.width = 480;
    s.height = 270;
    s.strand_scale = 0.3;
    let img = render(&gpu, &s, 0, 0);
    let (w, h) = (img.width, img.height);
    // Lower legs: a band between 15 and 45 cm above each foot (fur, stockings and nothing else).
    let mut leg = Vec::new();
    // Floor right under the hooves: from just below the hoof down to 36 px below the contact point, where the
    // mirror image of the legs is.
    let mut floor = Vec::new();
    for (fx, fz) in FEET {
        let (cx, y_hi) = project_point(w, h, fx, 0.45, fz);
        let (_, y_lo) = project_point(w, h, fx, 0.15, fz);
        for y in y_hi.max(0)..y_lo.min(h as i32) {
            for x in (cx - 6).max(0)..(cx + 6).min(w as i32) {
                let l = lum(img.pixel(x as u32, y as u32)) / 255.0;
                if l > 0.05 {
                    leg.push(l);
                }
            }
        }
        let (fcx, fcy) = project_point(w, h, fx, 0.0, fz);
        for y in (fcy + 9)..(fcy + 36).min(h as i32) {
            for x in (fcx - 14).max(0)..(fcx + 14).min(w as i32) {
                let l = lum(img.pixel(x as u32, y as u32)) / 255.0;
                floor.push(l);
            }
        }
    }
    assert!(leg.len() > 300, "only {} stocking pixels found", leg.len());
    leg.sort_by(f32::total_cmp);
    let p99 = leg[leg.len() * 99 / 100];
    let mean = leg.iter().sum::<f32>() / leg.len() as f32;
    eprintln!("stockings: {} px, mean {mean:.2}, p99 {p99:.2}", leg.len());
    // Muted grey-tan, never clipped to white socks (tonemapped, display-referred luminance).
    assert!(p99 < 0.78, "stockings clip: p99 luminance {p99}");
    assert!(mean > 0.12 && mean < 0.6, "stockings mean luminance {mean}");
    floor.sort_by(f32::total_cmp);
    let (fmax, fp99) = (floor[floor.len() - 1], floor[floor.len() * 99 / 100]);
    eprintln!("floor under hooves: max {fmax:.2}, p99 {fp99:.2}");
    // A dim, clean mirror image: no bright patch under the hooves.
    assert!(fmax < 0.3, "bright patch under the hooves: {fmax}");
}

#[test]
fn simulation_moves_the_fur() {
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
    assert!(rest.differing_pixels(&moved) > 20, "400 simulated steps must visibly move some hairs");
}

/// Renders the sequence of the fur-motion test: `FRAMES` samples, `STEP` fixed 1/60 s steps apart (8 x 30 steps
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
fn fur_motion_is_subtle_bounded_and_confined_to_the_long_hair() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let seq = motion_sequence(&gpu, true);
    let (mut moved, mut dens_in, mut dens_out) = (0u64, 0.0f32, 0.0f32);
    for (k, pair) in seq.windows(2).enumerate() {
        let (prev, cur) = (&pair[0], &pair[1]);
        // 8 px blocks average out the flicker of hair-thin strands; a block counts when the fur's
        // contribution to it changed by more than 3 levels of 255 between two samples (0.5 s apart).
        let m = measure_step((&prev.0, &prev.1), (&cur.0, &cur.1), 0, 8, 3.0);
        let lit_blocks = m.lit_blocks_in_regions + m.lit_blocks_elsewhere;
        eprintln!(
            "sample {:2}: lit px {:6} moved blocks {:3}/{} (in mane/bell {:2}) silhouette drift {:4} density {:.2} vs {:.2}",
            k + 2,
            m.lit,
            m.changed,
            lit_blocks,
            m.changed_in_regions,
            m.silhouette_changed,
            m.density_in_regions(),
            m.density_elsewhere()
        );
        // Bounded: only a small part of the picture ever moves, and the animal's outline stays put.
        assert!(m.changed * 5 < lit_blocks, "{} of {lit_blocks} blocks moved between samples", m.changed);
        assert!(m.silhouette_changed * 20 < m.lit, "silhouette drifted by {} of {} px", m.silhouette_changed, m.lit);
        // Subtle: the mean change of the fur's contribution per block stays a few levels of 255.
        assert!(m.density_in_regions() < 6.0 && m.density_elsewhere() < 6.0);
        moved += m.changed;
        dens_in += m.density_in_regions();
        dens_out += m.density_elsewhere();
    }
    // Non-zero: the strands settle into the air current and keep moving (the concept's barely perceptible
    // current is far below the threshold once they have settled, so the movement that counts is the settling).
    assert!(moved > 0, "no strand moved during the sequence");
    assert!(dens_in > 0.0 && dens_out > 0.0);
    // Localised: more change per lit block in the mane and the bell (the long hair) than on the rest of the
    // animal, whose short coat barely moves.
    let samples = (seq.len() - 1) as f32;
    let (dens_in, dens_out) = (dens_in / samples, dens_out / samples);
    eprintln!("mean density in mane/bell {dens_in:.2}, elsewhere {dens_out:.2}");
    assert!(dens_in > dens_out * 1.2, "motion is not concentrated in the mane and bell ({dens_in} vs {dens_out})");
}

#[test]
fn without_simulation_the_fur_does_not_move() {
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
    let path = dir.path().join("moose.png");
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
