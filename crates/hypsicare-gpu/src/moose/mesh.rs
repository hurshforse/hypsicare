//! Deterministic CPU meshing of the moose SDFs with naive surface nets (a dual method: one vertex per
//! sign-changing cell, quads across sign-changing edges), plus the small analytic eye meshes.
//!
//! Surface nets was chosen over marching cubes because it needs no case tables, yields a closed
//! manifold without cracks between cells, and its vertices are projected back onto the field with
//! Newton steps so the result is smooth. Vertex normals come from the SDF gradient. Evaluation of the
//! field is parallel, but only in disjoint z-slabs of a pre-sized array and with pure functions, so the
//! result is bit-identical for any thread count.

use super::regions::body_vertex_color;
use super::rng::fnv1a;
use super::sdf::{MooseModel, gradient};
use crate::error::GpuError;
use glam::Vec3;
use hypsicare_core::CancelToken;

/// One mesh vertex (40 bytes). The WGSL `MeshIn` reads locations 0 to 3; 4 and 5 are for feather shading.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    /// Position (m).
    pub pos: [f32; 3],
    /// Base colour, linear RGBA8 packed little-endian (`r | g << 8 | b << 16 | a << 24`).
    /// On the mascot's claws, beak, scaled skin and scutes `a` runs from 0 at the part's root to 1 at its tip.
    pub color: u32,
    /// Unit normal.
    pub normal: [f32; 3],
    /// Per-mesh attribute: wetness (body), distance-from-burr (antlers), unused otherwise.
    /// On the mascot: `1 + t` along a feather's shaft; below 1 it marks horn and scaled skin, else 0.
    pub attr: f32,
    /// Feathers: shaft direction in the body frame, `Snorm8x4`; the `w` byte holds the
    /// free-quill and blunt-tip bits and the merge value (`coat::pack_vane`).
    /// Eye balls: the gaze axis. Claws, beak, scaled skin and scutes: the direction of the part's centre line,
    /// root to tip. Zero otherwise.
    pub shaft: u32,
    /// Feathers: seed, barb count, cover and half width / `PLUME_WIDTH_UNIT`, `Unorm8x4`.
    /// Mascot solids: byte 0 is the part id (1 claw, 2 scaled skin, 3 beak, 4 scute). Zero otherwise.
    pub plume: u32,
}

impl Vertex {
    /// The vertex-buffer attributes matching this layout (shader locations 0 to 5).
    pub const ATTRIBUTES: [wgpu::VertexAttribute; 6] = [
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x3, offset: 0, shader_location: 0 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Unorm8x4, offset: 12, shader_location: 1 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32x3, offset: 16, shader_location: 2 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Float32, offset: 28, shader_location: 3 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Snorm8x4, offset: 32, shader_location: 4 },
        wgpu::VertexAttribute { format: wgpu::VertexFormat::Unorm8x4, offset: 36, shader_location: 5 },
    ];
}

/// Indexed triangle mesh.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mesh {
    /// Vertices.
    pub vertices: Vec<Vertex>,
    /// Triangle list, counter-clockwise when seen from outside.
    pub indices: Vec<u32>,
}

impl Mesh {
    /// Number of triangles.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// FNV-1a hash of all vertex and index bytes: stable for equal input.
    #[must_use]
    pub fn content_hash(&self) -> u64 {
        let h = fnv1a(bytemuck::cast_slice(&self.vertices));
        let mut bytes = h.to_le_bytes().to_vec();
        bytes.extend_from_slice(bytemuck::cast_slice(&self.indices));
        fnv1a(&bytes)
    }

