//! Deterministic strand generation: guard hairs grown from the body mesh with region masks,
//! clumping and colour jitter, and underfur that follows its nearest guide hairs.
//!
//! # Memory model
//!
//! A strand is stored as one 64-byte [`Root`]; its curve is evaluated analytically in the vertex shader
//! (`strand_common.wgsl::rest_point`) and displaced by the simulated guide hairs, so 16 M strands cost
//! 1 GiB of roots plus roughly 0.1 GiB of guide state instead of ~13 GiB of explicit vertices.
//!
//! # Determinism
//!
//! Strand `i` of population `p` draws everything from `Pcg32::for_item(seed, p, i)`; nothing depends on
//! generation order or thread count.

use super::mesh::{Mesh, pack_color};
use super::regions::{blend, face_tinted, underfur_color};
use super::rng::{MASTER_SEED, Pcg32, fnv1a};
use super::sdf::MooseModel;
use glam::Vec3;
use std::collections::HashMap;
use std::ops::Range;

/// One strand root, 64 bytes, matches WGSL `Root`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Root {
    /// Root position on the skin (body frame).
    pub pos: [f32; 3],
    /// Strand length (m). Zero = not drawn.
    pub len: f32,
    /// Initial direction (unit).
    pub dir: [f32; 3],
    /// Gravity droop factor.
    pub bend: f32,
    /// Root colour: sqrt-encoded linear RGB in RGBA8.
    pub col_root: u32,
    /// Tip colour, same encoding.
    pub col_tip: u32,
    /// Per-strand random seed.
    pub seed: u32,
    /// Bit 0: underfur. Bits 8..15: dominant region index.
    pub flags: u32,
    /// Primary guide index.
    pub guide0: u32,
    /// Secondary guide index.
    pub guide1: u32,
    /// Clump offset at the tip, `pack4x8snorm` of `offset / 0.04 m`.
    pub clump: u32,
    /// Weight of `guide0` (`guide1` gets `1 - w`).
    pub guide_w: f32,
}

/// Flag bit: underfur strand.
pub const FLAG_UNDERFUR: u32 = 1;

/// Density presets of concept section 5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum DensityPreset {
    /// 150 k strands, 4 segments.
    Low,
    /// 600 k, 6.
    Medium,
    /// 2 M, 8.
    High,
    /// 6 M, 8.
    Ultra,
    /// 16 M, 12.
    Extreme,
}

impl DensityPreset {
    /// Guard + underfur strands in total.
    #[must_use]
    pub fn strands(self) -> u64 {
        match self {
            Self::Low => 150_000,
            Self::Medium => 600_000,
            Self::High => 2_000_000,
            Self::Ultra => 6_000_000,
            Self::Extreme => 16_000_000,
        }
    }

    /// Segments per strand.
    #[must_use]
    pub fn segments(self) -> u32 {
        match self {
            Self::Low => 4,
            Self::Medium => 6,
            Self::High | Self::Ultra => 8,
            Self::Extreme => 12,
        }
    }

    /// Display name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::Ultra => "Ultra",
            Self::Extreme => "Extreme",
        }
    }
}

/// Coat generation parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoatSpec {
    /// Guard + underfur strands in total (underfur is 3x the guard count).
    pub total_strands: u64,
    /// Segments per strand.
    pub segments: u32,
    /// Master seed.
    pub seed: u64,
    /// Upper bound on simulated guide hairs.
    pub max_guides: u32,
}

impl CoatSpec {
    /// The spec of a density preset with the master seed.
    #[must_use]
    pub fn preset(d: DensityPreset) -> Self {
        Self { total_strands: d.strands(), segments: d.segments(), seed: MASTER_SEED, max_guides: 262_144 }
    }

    /// Number of guard strands (a quarter of the total).
    #[must_use]
    pub fn guard_count(&self) -> u64 {
        (self.total_strands / 4).max(1)
    }

    /// Number of underfur strands (three guards' worth per guard).
    #[must_use]
    pub fn under_count(&self) -> u64 {
        self.total_strands.saturating_sub(self.guard_count())
    }

    /// Simulated guide hairs.
    #[must_use]
    pub fn guide_count(&self) -> u32 {
        let g = self.guard_count();
        (g / 8).clamp(g.min(64), u64::from(self.max_guides.max(1))) as u32
    }

