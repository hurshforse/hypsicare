//! Geometry and coat tests: no GPU needed.

use glam::Vec3;
use hypsicare_gpu::moose::coat::{CoatGenerator, CoatSpec, DensityPreset, FLAG_UNDERFUR, hash_roots};
use hypsicare_gpu::moose::mesh::{MeshQuality, build_moose_meshes};
use hypsicare_gpu::moose::sdf::MooseModel;
use hypsicare_gpu::testutil::shared_assets;

#[test]
fn mesh_hash_is_stable_across_builds_and_thread_counts() {
    let model = MooseModel::default();
    // The shared assets were built with 2 threads; a fresh build with 1 thread must be bit-identical.
    let a = build_moose_meshes(&model, MeshQuality::Low, 1);
    let shared = shared_assets();
    assert_eq!(a.content_hash(), shared.meshes.content_hash(), "meshing must not depend on the thread count");
    assert!(a.triangle_count() > 10_000);
}

#[test]
fn moose_has_the_concept_proportions() {
    let assets = shared_assets();
    let m = &assets.meshes;
    let (bmin, bmax) = m.body.bounds().expect("body bounds");
    // Hump top near x = 0.5 is the shoulder height: about 2 m.
    let hump_top =
        m.body.vertices.iter().filter(|v| (v.pos[0] - 0.5).abs() < 0.2).map(|v| v.pos[1]).fold(0.0f32, f32::max);
    assert!((1.9..2.2).contains(&hump_top), "shoulder height {hump_top}");
    let rump_top = m.body.vertices.iter().filter(|v| v.pos[0] < -0.7).map(|v| v.pos[1]).fold(0.0f32, f32::max);
    assert!(hump_top > rump_top + 0.25, "hump {hump_top} must stand clearly above the rump {rump_top}");
    // The pasterns end about 6 cm above the floor so the hooves show below the fur; the horn meshes stand on
    // the floor. Body about 3.4 m nose to tail.
    assert!((0.03..0.08).contains(&bmin.y), "pasterns end above the ground: {bmin:?}");
    let (hmin, hmax) = m.hooves.bounds().expect("hoof bounds");
    assert!(hmin.y < 0.01 && hmax.y > bmin.y + 0.01, "hooves reach the floor and meet the pasterns: {hmin:?} {hmax:?}");
    assert!((3.2..3.8).contains(&(bmax.x - bmin.x)), "length {}", bmax.x - bmin.x);
    // Antlers follow art direction note 1: a long shallow swept-back palm (radii 0.46 x 0.035 x 0.20) whose long
    // axis runs backward and up from the beam, 25 degrees outward. That puts about 0.85 m of antler on each side
    // of the head, a spread of about 1.7 m, which agrees with the concept's summary line ("about 1.75 m"); the
    // first draft's round 0.72 m palms made 2.6 m.
    let (amin, amax) = m.antlers.bounds().expect("antler bounds");
    let spread = amax.z - amin.z;
    eprintln!("antler spread {spread}");
    assert!((1.5..1.95).contains(&spread), "antler spread {spread}");
    // The antlers are symmetric enough: each side reaches at least 0.7 m from the centre line.
    assert!(amax.z > 0.7 && -amin.z > 0.7, "{amin:?} {amax:?}");
    // The meshing box does not clip the antlers on any of its six faces.
    let (bmin, bmax) = MooseModel::default().antler_bounds();
    let margin = 0.02;
    assert!(
        amin.x > bmin.x + margin
            && amin.y > bmin.y + margin
            && amin.z > bmin.z + margin
            && amax.x < bmax.x - margin
            && amax.y < bmax.y - margin
            && amax.z < bmax.z - margin,
        "antlers {amin:?} {amax:?} touch the meshing box {bmin:?} {bmax:?}"
    );
    assert!(amin.y > 1.7, "antlers sit on the head (skull top is about 1.95 m): {amin:?}");
    // The palms sweep back over the neck: some antler lies behind the skull (x < 1.2) and higher than the hump.
    assert!(amin.x < 0.9, "palms are swept backward: {amin:?}");
    assert!(amax.y > m.body.bounds().expect("body").1.y, "antlers rise above the head");
    // Daylight under the belly: no body vertex between 0.35 and 0.8 m near the centre line of the barrel.
    assert!(
        !m.body
            .vertices
            .iter()
            .any(|v| (0.35..0.8).contains(&v.pos[1]) && v.pos[0].abs() < 0.2 && v.pos[2].abs() < 0.15)
    );
}

