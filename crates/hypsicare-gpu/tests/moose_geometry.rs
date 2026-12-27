//! Mascot geometry and plumage tests that run without a GPU.

use glam::Vec3;
use hypsicare_gpu::moose::coat::{
    CoatGenerator, CoatSpec, DensityPreset, FLAG_DOWN, FLAG_UNDERFUR, Root, barb_angle, hash_roots,
};
use hypsicare_gpu::moose::mesh::{Mesh, MeshQuality, Vertex};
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
    let (plush, flush): (Vec<Root>, Vec<Root>) = unders.iter().partition(|r| r.flags & FLAG_DOWN != 0);
    // Three of every five underfur strands are plush.
    assert_eq!((plush.len(), flush.len()), (1800, 1200));
    for r in &unders {
        assert_ne!(r.flags & FLAG_UNDERFUR, 0);
    }
    for r in &flush {
        assert!((0.004..0.025).contains(&r.len), "flush barb length {}", r.len);
    }
    for r in &plush {
        assert!((0.010..=0.062).contains(&r.len), "plush length {}", r.len);
    }
    let mean_len = |roots: &[Root]| roots.iter().map(|r| r.len).sum::<f32>() / roots.len() as f32;
    assert!(mean_len(&flush) < mean_len(&guards));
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
        // 8K is 4K's mesh, the finest there is, with more strands.
        if preset == BenchPreset::Colossus {
            assert_eq!(count, previous.0);
        } else {
            assert!(count > previous.0, "{preset:?}");
        }
        assert!(settings.total_strands() > previous.1, "{preset:?}");
        assert!(mesh.vertices.iter().all(|v| v.attr == 0. || (1.0..=2.0).contains(&v.attr)));
        previous = (count, settings.total_strands());
    }
}

const QUALITIES: [MeshQuality; 4] = [MeshQuality::Low, MeshQuality::Medium, MeshQuality::High, MeshQuality::Ultra];

/// The triangles of each connected part of a mesh.
fn parts(mesh: &Mesh) -> Vec<Vec<[u32; 3]>> {
    fn root(parent: &mut [u32], mut i: u32) -> u32 {
        while parent[i as usize] != i {
            parent[i as usize] = parent[parent[i as usize] as usize];
            i = parent[i as usize];
        }
        i
    }
    let mut parent: Vec<u32> = (0..mesh.vertices.len() as u32).collect();
    let triangles = mesh.indices.as_chunks::<3>().0;
    for t in triangles {
        let a = root(&mut parent, t[0]);
        for &i in &t[1..] {
            let b = root(&mut parent, i);
            parent[b as usize] = a;
        }
    }
    let mut out = std::collections::BTreeMap::<u32, Vec<[u32; 3]>>::new();
    for t in triangles {
        out.entry(root(&mut parent, t[0])).or_default().push(*t);
    }
    out.into_values().collect()
}

fn corners(mesh: &Mesh, t: [u32; 3]) -> [Vec3; 3] {
    t.map(|i| Vec3::from(mesh.vertices[i as usize].pos))
}

/// Six times the signed volume about the part's own centre: positive when it faces outwards.
fn signed_volume(mesh: &Mesh, triangles: &[[u32; 3]]) -> f64 {
    let centre = triangles.iter().flat_map(|&t| corners(mesh, t)).sum::<Vec3>() / (triangles.len() * 3).max(1) as f32;
    triangles
        .iter()
        .map(|&t| {
            let [a, b, c] = corners(mesh, t).map(|p| (p - centre).as_dvec3());
            a.cross(b).dot(c)
        })
        .sum()
}