    /// Bytes of root storage for the whole coat.
    #[must_use]
    pub fn root_bytes(&self) -> u64 {
        self.total_strands * std::mem::size_of::<Root>() as u64
    }
}

const POP_GUARD: u64 = 1;
const POP_UNDER: u64 = 2;

/// Height of the pastern's lower end: no hair grows below this, so the hooves show.
const HOOF_BARE_Y: f32 = 0.085;
/// Height above which the lower-leg hair is at full length.
const HOOF_FULL_Y: f32 = 0.17;

/// Hairs shorter than this (m) are not grown: they would be invisible slivers.
const MIN_HAIR_LEN: f32 = 0.004;

/// Length factor that fades the coat out around the hooves (rest-pose height `y`).
fn hoof_fade(y: f32) -> f32 {
    let t = ((y - HOOF_BARE_Y) / (HOOF_FULL_Y - HOOF_BARE_Y)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn luminance(c: Vec3) -> f32 {
    c.dot(Vec3::new(0.3, 0.55, 0.15))
}

fn enc_color(c: Vec3) -> u32 {
    pack_color(Vec3::new(c.x.max(0.0).sqrt(), c.y.max(0.0).sqrt(), c.z.max(0.0).sqrt()), 1.0)
}

fn snorm8(x: f32) -> u32 {
    u32::from(((x.clamp(-1.0, 1.0) * 127.0).round() as i8) as u8)
}

fn pack_clump(off: Vec3) -> u32 {
    let o = off / 0.04;
    snorm8(o.x) | (snorm8(o.y) << 8) | (snorm8(o.z) << 16)
}

/// Spatial hash of the guide roots.
#[derive(Debug, Clone)]
struct GuideGrid {
    cell: f32,
    map: HashMap<(i32, i32, i32), Vec<u32>>,
}

impl GuideGrid {
    fn key(&self, p: Vec3) -> (i32, i32, i32) {
        ((p.x / self.cell).floor() as i32, (p.y / self.cell).floor() as i32, (p.z / self.cell).floor() as i32)
    }

    fn build(guides: &[Root], cell: f32) -> Self {
        let mut g = Self { cell, map: HashMap::new() };
        for (i, r) in guides.iter().enumerate() {
            g.map.entry(g.key(Vec3::from(r.pos))).or_default().push(i as u32);
        }
        g
    }

    /// The two best guides for a strand at `p` with normal `n`: `(index, dist2)` each.
    fn nearest2(&self, guides: &[Root], p: Vec3, region: Option<u32>) -> [(u32, f32); 2] {
        let mut best = [(u32::MAX, f32::MAX); 2];
        for radius in [1i32, 2, 4] {
            let (cx, cy, cz) = self.key(p);
            for dz in -radius..=radius {
                for dy in -radius..=radius {
                    for dx in -radius..=radius {
                        if let Some(list) = self.map.get(&(cx + dx, cy + dy, cz + dz)) {
                            for &gi in list {
                                let g = &guides[gi as usize];
                                let d2 = (Vec3::from(g.pos) - p).length_squared();
                                // Prefer guides of the same coat region over marginally closer ones.
                                let penalty = match region {
                                    Some(r) if (g.flags >> 8) & 0xff != r => 0.0025,
                                    _ => 0.0,
                                };
                                let score = d2 + penalty;
                                if score < best[0].1 || (score == best[0].1 && gi < best[0].0) {
                                    best[1] = best[0];
                                    best[0] = (gi, score);
                                } else if (score < best[1].1 || (score == best[1].1 && gi < best[1].0))
                                    && gi != best[0].0
                                {
                                    best[1] = (gi, score);
                                }
                            }
                        }
                    }
                }
            }
            if best[1].0 != u32::MAX {
                break;
            }
        }
        if best[0].0 == u32::MAX {
            best[0] = (0, 0.0);
        }
        if best[1].0 == u32::MAX {
            best[1] = best[0];
        }
        best
    }
}

/// Generates strand roots on demand, in any order and in parallel.
#[derive(Debug, Clone)]
pub struct CoatGenerator {
    spec: CoatSpec,
    model: MooseModel,
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    tris: Vec<[u32; 3]>,
    cdf: Vec<f64>,
    guides: Vec<Root>,
    grid: GuideGrid,
    stride: u64,
}

fn par_fill<F>(range: Range<u64>, threads: usize, f: F) -> Vec<Root>
where
    F: Fn(u64) -> Root + Sync,
{
    let n = (range.end - range.start) as usize;
    let mut out = vec![Root::zeroed_root(); n];
    let threads = threads.clamp(1, 64).min(n.max(1));
    let per = n.div_ceil(threads).max(1);
    let start = range.start;
    std::thread::scope(|s| {
        for (ci, chunk) in out.chunks_mut(per).enumerate() {
            let f = &f;
            s.spawn(move || {
                for (k, slot) in chunk.iter_mut().enumerate() {
                    *slot = f(start + (ci * per + k) as u64);
                }
            });
        }
    });
    out
}

impl Root {
    fn zeroed_root() -> Self {
        bytemuck::Zeroable::zeroed()
    }
}

impl CoatGenerator {
    /// Prepares generation over `body` (the furred body mesh) for `model`.
    #[must_use]
    pub fn new(model: &MooseModel, body: &Mesh, spec: CoatSpec, threads: usize) -> Self {
        let positions: Vec<Vec3> = body.vertices.iter().map(|v| Vec3::from(v.pos)).collect();
        let normals: Vec<Vec3> = body.vertices.iter().map(|v| Vec3::from(v.normal)).collect();
        let tris: Vec<[u32; 3]> = body.indices.as_chunks::<3>().0.iter().map(|t| [t[0], t[1], t[2]]).collect();
        let mut cdf = Vec::with_capacity(tris.len());
        let mut acc = 0.0f64;
        for t in &tris {
            let (a, b, c) = (positions[t[0] as usize], positions[t[1] as usize], positions[t[2] as usize]);
            acc += f64::from((b - a).cross(c - a).length() * 0.5);
            cdf.push(acc);
        }
        let mut me = Self {
            spec,
            model: model.clone(),
            positions,
            normals,
            tris,
            cdf,
            guides: Vec::new(),
            grid: GuideGrid { cell: 1.0, map: HashMap::new() },
            stride: 1,
        };
        let guard = spec.guard_count();
        let gc = u64::from(spec.guide_count());
        me.stride = (guard / gc).max(1);
        let guide_ids = move |j: u64| j * (guard / gc).max(1);
        let area = acc.max(1e-6) as f32;
        let spacing = (area / gc as f32).sqrt();
        let me_ref = &me;
        let mut guides = par_fill(0..gc, threads, |j| me_ref.make_guard(guide_ids(j)));
        // A guide's own guide is itself.
        for (j, g) in guides.iter_mut().enumerate() {
            g.guide0 = j as u32;
            g.guide1 = j as u32;
            g.guide_w = 1.0;
        }
        me.grid = GuideGrid::build(&guides, (spacing * 1.5).max(0.015));
        me.guides = guides;
        me
    }

    /// The generation parameters.
    #[must_use]
    pub fn spec(&self) -> &CoatSpec {
        &self.spec
    }

    /// Roots of the simulated guide hairs (their `guide0`/`guide1` are their own index).
    #[must_use]
    pub fn guides(&self) -> &[Root] {
        &self.guides
    }

    /// Total body-mesh surface area in m^2.
    #[must_use]
    pub fn surface_area(&self) -> f64 {
        self.cdf.last().copied().unwrap_or(0.0)
    }

    fn sample_surface(&self, rng: &mut Pcg32, i: u64, count: u64) -> (Vec3, Vec3) {
        let total = self.surface_area();
        let u = ((i as f64 + f64::from(rng.next_f32())) / count as f64) * total;
        let t = self.cdf.partition_point(|&c| c < u).min(self.tris.len().saturating_sub(1));
        let tri = self.tris[t];
        let (mut r1, mut r2) = (rng.next_f32(), rng.next_f32());
        if r1 + r2 > 1.0 {
            r1 = 1.0 - r1;
            r2 = 1.0 - r2;
        }
        let w = [1.0 - r1 - r2, r1, r2];
        let mut p = Vec3::ZERO;
        let mut n = Vec3::ZERO;
        for k in 0..3 {
            p += self.positions[tri[k] as usize] * w[k];
            n += self.normals[tri[k] as usize] * w[k];
        }
        (p, if n.length_squared() > 1e-12 { n.normalize() } else { Vec3::Y })
    }

    /// Guard strand `i` without guide assignment.
    fn make_guard(&self, i: u64) -> Root {
        let mut rng = Pcg32::for_item(self.spec.seed, POP_GUARD, i);
        let count = self.spec.guard_count();
        let mut pos;
        let mut n;
        let mut attempts = 0;
        loop {
            (pos, n) = self.sample_surface(&mut rng, i, count);
            attempts += 1;
            if self.model.bare_skin(pos) < 0.5 || attempts >= 4 {
                break;
            }
        }
        let bare = self.model.bare_skin(pos) >= 0.5;
        let w = self.model.region_weights(pos, n);
        let bp = blend(&w);
        // The mane (region 1) varies much more in length than the rest of the coat, and a tenth of its hairs are
        // markedly longer: the withers silhouette against the rim lights is then irregular and hair-like.
        let mane = w[1];
        let mut len_var = 1.0 + rng.range(-0.2, 0.2) * (1.0 + 1.0 * mane);
        if mane > 0.3 && rng.next_f32() < 0.12 {
            len_var *= 1.0 + mane * rng.range(0.2, 0.5);
        }
        let len = rng.range(bp.length.0, bp.length.1.max(bp.length.0 + 1e-4))
            * len_var
            * hoof_fade(pos.y)
            * self.model.eye_clearance(pos);
        // Hair too short to see (the fade-out around the hooves) is not grown at all.
        let len = if len < MIN_HAIR_LEN { 0.0 } else { len };
        let melanin = 1.0 + rng.range(-0.12, 0.12);
        let (face_root, face_tip) = face_tinted(&self.model, pos, bp.root, bp.tip);
        let root = face_root * melanin;
        let mut tip = face_tip * melanin;
        // A few sun-bleached tips: warm and subtle, so the coat stays dark chocolate.
        if rng.next_f32() < 0.05 {
            tip = tip.lerp(Vec3::new(0.20, 0.145, 0.095), 0.5);
        }
        // Direction: along the flow projected on the surface, lifted toward the normal by `upright`.
        let flow = if bp.flow.length_squared() > 1e-8 { bp.flow.normalize() } else { Vec3::NEG_Y };
        let mut t = flow - n * flow.dot(n);
        if t.length_squared() < 1e-6 {
            t = n.any_orthonormal_vector();
        }
        let t = t.normalize();
        let dir = (t.lerp(n, bp.upright.clamp(0.0, 1.0)) + rng.unit_vec3() * (0.10 + 0.14 * mane)).normalize();
        // Clump: seeds on a jittered 3 cm lattice (a coarse Poisson-like set); the tip is pulled 60 % toward
        // the clump axis.
        let cell = 0.03f32;
        let cc = (pos / cell).floor();
        let mut crng = Pcg32::for_item(
            self.spec.seed,
            3,
            (cc.x as i64 as u64).wrapping_mul(73_856_093)
                ^ (cc.y as i64 as u64).wrapping_mul(19_349_663)
                ^ (cc.z as i64 as u64).wrapping_mul(83_492_791),
        );
        let seed_pos = (cc + Vec3::new(crng.range(0.2, 0.8), crng.range(0.2, 0.8), crng.range(0.2, 0.8))) * cell;
        let mut off = (seed_pos - pos) * 0.6;
        off -= n * off.dot(n);
        let off = off.clamp_length_max(0.035);
        let region = w.iter().enumerate().fold((0usize, -1.0f32), |a, (k, &x)| if x > a.1 { (k, x) } else { a }).0;
        Root {
            pos: pos.into(),
            len: if bare { 0.0 } else { len },
            dir: dir.into(),
            bend: bp.bend * rng.range(0.8, 1.2),
            col_root: enc_color(root),
            col_tip: enc_color(tip),
            seed: rng.next_u32(),
            flags: (region as u32) << 8,
            guide0: 0,
            guide1: 0,
            clump: pack_clump(off),
            guide_w: 1.0,
        }
    }

    /// Guard strand `i` with its guide assignment.
    #[must_use]
    pub fn guard_root(&self, i: u64) -> Root {
        let mut r = self.make_guard(i);
        if i.is_multiple_of(self.stride) && i / self.stride < self.guides.len() as u64 {
            let g = (i / self.stride) as u32;
            r.guide0 = g;
            r.guide1 = g;
            r.guide_w = 1.0;
        } else {
            let region = (r.flags >> 8) & 0xff;
            self.assign_guides(&mut r, Some(region));
        }
        r
    }

    fn assign_guides(&self, r: &mut Root, region: Option<u32>) {
        let [(g0, d0), (g1, d1)] = self.grid.nearest2(&self.guides, Vec3::from(r.pos), region);
        r.guide0 = g0;
        r.guide1 = g1;
        let (a, b) = (d0.sqrt().max(1e-5), d1.sqrt().max(1e-5));
        r.guide_w = if g0 == g1 { 1.0 } else { b / (a + b) };
    }

    /// Underfur strand `j`: short, crimped, following its nearest guides.
    #[must_use]
    pub fn under_root(&self, j: u64) -> Root {
        let mut rng = Pcg32::for_item(self.spec.seed, POP_UNDER, j);
        let count = self.spec.under_count().max(1);
        let mut pos;
        let mut n;
        let mut attempts = 0;
        loop {
            (pos, n) = self.sample_surface(&mut rng, j, count);
            attempts += 1;
            if self.model.bare_skin(pos) < 0.5 || attempts >= 4 {
                break;
            }
        }
        let bare = self.model.bare_skin(pos) >= 0.5;
        let mut r = Root::zeroed_root();
        r.pos = pos.into();
        self.assign_guides(&mut r, None);
        let g0 = &self.guides[r.guide0 as usize];
        let g1 = &self.guides[r.guide1 as usize];
        let w = r.guide_w;
        let gdir = (Vec3::from(g0.dir) * w + Vec3::from(g1.dir) * (1.0 - w)).normalize_or_zero();
        let dir = gdir.lerp(n, 0.25).normalize_or_zero();
        let guide_len = g0.len * w + g1.len * (1.0 - w);
        let melanin = 1.0 + rng.range(-0.12, 0.12);
        // The undercoat is `#5d4c3d`, desaturated, but it takes on the local region's darkness: left at its
        // literal colour under every region it would grey the whole animal (art direction note 3) because
        // there are three underfur strands per guard hair.
        let bp = blend(&self.model.region_weights(pos, n));
        let (_, region_tip) = face_tinted(&self.model, pos, bp.root, bp.tip);
        let c = underfur_color().lerp(region_tip, 0.85) * (0.9 * melanin);
        let sat = Vec3::splat(luminance(c));
        let c = sat.lerp(c, 0.7);
        let ulen = 0.4 * guide_len * (1.0 + rng.range(-0.2, 0.2)) * hoof_fade(pos.y) * self.model.eye_clearance(pos);
        r.len = if bare || ulen < MIN_HAIR_LEN { 0.0 } else { ulen };
        r.dir = if dir.length_squared() > 0.5 { dir.into() } else { n.into() };
        r.bend = (g0.bend * w + g1.bend * (1.0 - w)) * 0.6;
        r.col_root = enc_color(c * 0.55);
        r.col_tip = enc_color(c);
        r.seed = rng.next_u32();
        r.flags = FLAG_UNDERFUR | (g0.flags & 0xff00);
        r.clump = 0;
        r
    }

    /// Guard roots `range`, generated with up to `threads` threads.
    #[must_use]
    pub fn guard_roots(&self, range: Range<u64>, threads: usize) -> Vec<Root> {
        par_fill(range, threads, |i| self.guard_root(i))
    }

    /// Underfur roots `range`.
    #[must_use]
    pub fn under_roots(&self, range: Range<u64>, threads: usize) -> Vec<Root> {
        par_fill(range, threads, |j| self.under_root(j))
    }
}

/// Hash of a set of roots (for determinism tests).
#[must_use]
pub fn hash_roots(roots: &[Root]) -> u64 {
    fnv1a(bytemuck::cast_slice(roots))
}