#[test]
fn meshes_are_watertight_enough() {
    let assets = shared_assets();
    let body = &assets.meshes.body;
    let open = body.open_edge_count();
    assert!(open * 100 < body.triangle_count() * 3, "{open} open edges on {} triangles", body.triangle_count());
    for part in [&assets.meshes.antlers, &assets.meshes.hooves, &assets.meshes.eyes, &assets.meshes.lids] {
        assert!(part.triangle_count() > 0);
    }
    // Normals are unit length and finite.
    for v in &body.vertices {
        let n = Vec3::from(v.normal);
        assert!(n.is_finite() && (n.length() - 1.0).abs() < 1e-3);
    }
}

fn generator(strands: u64, threads: usize) -> CoatGenerator {
    let assets = shared_assets();
    let mut spec = CoatSpec::preset(DensityPreset::Low);
    spec.total_strands = strands;
    CoatGenerator::new(&assets.model, &assets.meshes.body, spec, threads)
}

#[test]
fn strand_generation_is_deterministic_and_order_independent() {
    let g1 = generator(8000, 1);
    let g2 = generator(8000, 3);
    let a = g1.guard_roots(0..500, 1);
    let b = g2.guard_roots(0..500, 3);
    assert_eq!(hash_roots(&a), hash_roots(&b));
    // Any sub-range equals the same slice of the whole.
    let c = g1.guard_roots(200..300, 2);
    assert_eq!(hash_roots(&a[200..300]), hash_roots(&c));
    let u1 = g1.under_roots(0..500, 1);
    let u2 = g2.under_roots(0..500, 2);
    assert_eq!(hash_roots(&u1), hash_roots(&u2));
}

#[test]
fn strand_counts_follow_the_spec() {
    let g = generator(8000, 2);
    let s = g.spec();
    assert_eq!(s.guard_count(), 2000);
    assert_eq!(s.under_count(), 6000);
    assert_eq!(s.guard_count() + s.under_count(), 8000);
    assert!(g.surface_area() > 5.0);
    let n = u64::from(s.guide_count());
    assert!(n >= 64.min(s.guard_count()) && n <= s.guard_count());
    assert_eq!(g.guides().len() as u64, n);
}

#[test]
fn strands_carry_the_region_table() {
    let g = generator(40_000, 2);
    let guards = g.guard_roots(0..10_000, 2);
    let unders = g.under_roots(0..3000, 2);
    let drawn: Vec<_> = guards.iter().filter(|r| r.len > 0.0).collect();
    assert!(drawn.len() > 8000, "most strands grow hair");
    for r in &drawn {
        assert!(r.len > 0.003 && r.len < 0.45, "length {}", r.len);
        assert_eq!(r.flags & FLAG_UNDERFUR, 0);
        let d = Vec3::from(r.dir);
        assert!((d.length() - 1.0).abs() < 1e-3);
        assert!(r.guide0 < g.guides().len() as u32 && r.guide1 < g.guides().len() as u32);
    }
    // Withers mane (x 0.3..0.7, y > 1.85): the longest hair; lower legs (y < 0.4): shortest, paler.
    let avg = |f: &dyn Fn(&hypsicare_gpu::moose::coat::Root) -> bool| {
        let v: Vec<f32> = drawn.iter().filter(|r| f(r)).map(|r| r.len).collect();
        (v.iter().sum::<f32>() / v.len().max(1) as f32, v.len())
    };
    let (mane, n_mane) = avg(&|r| r.pos[1] > 1.9 && (0.2..0.8).contains(&r.pos[0]) && r.pos[2].abs() < 0.2);
    let (legs, n_legs) = avg(&|r| r.pos[1] < 0.4);
    let (rump, n_rump) = avg(&|r| r.pos[0] < -0.9 && r.pos[1] > 1.2 && r.pos[1] < 1.6);
    assert!(n_mane > 20 && n_legs > 20 && n_rump > 20, "{n_mane} {n_legs} {n_rump}");
    assert!(mane > 0.10, "mane hair is long: {mane}");
    assert!(legs < 0.045, "lower-leg hair is short: {legs}");
    assert!(mane > 2.0 * rump && rump > legs, "mane {mane}, rump {rump}, legs {legs}");
    // Pale stockings: lower-leg root colour (sqrt-encoded) is brighter than body colour.
    let lum = |c: u32| {
        let b = c.to_le_bytes();
        f32::from(b[0]) + f32::from(b[1]) + f32::from(b[2])
    };
    let leg_col: f32 = drawn.iter().filter(|r| r.pos[1] < 0.4).map(|r| lum(r.col_root)).sum::<f32>() / n_legs as f32;
    let body_col: f32 = drawn.iter().filter(|r| r.pos[1] > 1.1 && r.pos[1] < 1.6).map(|r| lum(r.col_root)).sum::<f32>()
        / drawn.iter().filter(|r| r.pos[1] > 1.1 && r.pos[1] < 1.6).count() as f32;
    assert!(leg_col > body_col * 1.8, "legs {leg_col} body {body_col}");
    // Underfur: flagged, short, crimp colour.
    let ud: Vec<_> = unders.iter().filter(|r| r.len > 0.0).collect();
    assert!(ud.len() > 2500);
    assert!(ud.iter().all(|r| r.flags & FLAG_UNDERFUR != 0));
    assert!(ud.iter().all(|r| r.len < 0.12));
}