#[test]
fn every_feather_and_solid_faces_outwards_and_every_quality_has_the_same_feathers() {
    let mut feathers = Vec::new();
    for quality in QUALITIES {
        let assets = MooseAssets::build(quality, 1);
        let m = &assets.meshes;
        let (mut count, mut solids, mut inside_out) = (0, 0, 0);
        for mesh in [&m.body, &m.antlers, &m.hooves, &m.eyes, &m.lids] {
            for part in parts(mesh) {
                if mesh.vertices[part[0][0] as usize].attr >= 1. {
                    count += 1;
                } else {
                    solids += 1;
                }
                inside_out += usize::from(signed_volume(mesh, &part) <= 0.0);
            }
        }
        assert!(solids > 80, "{quality:?}: only {solids} solids");
        assert_eq!(inside_out, 0, "{quality:?}: {inside_out} of {} parts are inside out", count + solids);
        feathers.push(count);
    }
    eprintln!("feathers at each quality: {feathers:?}");
    assert!((5000..5250).contains(&feathers[0]), "{feathers:?}");
    assert!(feathers.iter().all(|&n| n == feathers[0]), "{feathers:?}");
}

/// Feather coordinates of a vertex: along the shaft and across it.
fn feather_uv(v: &Vertex) -> (f32, f32) {
    (v.attr - 1., (v.color >> 24) as f32 * 2. / 255. - 1.)
}

/// Positive on a feather's outer face, negative underneath, zero on a cap.
fn face_side(mesh: &Mesh, t: [u32; 3]) -> f32 {
    let [a, b, c] = t.map(|i| feather_uv(&mesh.vertices[i as usize]));
    (b.0 - a.0) * (c.1 - a.1) - (c.0 - a.0) * (b.1 - a.1)
}

#[test]
fn feather_normals_are_those_of_the_outer_face_on_both_sides() {
    for quality in QUALITIES {
        let assets = MooseAssets::build(quality, 1);
        let mesh = &assets.meshes.body;
        let (mut top, mut under, mut flat, mut wrong) = (0, 0, 0, 0);
        for &t in mesh.indices.as_chunks::<3>().0 {
            let side = face_side(mesh, t);
            if t.iter().any(|&i| mesh.vertices[i as usize].attr < 1.) || side.abs() <= 1e-6 {
                continue;
            }
            let [a, b, c] = corners(mesh, t);
            let face = (b - a).cross(c - a);
            if face.length() < 1e-10 {
                flat += 1;
                continue;
            }
            if side > 0. {
                top += 1;
            } else {
                under += 1;
            }
            wrong +=
                usize::from(t.iter().any(|&i| face.dot(Vec3::from(mesh.vertices[i as usize].normal)) * side <= 0.));
        }
        eprintln!("{quality:?}: {top} top, {under} under, {flat} degenerate, {wrong} disagreeing");
        assert!(top > 50_000 && under > 10_000);
        assert!(flat * 1000 < top, "{flat} degenerate triangles");
        assert_eq!(wrong, 0, "{quality:?}");
    }
}

#[test]
fn the_finest_mesh_stays_under_64_mebibytes() {
    assert_eq!(std::mem::size_of::<Vertex>(), 40);
    let assets = MooseAssets::build(MeshQuality::Ultra, 1);
    let m = &assets.meshes;
    let bytes: usize = [&m.body, &m.antlers, &m.hooves, &m.eyes, &m.lids]
        .iter()
        .map(|mesh| mesh.vertices.len() * 40 + mesh.indices.len() * 4)
        .sum();
    eprintln!("Ultra: {:.1} MiB, {} triangles", bytes as f64 / 1_048_576.0, m.triangle_count());
    assert!(bytes < 64 * 1024 * 1024, "{bytes}");
}

fn distance_to_triangle(p: Vec3, [a, b, c]: [Vec3; 3]) -> f32 {
    let n = (b - a).cross(c - a).normalize_or_zero();
    let q = p - n * n.dot(p - a);
    let inside = [(a, b), (b, c), (c, a)].iter().all(|&(u, v)| (v - u).cross(q - u).dot(n) >= -1e-10);
    if inside {
        return n.dot(p - a).abs();
    }
    [(a, b), (b, c), (c, a)]
        .iter()
        .map(|&(u, v)| {
            let along = ((p - u).dot(v - u) / (v - u).length_squared().max(1e-12)).clamp(0., 1.);
            p.distance(u.lerp(v, along))
        })
        .fold(f32::MAX, f32::min)
}