    /// Axis-aligned bounds, `None` for an empty mesh.
    #[must_use]
    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        let mut it = self.vertices.iter().map(|v| Vec3::from(v.pos));
        let first = it.next()?;
        Some(it.fold((first, first), |(lo, hi), p| (lo.min(p), hi.max(p))))
    }

    /// Total surface area.
    #[must_use]
    pub fn area(&self) -> f32 {
        self.indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|t| {
                let a = Vec3::from(self.vertices[t[0] as usize].pos);
                let b = Vec3::from(self.vertices[t[1] as usize].pos);
                let c = Vec3::from(self.vertices[t[2] as usize].pos);
                (b - a).cross(c - a).length() * 0.5
            })
            .sum()
    }

    /// Edges that are not shared by exactly two triangles (0 for a closed manifold).
    #[must_use]
    pub fn open_edge_count(&self) -> usize {
        let mut edges: std::collections::HashMap<(u32, u32), u32> = std::collections::HashMap::new();
        for t in self.indices.as_chunks::<3>().0.iter() {
            for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
                let k = if a < b { (a, b) } else { (b, a) };
                *edges.entry(k).or_insert(0) += 1;
            }
        }
        edges.values().filter(|&&c| c != 2).count()
    }

    /// Appends another mesh.
    pub fn append(&mut self, other: &Mesh) {
        let base = self.vertices.len() as u32;
        self.vertices.extend_from_slice(&other.vertices);
        self.indices.extend(other.indices.iter().map(|i| i + base));
    }
}

/// Packs a linear colour into the vertex format.
#[must_use]
pub fn pack_color(c: Vec3, a: f32) -> u32 {
    let q = |x: f32| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    q(c.x) | (q(c.y) << 8) | (q(c.z) << 16) | (q(a) << 24)
}

/// Meshing quality (voxel edge lengths).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MeshQuality {
    /// 4 cm body voxels. Tests and previews.
    Low,
    /// 2.5 cm.
    Medium,
    /// 1.5 cm.
    High,
    /// 1 cm.
    Ultra,
}

impl MeshQuality {
    /// Body voxel size in metres.
    #[must_use]
    pub fn body_voxel(self) -> f32 {
        match self {
            Self::Low => 0.040,
            Self::Medium => 0.025,
            Self::High => 0.015,
            Self::Ultra => 0.010,
        }
    }

    /// Antler voxel size (finer: tines are 1.4 cm wide at the tip).
    #[must_use]
    pub fn antler_voxel(self) -> f32 {
        match self {
            Self::Low => 0.016,
            Self::Medium => 0.011,
            Self::High => 0.008,
            Self::Ultra => 0.006,
        }
    }
}

/// Forward component of the eye axis relative to its sideways component (tan 25 degrees).
const EYE_FORWARD_TILT: f32 = 0.47;

const BLOCK: usize = 8;

/// Meshes `f` inside `[min, max]` with the given voxel size.
///
/// `attrs(p, n)` supplies each vertex's packed colour and attribute. `threads` bounds the number of
/// evaluation threads.
pub fn surface_nets<F, A>(f: &F, min: Vec3, max: Vec3, voxel: f32, threads: usize, attrs: &A) -> Mesh
where
    F: Fn(Vec3) -> f32 + Sync,
    A: Fn(Vec3, Vec3) -> (u32, f32) + Sync,
{
    surface_nets_cancellable(f, min, max, voxel, threads, attrs, &|| false).unwrap_or_default()
}

