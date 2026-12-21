//! Mascot geometry and plumage tests that run without a GPU.

use glam::Vec3;
use hypsicare_gpu::moose::coat::{CoatGenerator, CoatSpec, DensityPreset, FLAG_UNDERFUR, Root, hash_roots};
use hypsicare_gpu::moose::mesh::MeshQuality;
use hypsicare_gpu::moose::render::MooseAssets;
use hypsicare_gpu::testutil::shared_assets;

#[test]
fn mesh_hash_is_stable_across_builds_and_thread_counts() {
    // The shared assets use two threads. A fresh build with one must be bit-identical.
    let a = MooseAssets::build(MeshQuality::Low, 1);
    let shared = shared_assets();
    assert_eq!(a.meshes.content_hash(), shared.meshes.content_hash());
    assert!(a.meshes.triangle_count() > 1000);
}

#[test]
fn mascot_has_a_long_balancing_tail_and_stands_on_the_floor() {
    let assets = shared_assets();
    let (body_min, body_max) = assets.meshes.body.bounds().expect("plumage mesh bounds");
    let (detail_min, detail_max) = assets.meshes.antlers.bounds().expect("solid detail mesh bounds");
    let min = body_min.min(detail_min);
    let max = body_max.max(detail_max);
    let size = max - min;
    assert!(min.y.abs() < 0.08, "lowest point {min:?}");
    assert!((2.0..3.0).contains(&size.y), "height {}", size.y);
    assert!(size.x > size.y * 1.3, "tail-to-snout length {} vs height {}", size.x, size.y);
    assert!(size.z < size.y, "width {} vs height {}", size.z, size.y);
}

#[test]
fn mascot_meshes_have_finite_unit_normals_and_few_open_edges() {
    let assets = shared_assets();
    let body = &assets.meshes.body;
    let open = body.open_edge_count();
    // The lofts have open rings at their endpoints, where the tapered surfaces meet.
    assert!(open * 100 < body.triangle_count() * 10, "{open} open edges on {} triangles", body.triangle_count());
    for mesh in [body, &assets.meshes.antlers] {
        assert!(mesh.triangle_count() > 0);
        for v in &mesh.vertices {
            let n = Vec3::from(v.normal);
            assert!(Vec3::from(v.pos).is_finite());
            assert!(n.is_finite() && (n.length() - 1.0).abs() < 1e-3);
        }
    }
}

fn generator(strands: u64, threads: usize) -> CoatGenerator {
    let assets = shared_assets();
    let mut spec = CoatSpec::preset(DensityPreset::Low);
    spec.total_strands = strands;
    CoatGenerator::plumage(&assets.meshes.body, spec, threads)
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
    assert!(g.surface_area() > 1.0);
    let n = u64::from(s.guide_count());
    assert!(n >= 64.min(s.guard_count()) && n <= s.guard_count());
    assert_eq!(g.guides().len() as u64, n);
}

#[test]
fn plumage_carries_short_guard_strands_and_finer_underplumage() {
    let g = generator(40_000, 2);
    let guards = g.guard_roots(0..10_000, 2);
    let unders = g.under_roots(0..3000, 2);
    for r in &guards {
        assert!((0.012..0.045).contains(&r.len), "guard length {}", r.len);
        assert_eq!(r.flags & FLAG_UNDERFUR, 0);
        let d = Vec3::from(r.dir);
        assert!((d.length() - 1.0).abs() < 1e-3);
        assert!(r.guide0 < g.guides().len() as u32 && r.guide1 < g.guides().len() as u32);
    }
    for r in &unders {
        assert!((0.004..0.025).contains(&r.len), "underplumage length {}", r.len);
        assert_ne!(r.flags & FLAG_UNDERFUR, 0);
    }
    let mean_len = |roots: &[Root]| roots.iter().map(|r| r.len).sum::<f32>() / roots.len() as f32;
    assert!(mean_len(&unders) < mean_len(&guards));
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
    let gen_ = CoatGenerator::plumage(&assets.meshes.body, spec, 2);
    let guard_total = spec.guard_count();
    let under_total = spec.under_count();
    assert_eq!(guard_total + under_total, 16_000_000);
    let g = gen_.guard_roots(guard_total - 2048..guard_total, 2);
    let u = gen_.under_roots(under_total - 2048..under_total, 2);
    assert_eq!((g.len(), u.len()), (2048, 2048));
    assert_eq!(hash_roots(&g), hash_roots(&gen_.guard_roots(guard_total - 2048..guard_total, 1)));
    assert_ne!(hash_roots(&g), hash_roots(&gen_.guard_roots(0..2048, 2)), "tail roots must not repeat the head");
    for r in g.iter().chain(&u) {
        assert!(r.len.is_finite() && r.len >= 0.0 && r.len < 0.065, "len {}", r.len);
        assert!(r.pos.iter().all(|c| c.is_finite()));
    }
    assert!(g.iter().any(|r| r.len > 0.0) && u.iter().any(|r| r.len > 0.0));
    // The renderer uploads at most 1 Mi roots (64 MiB) per chunk, whatever the density.
    assert!((1u64 << 20) * std::mem::size_of::<Root>() as u64 <= 64 * 1024 * 1024);
}

/// Check both the plumage surface and the solid details at the eight review angles.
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

#[test]
fn presets_increase_feather_geometry_and_strand_density_together() {
    use hypsicare_gpu::moose::settings::BenchPreset;
    let mut previous = (0, 0);
    for preset in BenchPreset::ALL {
        let settings = preset.settings();
        let assets = MooseAssets::build(settings.mesh, 1);
        let mesh = &assets.meshes.body;
        let count = mesh.vertices.iter().filter(|v| v.attr >= 1.).count();
        assert!(count > previous.0 && settings.total_strands() > previous.1);
        assert!(mesh.vertices.iter().all(|v| v.attr == 0. || (1.0..=2.0).contains(&v.attr)));
        previous = (count, settings.total_strands());
    }
}