#[test]
fn strands_grow_on_the_outer_faces_along_the_barbs() {
    const CELL: f32 = 0.02;
    let assets = shared_assets();
    let mesh = &assets.meshes.body;
    let key = |p: Vec3| (p / CELL).floor().as_ivec3();
    let mut grid = std::collections::HashMap::<_, Vec<[u32; 3]>>::new();
    for &t in mesh.indices.as_chunks::<3>().0 {
        if t.iter().any(|&i| mesh.vertices[i as usize].attr < 1.) || face_side(mesh, t).abs() <= 1e-6 {
            continue;
        }
        let [a, b, c] = corners(mesh, t);
        let (lo, hi) = (key(a.min(b).min(c) - 1e-4), key(a.max(b).max(c) + 1e-4));
        for x in lo.x..=hi.x {
            for y in lo.y..=hi.y {
                for z in lo.z..=hi.z {
                    grid.entry(glam::IVec3::new(x, y, z)).or_default().push(t);
                }
            }
        }
    }
    // The barb leaves the shaft at an angle that closes towards the tip.
    let barb = |t: [u32; 3]| {
        let [a, b, c] = corners(mesh, t);
        let [ua, ub, uc] = t.map(|i| feather_uv(&mesh.vertices[i as usize]));
        let (e1, e2) = (b - a, c - a);
        let (dt1, dx1, dt2, dx2) = (ub.0 - ua.0, ub.1 - ua.1, uc.0 - ua.0, uc.1 - ua.1);
        let det = face_side(mesh, t);
        let pt = (e1 * dx2 - e2 * dx1) / det;
        let px = (e2 * dt1 - e1 * dt2) / det;
        let phi = barb_angle((ua.0 + ub.0 + uc.0) / 3.);
        (pt.normalize() * phi.cos() + px.normalize() * (ua.1 + ub.1 + uc.1).signum() * phi.sin()).normalize()
    };
    let generator = generator(40_000, 2);
    let guards = generator.guard_roots(0..10_000, 2);
    let unders = generator.under_roots(0..10_000, 2);
    let mut worst = 0.0f32;
    for (roots, directed) in [(&guards, true), (&unders, false)] {
        for r in roots.iter() {
            let p = Vec3::from(r.pos);
            let angle = grid
                .get(&key(p))
                .into_iter()
                .flatten()
                .filter(|&&t| face_side(mesh, t) > 0. && distance_to_triangle(p, corners(mesh, t)) < 2e-6)
                .map(|&t| barb(t).angle_between(Vec3::from(r.dir)).to_degrees())
                .min_by(f32::total_cmp)
                .unwrap_or_else(|| panic!("a root off the outer faces at {p:?}"));
            if directed {
                worst = worst.max(angle);
            }
        }
    }
    eprintln!("largest angle between a strand and its barb: {worst} degrees");
    assert!(worst < 25.0, "{worst}");
}

/// Distance from `p` to a triangle in the plane, 0 inside it.
fn distance_in_plane(p: glam::Vec2, t: [glam::Vec2; 3]) -> f32 {
    let cross = |a: glam::Vec2, b: glam::Vec2| a.perp_dot(b);
    let sides = [0, 1, 2].map(|i| cross(t[(i + 1) % 3] - t[i], p - t[i]));
    if sides.iter().all(|&s| s >= 0.) || sides.iter().all(|&s| s <= 0.) {
        return 0.;
    }
    [0, 1, 2]
        .into_iter()
        .map(|i| {
            let (a, b) = (t[i], t[(i + 1) % 3]);
            let along = ((p - a).dot(b - a) / (b - a).length_squared().max(1e-12)).clamp(0., 1.);
            p.distance(a.lerp(b, along))
        })
        .fold(f32::MAX, f32::min)
}