/// [`surface_nets`] that polls `cancelled` once per 8-voxel block row and per cell layer (a few milliseconds
/// apart even at the finest quality) and returns `None` when it reports `true`.
pub fn surface_nets_cancellable<F, A>(
    f: &F,
    min: Vec3,
    max: Vec3,
    voxel: f32,
    threads: usize,
    attrs: &A,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Option<Mesh>
where
    F: Fn(Vec3) -> f32 + Sync,
    A: Fn(Vec3, Vec3) -> (u32, f32) + Sync,
{
    let size = max - min;
    let nx = (size.x / voxel).ceil() as usize + 2;
    let ny = (size.y / voxel).ceil() as usize + 2;
    let nz = (size.z / voxel).ceil() as usize + 2;
    let at = |x: usize, y: usize, z: usize| min + Vec3::new(x as f32, y as f32, z as f32) * voxel;
    let mut values = vec![0.0f32; nx * ny * nz];

    // 1. Sample the field, skipping blocks that are provably far from the surface.
    let layer = nx * ny;
    let blocks_z = nz.div_ceil(BLOCK);
    let threads = threads.clamp(1, blocks_z.max(1));
    let per = blocks_z.div_ceil(threads);
    let half_diag = voxel * BLOCK as f32 * 0.866_025_4;
    std::thread::scope(|s| {
        let mut rest: &mut [f32] = &mut values;
        for t in 0..threads {
            let bz0 = t * per;
            let bz1 = ((t + 1) * per).min(blocks_z);
            if bz0 >= bz1 {
                break;
            }
            let z0 = bz0 * BLOCK;
            let z1 = (bz1 * BLOCK).min(nz);
            let (mine, tail) = rest.split_at_mut((z1 - z0) * layer);
            rest = tail;
            s.spawn(move || {
                for bz in bz0..bz1 {
                    for by in 0..ny.div_ceil(BLOCK) {
                        if cancelled() {
                            return;
                        }
                        for bx in 0..nx.div_ceil(BLOCK) {
                            let (x0, y0, zb0) = (bx * BLOCK, by * BLOCK, bz * BLOCK);
                            let (x1, y1, zb1) = ((x0 + BLOCK).min(nx), (y0 + BLOCK).min(ny), (zb0 + BLOCK).min(nz));
                            let centre = at(x0, y0, zb0) + Vec3::splat(voxel * BLOCK as f32 * 0.5);
                            let dc = f(centre);
                            let cull = dc.abs() > half_diag * 1.6;
                            for z in zb0..zb1 {
                                for y in y0..y1 {
                                    let row = (z - z0) * layer + y * nx;
                                    for x in x0..x1 {
                                        mine[row + x] = if cull { dc } else { f(at(x, y, z)) };
                                    }
                                }
                            }
                        }
                    }
                }
            });
        }
    });
    if cancelled() {
        return None;
    }
    let val = |x: usize, y: usize, z: usize| values[(z * ny + y) * nx + x];

    // 2. One vertex per cell that straddles the surface.
    let mut cell_vertex = vec![u32::MAX; nx * ny * nz];
    let mut mesh = Mesh::default();
    const CORNERS: [(usize, usize, usize); 8] =
        [(0, 0, 0), (1, 0, 0), (0, 1, 0), (1, 1, 0), (0, 0, 1), (1, 0, 1), (0, 1, 1), (1, 1, 1)];
    const EDGES: [(usize, usize); 12] =
        [(0, 1), (2, 3), (4, 5), (6, 7), (0, 2), (1, 3), (4, 6), (5, 7), (0, 4), (1, 5), (2, 6), (3, 7)];
    for z in 0..nz - 1 {
        if cancelled() {
            return None;
        }
        for y in 0..ny - 1 {
            for x in 0..nx - 1 {
                let mut c = [0.0f32; 8];
                let mut neg = 0;
                for (i, (dx, dy, dz)) in CORNERS.iter().enumerate() {
                    c[i] = val(x + dx, y + dy, z + dz);
                    if c[i] < 0.0 {
                        neg += 1;
                    }
                }
                if neg == 0 || neg == 8 {
                    continue;
                }
                let mut sum = Vec3::ZERO;
                let mut n = 0.0;
                for (a, b) in EDGES {
                    if (c[a] < 0.0) != (c[b] < 0.0) {
                        let t = c[a] / (c[a] - c[b]);
                        let pa = Vec3::new(CORNERS[a].0 as f32, CORNERS[a].1 as f32, CORNERS[a].2 as f32);
                        let pb = Vec3::new(CORNERS[b].0 as f32, CORNERS[b].1 as f32, CORNERS[b].2 as f32);
                        sum += pa + (pb - pa) * t;
                        n += 1.0;
                    }
                }
                let mut p = at(x, y, z) + sum / n * voxel;
                // Project onto the zero set (two Newton steps along the gradient).
                for _ in 0..2 {
                    let g = gradient(f, p, voxel * 0.25);
                    let gl = g.length_squared();
                    if gl > 1e-12 {
                        let d = f(p);
                        p -= g * (d / gl);
                    }
                }
                let g = gradient(f, p, voxel * 0.25);
                let nrm = if g.length_squared() > 1e-12 { g.normalize() } else { Vec3::Y };
                let (color, attr) = attrs(p, nrm);
                cell_vertex[(z * ny + y) * nx + x] = mesh.vertices.len() as u32;
                mesh.vertices.push(Vertex { pos: p.into(), color, normal: nrm.into(), attr, shaft: 0, plume: 0 });
            }
        }
    }

    // 3. Quads across every sign-changing grid edge.
    let cv = |x: usize, y: usize, z: usize| cell_vertex[(z * ny + y) * nx + x];
    for z in 0..nz - 1 {
        if cancelled() {
            return None;
        }
        for y in 0..ny - 1 {
            for x in 0..nx - 1 {
                let here = val(x, y, z) < 0.0;
                // Edges along +x, +y, +z from this lattice point.
                for axis in 0..3 {
                    let (nxp, nyp, nzp) = match axis {
                        0 => (x + 1, y, z),
                        1 => (x, y + 1, z),
                        _ => (x, y, z + 1),
                    };
                    if (val(nxp, nyp, nzp) < 0.0) == here {
                        continue;
                    }
                    // The four cells around the edge need a lower neighbour in the two other axes.
                    let (u, w) = match axis {
                        0 => (1, 2),
                        1 => (2, 0),
                        _ => (0, 1),
                    };
                    let p = [x, y, z];
                    if p[u] == 0 || p[w] == 0 {
                        continue;
                    }
                    let cell = |du: usize, dw: usize| {
                        let mut q = p;
                        q[u] -= du;
                        q[w] -= dw;
                        cv(q[0], q[1], q[2])
                    };
                    let (a, b, c, d) = (cell(1, 1), cell(0, 1), cell(0, 0), cell(1, 0));
                    if a == u32::MAX || b == u32::MAX || c == u32::MAX || d == u32::MAX {
                        continue;
                    }
                    // Outward = from negative to positive.
                    let quad = if here { [a, b, c, d] } else { [a, d, c, b] };
                    let pos = |i: u32| Vec3::from(mesh.vertices[i as usize].pos);
                    let d02 = (pos(quad[0]) - pos(quad[2])).length_squared();
                    let d13 = (pos(quad[1]) - pos(quad[3])).length_squared();
                    if d02 <= d13 {
                        mesh.indices.extend_from_slice(&[quad[0], quad[1], quad[2], quad[0], quad[2], quad[3]]);
                    } else {
                        mesh.indices.extend_from_slice(&[quad[1], quad[2], quad[3], quad[1], quad[3], quad[0]]);
                    }
                }
            }
        }
    }
    Some(mesh)
}

/// UV sphere (32 x 16) of radius `r` at `c`; `color` packed; `attr` copied to all vertices.
#[must_use]
pub fn uv_sphere(c: Vec3, r: f32, color: u32, attr: f32) -> Mesh {
    let (seg, rings) = (32usize, 16usize);
    let mut m = Mesh::default();
    for i in 0..=rings {
        let th = std::f32::consts::PI * i as f32 / rings as f32;
        for j in 0..=seg {
            let ph = std::f32::consts::TAU * j as f32 / seg as f32;
            let n = Vec3::new(th.sin() * ph.cos(), th.cos(), th.sin() * ph.sin());
            m.vertices.push(Vertex { pos: (c + n * r).into(), color, normal: n.into(), attr, shaft: 0, plume: 0 });
        }
    }
    for i in 0..rings {
        for j in 0..seg {
            let a = (i * (seg + 1) + j) as u32;
            let b = a + (seg + 1) as u32;
            m.indices.extend_from_slice(&[a, a + 1, b, a + 1, b + 1, b]);
        }
    }
    // Make winding outward regardless of the parametrisation above.
    fix_winding_outward(&mut m, c);
    m
}

/// Torus with its axis along `axis` (unit), major radius `big`, minor radius `small`.
#[must_use]
pub fn torus(c: Vec3, axis: Vec3, big: f32, small: f32, color: u32) -> Mesh {
    let (seg, ring) = (32usize, 8usize);
    let u = axis.any_orthonormal_vector();
    let w = axis.cross(u);
    let mut m = Mesh::default();
    for i in 0..=seg {
        let a = std::f32::consts::TAU * i as f32 / seg as f32;
        let dir = u * a.cos() + w * a.sin();
        let centre = c + dir * big;
        for j in 0..=ring {
            let b = std::f32::consts::TAU * j as f32 / ring as f32;
            let n = dir * b.cos() + axis * b.sin();
            m.vertices.push(Vertex {
                pos: (centre + n * small).into(),
                color,
                normal: n.into(),
                attr: 0.0,
                shaft: 0,
                plume: 0,
            });
        }
    }
    for i in 0..seg {
        for j in 0..ring {
            let a = (i * (ring + 1) + j) as u32;
            let b = a + (ring + 1) as u32;
            m.indices.extend_from_slice(&[a, b, a + 1, a + 1, b, b + 1]);
        }
    }
    let ctr = c;
    // Winding check per triangle against the vertex normal.
    for t in m.indices.as_chunks_mut::<3>().0.iter_mut() {
        let p = |i: u32| Vec3::from(m.vertices[i as usize].pos);
        let n = (p(t[1]) - p(t[0])).cross(p(t[2]) - p(t[0]));
        let vn = Vec3::from(m.vertices[t[0] as usize].normal);
        if n.dot(vn) < 0.0 {
            t.swap(1, 2);
        }
    }
    let _ = ctr;
    m
}

fn fix_winding_outward(m: &mut Mesh, centre: Vec3) {
    for t in m.indices.as_chunks_mut::<3>().0.iter_mut() {
        let p = |i: u32| Vec3::from(m.vertices[i as usize].pos);
        let n = (p(t[1]) - p(t[0])).cross(p(t[2]) - p(t[0]));
        if n.dot(p(t[0]) - centre) < 0.0 {
            t.swap(1, 2);
        }
    }
}

/// All meshes of the moose.
#[derive(Debug, Clone, Default)]
pub struct MooseMeshes {
    /// Furred body (strands grow from here).
    pub body: Mesh,
    /// Both antlers.
    pub antlers: Mesh,
    /// Hooves and dewclaws.
    pub hooves: Mesh,
    /// Eyeballs.
    pub eyes: Mesh,
    /// Dark lid rings around the eyes.
    pub lids: Mesh,
}

impl MooseMeshes {
    /// Hash over all parts.
    #[must_use]
    pub fn content_hash(&self) -> u64 {
        let mut bytes = Vec::new();
        for m in [&self.body, &self.antlers, &self.hooves, &self.eyes, &self.lids] {
            bytes.extend_from_slice(&m.content_hash().to_le_bytes());
        }
        fnv1a(&bytes)
    }

    /// Total triangles.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.body.triangle_count()
            + self.antlers.triangle_count()
            + self.hooves.triangle_count()
            + self.eyes.triangle_count()
            + self.lids.triangle_count()
    }
}