#[test]
fn sixteen_million_strands_need_about_a_gibibyte_of_roots() {
    let spec = CoatSpec::preset(DensityPreset::Extreme);
    assert_eq!(spec.total_strands, 16_000_000);
    assert_eq!(spec.root_bytes(), 1_024_000_000);
    assert_eq!(spec.segments, 12);
}

/// The 16 M-strand coat is never materialised in a test (it would need 1 GiB of host memory), but the roots at
/// the very end of the index range must generate correctly: that is where u32/usize overflow and seed-mixing
/// bugs would show. Also checks the per-chunk host memory bound the renderer relies on.
#[test]
fn extreme_density_tail_indices_generate_valid_deterministic_roots() {
    let assets = shared_assets();
    let spec = CoatSpec::preset(DensityPreset::Extreme);
    let gen_ = CoatGenerator::new(&assets.model, &assets.meshes.body, spec, 2);
    let guard_total = spec.guard_count();
    let under_total = spec.under_count();
    assert_eq!(guard_total + under_total, 16_000_000);
    let g = gen_.guard_roots(guard_total - 2048..guard_total, 2);
    let u = gen_.under_roots(under_total - 2048..under_total, 2);
    assert_eq!((g.len(), u.len()), (2048, 2048));
    assert_eq!(hash_roots(&g), hash_roots(&gen_.guard_roots(guard_total - 2048..guard_total, 1)));
    assert_ne!(hash_roots(&g), hash_roots(&gen_.guard_roots(0..2048, 2)), "tail roots must not repeat the head");
    for r in g.iter().chain(&u) {
        assert!(r.len.is_finite() && r.len >= 0.0 && r.len < 0.6, "len {}", r.len);
        assert!(r.pos.iter().all(|c| c.is_finite()));
    }
    assert!(g.iter().any(|r| r.len > 0.0) && u.iter().any(|r| r.len > 0.0));
    // The renderer uploads at most 1 Mi roots (64 MiB) per chunk, whatever the density.
    assert!((1u64 << 20) * std::mem::size_of::<hypsicare_gpu::moose::coat::Root>() as u64 <= 64 * 1024 * 1024);
}

/// The whole animal, antlers included, stays inside the fixed 16:9 camera frame at every turntable angle that the
/// review stills use (0, 45, ... 315 degrees). The antlers are the tallest and widest part, so they are what
/// would be clipped first.
#[test]
fn the_animal_stays_inside_the_fixed_camera_frame_at_every_review_angle() {
    use hypsicare_gpu::moose::scene::{camera_view_proj, turntable_angle};
    let assets = shared_assets();
    let vp = camera_view_proj(960, 540);
    let mut worst = 0.0f32;
    let mut at = (0, Vec3::ZERO);
    for deg in (0..360).step_by(45) {
        let a = turntable_angle(deg * 10);
        let (s, c) = a.sin_cos();
        for mesh in [&assets.meshes.antlers, &assets.meshes.body] {
            for v in &mesh.vertices {
                let p = Vec3::from(v.pos);
                let w = Vec3::new(c * p.x + s * p.z, p.y, -s * p.x + c * p.z);
                let clip = vp * w.extend(1.0);
                assert!(clip.w > 0.0);
                let n = clip.truncate() / clip.w;
                if n.x.abs().max(n.y.abs()) > worst {
                    worst = n.x.abs().max(n.y.abs());
                    at = (deg, p);
                }
            }
        }
    }
    eprintln!("largest |ndc| over the review angles: {worst} (body frame {:?} at {} degrees)", at.1, at.0);
    assert!(worst < 0.97, "the animal reaches {worst} of the half-frame at some review angle");
}