#[test]
fn guard_barbs_fray_the_edge_of_their_own_feather() {
    let assets = shared_assets();
    let mesh = &assets.meshes.body;
    // The outer faces of each feather.
    let feathers: Vec<Vec<[u32; 3]>> = parts(mesh)
        .into_iter()
        .map(|p| {
            p.into_iter()
                .filter(|&t| t.iter().all(|&i| mesh.vertices[i as usize].attr >= 1.) && face_side(mesh, t) > 1e-6)
                .collect()
        })
        .collect();
    let mut owners = std::collections::HashMap::<[i32; 3], Vec<(usize, [u32; 3])>>::new();
    const CELL: f32 = 0.02;
    let key = |p: Vec3| (p / CELL).floor().as_ivec3();
    for (f, triangles) in feathers.iter().enumerate() {
        for &t in triangles {
            let [a, b, c] = corners(mesh, t);
            let (lo, hi) = (key(a.min(b).min(c) - 1e-4), key(a.max(b).max(c) + 1e-4));
            for x in lo.x..=hi.x {
                for y in lo.y..=hi.y {
                    for z in lo.z..=hi.z {
                        owners.entry([x, y, z]).or_default().push((f, t));
                    }
                }
            }
        }
    }
    let guards = generator(40_000, 2).guard_roots(0..10_000, 2);
    let (mut beyond, mut aligned, mut near) = (0, 0, 0);
    for r in &guards {
        let p = Vec3::from(r.pos);
        let &(feather, t) = owners
            .get(&key(p).to_array())
            .into_iter()
            .flatten()
            .find(|&&(_, t)| distance_to_triangle(p, corners(mesh, t)) < 2e-6)
            .expect("a root on a feather");
        let [a, b, c] = corners(mesh, t);
        let n = (b - a).cross(c - a).normalize();
        // The local barb, from the feather coordinates of the root's triangle.
        let [ua, ub, uc] = t.map(|i| feather_uv(&mesh.vertices[i as usize]));
        let (e1, e2) = (b - a, c - a);
        let det = face_side(mesh, t);
        let pt = (e1 * (uc.1 - ua.1) - e2 * (ub.1 - ua.1)) / det;
        let px = (e2 * (ub.0 - ua.0) - e1 * (uc.0 - ua.0)) / det;
        let phi = barb_angle((ua.0 + ub.0 + uc.0) / 3.);
        let barb = pt.normalize() * phi.cos() + px.normalize() * (ua.1 + ub.1 + uc.1).signum() * phi.sin();
        aligned += usize::from(barb.angle_between(Vec3::from(r.dir)).to_degrees() < 15.);
        // The tip at rest, seen along the normal of the root's triangle.
        let clump = [0, 8, 16].map(|s| f32::from((r.clump >> s) as u8 as i8) / 127. * 0.04);
        let tip = p + Vec3::from(r.dir) * r.len - Vec3::Y * r.bend * r.len + Vec3::from(clump);
        let (x, y) = n.any_orthonormal_pair();
        let flat = |q: Vec3| glam::Vec2::new(x.dot(q - p), y.dot(q - p));
        let out = feathers[feather]
            .iter()
            .map(|&t| distance_in_plane(flat(tip), corners(mesh, t).map(flat)))
            .fold(f32::MAX, f32::min);
        beyond += usize::from(out > 0.0002);
        near += usize::from(out < 0.02);
    }
    eprintln!("guards beyond the edge {beyond}, within 20 mm of it {near}, within 15 degrees of the barb {aligned}");
    assert!(beyond * 10 >= guards.len() * 9, "{beyond} tips beyond the edge");
    assert!(near * 100 >= guards.len() * 98, "{near} tips near the edge");
    assert!(aligned * 100 >= guards.len() * 99, "{aligned} along their barbs");
}