/// Builds every mesh of `model`. Deterministic for any `threads`.
#[must_use]
pub fn build_moose_meshes(model: &MooseModel, quality: MeshQuality, threads: usize) -> MooseMeshes {
    build_moose_meshes_cancellable(model, quality, threads, None).unwrap_or_else(|_| MooseMeshes::default())
}

/// [`build_moose_meshes`] that polls `cancel` every few milliseconds.
///
/// # Errors
/// [`GpuError::Cancelled`] when `cancel` fires.
pub fn build_moose_meshes_cancellable(
    model: &MooseModel,
    quality: MeshQuality,
    threads: usize,
    cancel: Option<&CancelToken>,
) -> Result<MooseMeshes, GpuError> {
    let stop = || cancel.is_some_and(CancelToken::is_cancelled);
    let (bmin, bmax) = model.body_bounds();
    let body = surface_nets_cancellable(
        &|p| model.body_distance(p),
        bmin,
        bmax,
        quality.body_voxel(),
        threads,
        &|p, n| {
            let (c, wet) = body_vertex_color(model, p, n);
            (c, wet)
        },
        &stop,
    )
    .ok_or(GpuError::Cancelled)?;
    let (amin, amax) = model.antler_bounds();
    let burrs = model.antler_burrs();
    let antlers = surface_nets_cancellable(
        &|p| model.antler_distance(p),
        amin,
        amax,
        quality.antler_voxel(),
        threads,
        &|p, _n| {
            let burr = if p.z >= 0.0 { burrs[0] } else { burrs[1] };
            let t = ((p - burr).length() / 1.0).clamp(0.0, 1.0);
            (pack_color(Vec3::new(0.5, 0.4, 0.3), 1.0), t)
        },
        &stop,
    )
    .ok_or(GpuError::Cancelled)?;
    let mut hooves = Mesh::default();
    for (lo, hi) in model.hoof_bounds() {
        let m = surface_nets_cancellable(
            &|p| model.hoof_distance(p),
            lo,
            hi,
            0.004,
            threads,
            &|_, _| (pack_color(Vec3::new(0.05, 0.04, 0.03), 1.0), 0.0),
            &stop,
        )
        .ok_or(GpuError::Cancelled)?;
        hooves.append(&m);
    }
    let mut eyes = Mesh::default();
    let mut lids = Mesh::default();
    for c in model.eye_centres {
        eyes.append(&uv_sphere(c, model.eye_radius, pack_color(Vec3::new(0.012, 0.008, 0.006), 1.0), 0.0));
        // Lid ring: axis pointing out of the head and a little forward (the eye looks 25 degrees ahead of sideways).
        let local_z = model.head_pose.inverse().transform_point3(c).z;
        let side = Vec3::new(EYE_FORWARD_TILT, 0.0, local_z.signum());
        let axis = model.head_pose.transform_vector3(side).normalize();
        let ring_centre = c + axis * (model.eye_radius * 0.45);
        lids.append(&torus(
            ring_centre,
            axis,
            model.eye_radius * 0.82,
            0.005,
            pack_color(Vec3::new(0.004, 0.003, 0.002), 1.0),
        ));
    }
    Ok(MooseMeshes { body, antlers, hooves, eyes, lids })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sphere_mesh(voxel: f32, threads: usize) -> Mesh {
        surface_nets(&|p: Vec3| p.length() - 0.5, Vec3::splat(-0.7), Vec3::splat(0.7), voxel, threads, &|_, _| (0, 0.0))
    }

    #[test]
    fn sphere_is_closed_round_and_outward_facing() {
        let m = sphere_mesh(0.05, 1);
        assert!(m.triangle_count() > 100);
        assert_eq!(m.open_edge_count(), 0);
        for v in &m.vertices {
            let r = Vec3::from(v.pos).length();
            assert!((r - 0.5).abs() < 0.01, "r={r}");
        }
        // Area close to 4 pi r^2.
        let a = m.area();
        assert!((a - 4.0 * std::f32::consts::PI * 0.25).abs() < 0.12, "area {a}");
        // Winding: geometric normal agrees with the vertex normal.
        for t in m.indices.as_chunks::<3>().0.iter() {
            let p = |i: u32| Vec3::from(m.vertices[i as usize].pos);
            let n = (p(t[1]) - p(t[0])).cross(p(t[2]) - p(t[0]));
            assert!(n.dot(Vec3::from(m.vertices[t[0] as usize].normal)) > 0.0);
        }
    }

    #[test]
    fn meshing_is_independent_of_thread_count() {
        assert_eq!(sphere_mesh(0.05, 1).content_hash(), sphere_mesh(0.05, 3).content_hash());
    }

    #[test]
    fn analytic_meshes_face_outward() {
        let s = uv_sphere(Vec3::ZERO, 1.0, 0, 0.0);
        for t in s.indices.as_chunks::<3>().0.iter() {
            let p = |i: u32| Vec3::from(s.vertices[i as usize].pos);
            let n = (p(t[1]) - p(t[0])).cross(p(t[2]) - p(t[0]));
            if n.length_squared() > 1e-12 {
                assert!(n.dot(p(t[0])) > 0.0);
            }
        }
    }
}