/// Art direction note 2: the head is carried more horizontally (muzzle line about 25 degrees below horizontal), the
/// face is long, and the bell is a short thin tassel (about 22 cm, half the first draft's thickness).
#[test]
fn the_head_is_long_and_level_with_a_small_tassel() {
    let m = MooseModel::default();
    let h = m.head_landmarks();
    let muzzle = h.muzzle_end - h.skull_front;
    let pitch = (-muzzle.y).atan2(Vec3::new(muzzle.x, 0.0, muzzle.z).length()).to_degrees();
    assert!((20.0..30.0).contains(&pitch), "muzzle line points {pitch} degrees below horizontal");
    // Long face: from the eye to the nose tip.
    let face = (h.nose_tip - m.eye_centres[0]).length();
    assert!(face > 0.75, "face length {face}");
    // Bell: about 22 cm of capsule, thin.
    let len = (h.bell_tip - h.bell_root).length();
    assert!((0.18..0.26).contains(&len), "bell length {len}");
    let mid = (h.bell_root + h.bell_tip) * 0.5;
    assert!(m.body_distance(mid) < 0.0, "the bell exists at its middle");
    // Half the first draft's 7 cm-radius root: nothing at 4.5 cm in front of the axis, nor 7 cm to the side,
    // beside the lower half of the bell.
    let low = h.bell_root.lerp(h.bell_tip, 0.7);
    assert!(m.body_distance(low + Vec3::new(0.045, 0.0, 0.0)) > 0.0, "bell is too thick");
    assert!(m.body_distance(low + Vec3::new(0.0, 0.0, 0.05)) > 0.0, "bell is too wide");
    // Nose bulb is distinct from the jaw: a notch under the overhanging nose.
    assert!(m.body_distance(h.nose_tip + Vec3::new(-0.12, -0.22, 0.0)) > 0.0);
}

/// Art direction note 5: longer cannon bones, pronounced knees and hocks, hooves visible below the fur.
#[test]
fn legs_have_pronounced_joints_and_visible_hooves() {
    let m = MooseModel::default();
    // Radius of the front-right leg (z = -0.22) measured outward along -Z at height `y`.
    let radius = |x: f32, y: f32, z0: f32| {
        let (mut lo, mut hi) = (0.0f32, 0.3f32);
        for _ in 0..30 {
            let mid = 0.5 * (lo + hi);
            if m.body_distance(Vec3::new(x, y, z0 - mid)) < 0.0 { lo = mid } else { hi = mid }
        }
        lo
    };
    let (knee, cannon) = (radius(0.55, 0.62, -0.22), radius(0.555, 0.40, -0.22));
    assert!(knee > cannon + 0.02, "fore knee radius {knee} vs cannon {cannon}");
    let (hock, hcannon) = (radius(-1.04, 0.68, -0.24), radius(-1.0, 0.40, -0.24));
    assert!(hock > hcannon + 0.02, "hind hock radius {hock} vs cannon {hcannon}");
    // The cannon is longer than the first draft's (0.41 m fore, 0.48 m hind): knee at 0.62, fetlock at 0.17.
    assert!(m.feet.iter().all(|f| f.y == 0.0));
    // The pastern is above the horn: a clear step between the leg's bottom and the floor that the hoof mesh fills.
    let hoof_top = m.hoof_distance(Vec3::new(m.feet[0].x, 0.05, m.feet[0].z + 0.031));
    assert!(hoof_top < 0.0, "hoof horn at the foot");
}

/// No hair grows where the hooves are, so the horn shows (note 5).
#[test]
fn the_coat_stops_above_the_hooves() {
    let g = generator(60_000, 2);
    let guards = g.guard_roots(0..15_000, 2);
    let unders = g.under_roots(0..45_000, 2);
    let low: Vec<_> = guards.iter().chain(&unders).filter(|r| r.pos[1] < 0.07).collect();
    assert!(!low.is_empty(), "the body reaches down to the pasterns");
    assert!(low.iter().all(|r| r.len == 0.0), "hair grows over the hooves");
    // ... but the leg above is furred.
    assert!(guards.iter().any(|r| r.len > 0.0 && (0.2..0.4).contains(&r.pos[1])));
}
