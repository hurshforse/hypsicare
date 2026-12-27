//! Deterministic strand generation on the feathers' outer faces. Guard barbs fray the vane's edge, two fifths of
//! the underfur lies flush along the painted barbs and the rest is plush: long soft strands that stand off the
//! feathers, lean together in tufts and give the coat its depth. All follow their nearest guide hairs.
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

use super::mascot::{BLUNT, POINTED, width_profile};
use super::mesh::{Mesh, Vertex, pack_color};
use super::rng::{MASTER_SEED, Pcg32, fnv1a};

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
    /// The feather's pigment, sqrt-encoded linear RGB in RGB8; alpha: [`plume_exposure`] at the root.
    pub col_root: u32,
    /// RGBA8: position along the feather at the root and at the end, exposure at the end, distance from the
    /// shaft (0..1 of the half width) at the root.
    pub col_tip: u32,
    /// Per-strand random seed.
    pub seed: u32,
    /// Bit 0: underfur. Bit 1: plush. Bit 2: [`FLAG_FREE`]. Bits 3..7: the feather's merge ([`merge_bits`]).
    /// Bits 8..15: the feather's seed. Bits 16..31: the vane's normal (body frame, octahedral, two snorm8).
    pub flags: u32,
    /// Primary guide index.
    pub guide0: u32,
    /// Secondary guide index.
    pub guide1: u32,
    /// Clump offset at the tip, `pack4x8snorm` of `offset / 0.04 m`; the top byte is the distance from the
    /// shaft at the end (unorm8).
    pub clump: u32,
    /// Weight of `guide0` (`guide1` gets `1 - w`).
    pub guide_w: f32,
}

/// Flag bit: underfur strand.
pub const FLAG_UNDERFUR: u32 = 1;
/// Flag bit: a plush underfur strand, long and soft, standing off the vane. It moves with the guides like a guard.
pub const FLAG_DOWN: u32 = 2;
/// Root flag of a guard barb on a free-standing quill: its fringe shows from behind, so it is never skipped as
/// facing away.
pub const FLAG_FREE: u32 = 4;

/// How a feather's `merge` value (0: it reads by itself, 1: it melts into its neighbours) shades its vane, each
/// as `[at 0, at 1]`. `render.rs` generates the shader's constants from these. Brightness at the root and at the
/// tip, the pale edge, the strength of the overlap shade and the crease along the midrib.
pub(super) const MERGE_ROOT: [f32; 2] = [0.62, 0.92];
pub(super) const MERGE_TIP: [f32; 2] = [1.38, 1.06];
pub(super) const MERGE_EDGE: [f32; 2] = [0.20, 0.05];
pub(super) const MERGE_SHADE: [f32; 2] = [1.0, 0.5];
pub(super) const MERGE_CREASE: [f32; 2] = [0.10, 0.0];
/// How far each web of a vane falls away from the shaft.
pub(super) const WEB_SLOPE: f32 = 0.18;

/// A feather's `free`, `blunt` and `merge` as the fourth byte of a vertex's `shaft`: bit 0, bit 1 and five bits.
/// The top bit stays clear, because the shader reads the byte as a signed fraction.
pub(super) fn pack_vane(free: bool, blunt: bool, merge: f32) -> u32 {
    (u32::from(free) | u32::from(blunt) << 1 | merge_bits(merge) << 2) << 24
}

fn merge_bits(merge: f32) -> u32 {
    (merge.clamp(0.0, 1.0) * 31.0 + 0.5) as u32
}

/// Angle between barb and shaft at the feather's root and at its tip (rad). The strand placement, the painted
/// barbs in `surface.wgsl` (generated constants) and the geometry test all use this one pair.
pub const BARB_ANGLE: [f32; 2] = [0.62, 0.42];

/// The barb angle at `u` along the shaft.
#[must_use]
pub fn barb_angle(u: f32) -> f32 {
    BARB_ANGLE[0] + (BARB_ANGLE[1] - BARB_ANGLE[0]) * u.clamp(0.0, 1.0)
}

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

/// Unit (m) of the half width packed in a vertex's `plume` bytes.
pub(super) const PLUME_WIDTH_UNIT: f32 = 0.13;
/// Feathers at least this wide (half width, m) have the full-size fringe below; narrower ones have it scaled down
/// by [`plume_scale`]. It is where [`FRAY`] meets [`FRAY_LIMIT`].
pub(super) const PLUME_REF_WIDTH: f32 = 0.032;
/// The fringe is never scaled below this.
pub(super) const PLUME_SCALE_MIN: f32 = 0.5;
/// Spacing (m) of the barbs `fs_mesh` paints on a full-size feather.
pub(super) const BARB_SPACING: f32 = 0.005;
/// How far (m) in from its edge a full-size vane frays.
pub(super) const FRAY: f32 = 0.011;
/// The most a fray reaches into a vane, as a share of its half width.
pub(super) const FRAY_LIMIT: f32 = 0.35;
/// How far barbs (in barb spacings) and their clumps (in clumps) wander, in the vane and in the strands on it.
pub(super) const BARB_WOBBLE: f32 = 0.35;
pub(super) const CLUMP_WOBBLE: f32 = 0.2;

/// The size of a feather's barbs and fringe, relative to a full-size one. `fs_mesh` has the same function,
/// generated by `render.rs` from these constants.
pub(super) fn plume_scale(half_width: f32) -> f32 {
    (half_width / PLUME_REF_WIDTH).clamp(PLUME_SCALE_MIN, 1.0)
}

/// Guard barbs end this far beyond the vane's edge (m): the least and the most, chosen by a squared random
/// number (both times [`plume_scale`]), and at most this fraction of the half width.
const OVERRUN: (f32, f32, f32) = (0.003, 0.012, 0.25);
/// How far (rad) a guard barb may turn from its triangle's barb towards the painted one.
const GUARD_TURN: f32 = 0.19;
/// Near the tip, feathers narrower than this (half width, m) get no extra brush of guards.
const TIP_HALF_WIDTH: f32 = 0.02 * PLUME_SCALE_MIN;
/// Guard strand lengths (m); feathers whose barbs would fall outside grow none.
const GUARD_LEN: (f32, f32) = (0.0121, 0.044);
/// Lengths of the flush underfur barbs (m).
const FLUSH_LEN: (f32, f32) = (0.0041, 0.0245);
/// Lengths of the plush (m): the least and the most. In between it follows the feather's half width, so the face
/// stays velvety and the body deep.
const PLUSH_LEN: (f32, f32) = (0.010, 0.062);
/// How far plush stands up along the normal, on feathers that read by themselves and on merged ones.
const PLUSH_LIFT: [f32; 2] = [0.16, 0.50];
/// Its length on feathers that read by themselves, as a share of that on merged ones: scapulars, quills and crest
/// keep their shape under it.
const PLUSH_LOOSE: f32 = 0.3;
/// Plush grows only where the vane is at least this open (exposure above its floor, 0..1): under the row above it
/// would poke through as specks.
const PLUSH_OPEN: f32 = 0.25;
/// Of every `PLUSH_OF.1` underfur strands, `PLUSH_OF.0` are plush.
const PLUSH_OF: (u64, u64) = (3, 5);
/// Edge of the cells (m) whose plush leans together into a tuft, and how far towards the tuft's middle.
const TUFT_CELL: f32 = 0.030;
const TUFT_PULL: f32 = 0.75;
/// Each tuft's own length and lift, as factors, so that the outline breaks into locks of unlike reach.
const TUFT_LEN: (f32, f32) = (0.55, 1.5);
const TUFT_LIFT: (f32, f32) = (0.5, 1.6);
/// One plush strand in this many is a wisp that runs on past its tuft, this much longer.
const WISP_OF: u32 = 24;
const WISP_LEN: f32 = 1.65;
/// Width (m) of a plush strand at [`PLUSH_REF`] strands of the whole coat. Thinner coats get wider strands and
/// denser ones finer, by the square root of the count: that evens out much of the difference in fullness, and a
/// denser coat still looks deeper.
const PLUSH_WIDTH: f32 = 1.1e-3;
const PLUSH_REF: f32 = 600_000.0;

/// The width (m) of a plush strand in a coat of `total` strands.
pub(super) fn plush_width(total: u64) -> f32 {
    (PLUSH_WIDTH * (PLUSH_REF / total.max(1) as f32).sqrt()).clamp(0.20e-3, 4.5e-3)
}

/// A lock of plush: the strands rooted in one cell.
struct Tuft {
    /// Where they lean to.
    centre: Vec3,
    /// Factors on their length and lift.
    len: f32,
    lift: f32,
}

/// The tuft that a point belongs to: of the eight cells around it, the one whose middle is nearest. The middles are
/// scattered within their cells, so that the locks do not line up in rows.
fn tuft(p: Vec3) -> Tuft {
    let base = (p / TUFT_CELL - 0.5).floor();
    let cell_at = |k: u8| {
        let cell = base + Vec3::new(f32::from(k & 1), f32::from(k >> 1 & 1), f32::from(k >> 2));
        let [x, y, z] = cell.to_array().map(|c| c as i32 as u32 as u64);
        let mut rng = Pcg32::for_item(MASTER_SEED, POP_TUFT, x | y << 21 | z << 42);
        let centre = (cell + Vec3::new(rng.next_f32(), rng.next_f32(), rng.next_f32())) * TUFT_CELL;
        (centre, rng)
    };
    let mut near = cell_at(0);
    for k in 1..8 {
        let next = cell_at(k);
        if next.0.distance_squared(p) < near.0.distance_squared(p) {
            near = next;
        }
    }
    let (centre, mut rng) = near;
    Tuft { centre, len: rng.range(TUFT_LEN.0, TUFT_LEN.1), lift: rng.range(TUFT_LIFT.0, TUFT_LIFT.1) }
}

/// Spacing of the clumps painted by `fs_mesh`: one clump per 2.4 barbs.
pub(super) const CLUMP_PHASE: f32 = 0.4167;

const POP_GUARD: u64 = 1;
const POP_UNDER: u64 = 2;
const POP_TUFT: u64 = 3;

fn snorm8(x: f32) -> u32 {
    u32::from(((x.clamp(-1.0, 1.0) * 127.0).round() as i8) as u8)
}

fn pack_clump(off: Vec3) -> u32 {
    let o = off / 0.04;
    snorm8(o.x) | (snorm8(o.y) << 8) | (snorm8(o.z) << 16)
}

/// Octahedral encoding of a unit vector in two snorm8, as `oct_normal` in `strands.wgsl` decodes it.
fn pack_oct(n: Vec3) -> u32 {
    let p = n / (n.x.abs() + n.y.abs() + n.z.abs()).max(1e-6);
    let (mut x, mut y) = (p.x, p.y);
    if p.z < 0.0 {
        (x, y) = ((1.0 - p.y.abs()).copysign(p.x), (1.0 - p.x.abs()).copysign(p.y));
    }
    snorm8(x) | (snorm8(y) << 8)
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

/// A point of the plumage's outer surface.
#[derive(Debug, Clone, Copy)]
struct Sample {
    pos: Vec3,
    /// Smooth normal of the surface.
    n: Vec3,
    /// Vertex colour (sqrt-encoded).
    color: Vec3,
    /// Position along the shaft, root 0 to tip 1.
    u: f32,
    /// Position across the feather, edge -1 to edge +1.
    x: f32,
    frame: TriFrame,
}

impl Sample {
    /// The vane's shading normal as `fs_mesh` sees it: each web falls away from the shaft.
    fn vane_normal(&self) -> Vec3 {
        let side = self.n.cross(self.frame.shaft).normalize_or_zero();
        let crease = MERGE_CREASE[0] + (MERGE_CREASE[1] - MERGE_CREASE[0]) * self.frame.merge;
        let web = WEB_SLOPE * self.x + crease * self.x.signum();
        (self.n + side * web).normalize_or(self.n)
    }

    /// The unit direction across the vane from the midrib towards this point's edge.
    fn outward(&self) -> Vec3 {
        let f = &self.frame;
        let side = (f.uv[0].1 + f.uv[1].1 + f.uv[2].1).signum();
        (f.px.reject_from_normalized(f.shaft) * side).normalize_or_zero()
    }

    /// The direction of the barb as `fs_mesh` paints it here.
    fn painted_barb(&self) -> Vec3 {
        let phi = barb_angle(self.u);
        (self.frame.shaft * phi.cos() + self.outward() * phi.sin()).normalize_or(self.frame.barb)
    }

    /// A guard barb's direction: the triangle's barb, turned towards the painted one by [`GUARD_TURN`] at most.
    fn guard_barb(&self) -> Vec3 {
        let (from, to) = (self.frame.barb, self.painted_barb());
        let angle = from.angle_between(to);
        from.lerp(to, (GUARD_TURN / angle.max(1e-4)).min(1.0)).normalize_or(from)
    }

    /// The run of a barb that leaves this point in direction `dir`.
    fn barb_path(&self, dir: Vec3) -> BarbPath {
        let f = &self.frame;
        let u_centre = (f.uv[0].0 + f.uv[1].0 + f.uv[2].0) / 3.0;
        // `px` is the half width where the triangle lies; along the barb it follows the feather's outline.
        let scale = f.px.reject_from_normalized(f.shaft).length() / width(u_centre, f.blunt);
        BarbPath {
            u0: self.u,
            across0: self.x.abs().min(1.0) * scale * width(self.u, f.blunt),
            du: dir.dot(f.shaft) / f.pt.dot(f.shaft).max(1e-4),
            dx: dir.dot(self.outward()),
            scale,
            blunt: f.blunt,
        }
    }

    /// The half width at this point (m).
    fn half_width_here(&self) -> f32 {
        let f = &self.frame;
        let u_centre = (f.uv[0].0 + f.uv[1].0 + f.uv[2].0) / 3.0;
        f.px.length() * width(self.u, f.blunt) / width(u_centre, f.blunt)
    }

    /// Offset of the tip that draws it towards the middle of its painted clump, so the fray ends in small
    /// points. `end_u` is where the barb crosses the edge.
    fn clump_offset(&self, end_u: f32) -> Vec3 {
        let f = &self.frame;
        let seed = f32::from(f.seed);
        // The phase of the clumps in `fs_mesh`.
        let span = f.barbs * BARB_SPACING * plume_scale(f.half_width);
        let s = end_u - f.half_width / (span * barb_angle(end_u).tan());
        let wobble = BARB_WOBBLE * (5.0 * end_u + 2.1 + seed).sin();
        let p0 = (s * f.barbs + wobble) * CLUMP_PHASE + CLUMP_WOBBLE * (9.0 * end_u + seed).sin();
        // Slits open at whole numbers, so the pull never crosses one.
        let du = (p0.floor() + 0.5 - p0) / (CLUMP_PHASE * f.barbs);
        f.shaft * (f.pt.dot(f.shaft) * 0.7 * du)
    }

    /// The position and flag fields of a root at this point. `end` is where the strand ends in feather
    /// coordinates `(u, |x|)`.
    fn root(&self, end: (f32, f32), jitter: f32) -> Root {
        let cover = self.frame.cover;
        let ax = self.x.abs().min(1.0);
        let mut r = Root::zeroed_root();
        r.pos = self.pos.into();
        // `jitter` scales the linear colour; the stored value is its square root.
        r.col_root = pack_color(self.color * jitter.sqrt(), plume_exposure(self.u, ax, cover));
        r.col_tip = pack_color(Vec3::new(self.u, end.0, plume_exposure(end.0, end.1, cover)), ax);
        r.clump = ((end.1.clamp(0.0, 1.0) * 255.0 + 0.5) as u32) << 24;
        r.flags = merge_bits(self.frame.merge) << 3
            | (u32::from(self.frame.seed) << 8)
            | (pack_oct(self.vane_normal()) << 16);
        r
    }
}

/// [`width_profile`] of an ordinary feather, from a table: the placement asks for it a dozen times per strand.
fn width(t: f32, blunt: bool) -> f32 {
    const STEPS: usize = 512;
    static TABLES: std::sync::LazyLock<[[f32; STEPS + 1]; 2]> = std::sync::LazyLock::new(|| {
        [POINTED, BLUNT].map(|p| std::array::from_fn(|i| width_profile(i as f32 / STEPS as f32, p)))
    });
    let table = &TABLES[usize::from(blunt)];
    let at = t.clamp(0.0, 1.0) * STEPS as f32;
    let i = (at as usize).min(STEPS - 1);
    table[i] + (table[i + 1] - table[i]) * (at - i as f32)
}

/// How far a guard barb at `at` runs beyond the edge (m), for a chance `r` in 0..1.
fn overrun(at: &Sample, r: f32) -> f32 {
    let k = plume_scale(at.frame.half_width);
    ((OVERRUN.0 + (OVERRUN.1 - OVERRUN.0) * r) * k).min(OVERRUN.2 * at.half_width_here())
}

/// How far (m) a barb that runs out along the shaft is followed past the tip.
const PAST_TIP: f32 = 0.006;
/// Farthest a barb is followed towards the vane's edge (m).
const BARB_REACH: f32 = 0.06;

/// A barb's run in feather coordinates.
#[derive(Debug, Clone, Copy)]
struct BarbPath {
    u0: f32,
    /// Distance from the shaft at the start (m).
    across0: f32,
    /// Change of `u`, and of the distance from the shaft (m), per metre of barb.
    du: f32,
    dx: f32,
    /// Largest half width (m), for [`width_profile`].
    scale: f32,
    blunt: bool,
}

impl BarbPath {
    fn width_at(&self, s: f32) -> f32 {
        self.scale * width((self.u0 + s * self.du).min(1.0), self.blunt)
    }

    /// `(u, |x|)` after `s` metres.
    fn at(&self, s: f32) -> (f32, f32) {
        ((self.u0 + s * self.du).clamp(0.0, 1.0), ((self.across0 + s * self.dx) / self.width_at(s)).min(1.0))
    }

    /// Distance to the outline, [`BARB_REACH`] at most (bisection).
    fn edge_distance(&self) -> f32 {
        // Past the tip is outside too: on a blunt tip a barb can run along the shaft and never cross the side.
        let outside =
            |s: f32| self.u0 + (s - PAST_TIP) * self.du >= 1.0 || self.across0 + s * self.dx >= self.width_at(s);
        if !outside(BARB_REACH) {
            return BARB_REACH;
        }
        let (mut lo, mut hi) = (0.0, BARB_REACH);
        for _ in 0..10 {
            let mid = 0.5 * (lo + hi);
            if outside(mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    }
}

/// The feather frame of one top-face triangle of the plumage.
#[derive(Debug, Clone, Copy)]
struct TriFrame {
    /// Change of position per unit of distance along the shaft (root to tip).
    pt: Vec3,
    /// Change of position per unit across the feather (edge `-1` to edge `+1`).
    px: Vec3,
    /// Unit direction of the barbs: outwards from the shaft and towards the tip.
    barb: Vec3,
    /// Unit direction of the midrib, root to tip, which the painted barbs of `fs_mesh` are measured from. `pt`
    /// is not it: away from the midrib it follows the outline.
    shaft: Vec3,
    /// The feather's random seed.
    seed: u8,
    /// Fraction of the feather's length hidden under the row above.
    cover: f32,
    /// Largest half width of the feather (m).
    half_width: f32,
    /// The feather stands free of the body ([`FLAG_FREE`]).
    free: bool,
    /// The tip is blunt, not pointed.
    blunt: bool,
    merge: f32,
    /// Number of barb spacings along the feather, as `fs_mesh` paints them.
    barbs: f32,
    /// Feather coordinates `(u, x)` of the three corners.
    uv: [(f32, f32); 3],
}

impl TriFrame {
    /// The frame of a triangle on a feather's visible outer face, or `None` for skin, undersides and end caps.
    fn of(mesh: &Mesh, tri: &[u32; 3]) -> Option<Self> {
        let [a, b, c] = tri.map(|i| &mesh.vertices[i as usize]);
        if a.attr < 1. || b.attr < 1. || c.attr < 1. {
            return None;
        }
        // Feather coordinates: t along the shaft, x across it.
        let x = |v: &Vertex| (v.color >> 24) as f32 * 2. / 255. - 1.;
        let (dt1, dt2) = (b.attr - a.attr, c.attr - a.attr);
        let (dx1, dx2) = (x(b) - x(a), x(c) - x(a));
        let det = dt1 * dx2 - dt2 * dx1;
        // Positive on the outer face, negative underneath and zero across a cap.
        if det <= 1e-6 {
            return None;
        }
        let e1 = Vec3::from(b.pos) - Vec3::from(a.pos);
        let e2 = Vec3::from(c.pos) - Vec3::from(a.pos);
        let pt = (e1 * dx2 - e2 * dx1) / det;
        let px = (e2 * dt1 - e1 * dt2) / det;
        let t = (a.attr + b.attr + c.attr) / 3. - 1.;
        let side = (x(a) + x(b) + x(c)).signum();
        // Barbs lie closer to the shaft towards the tip.
        let phi = barb_angle(t);
        let barb =
            (pt.normalize_or_zero() * phi.cos() + px.normalize_or_zero() * (side * phi.sin())).normalize_or_zero();
        let midrib = |v: &Vertex| {
            let [x, y, z, _] = v.shaft.to_le_bytes().map(|c| f32::from(c as i8));
            Vec3::new(x, y, z)
        };
        let shaft = (midrib(a) + midrib(b) + midrib(c)).normalize_or(pt.normalize_or_zero());
        let [seed, barbs, cover, half_width] = a.plume.to_le_bytes();
        Some(Self {
            pt,
            px,
            barb,
            shaft,
            free: (a.shaft >> 24) & 1 != 0,
            blunt: (a.shaft >> 25) & 1 != 0,
            merge: ((a.shaft >> 26) & 31) as f32 / 31.,
            seed,
            cover: f32::from(cover) / 255.,
            half_width: f32::from(half_width) / 255. * PLUME_WIDTH_UNIT,
            barbs: f32::from(barbs.max(1)),
            uv: [a, b, c].map(|v| (v.attr - 1., x(v))),
        })
    }
}

/// Generates strand roots on demand, in any order and in parallel.
#[derive(Debug, Clone)]
pub struct CoatGenerator {
    spec: CoatSpec,
    colors: Vec<Vec3>,
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    tris: Vec<[u32; 3]>,
    frames: Vec<TriFrame>,
    /// Cumulative triangle area, unweighted.
    cdf: Vec<f64>,
    /// Cumulative weights of the three placements.
    guard_cdf: Vec<f64>,
    flush_cdf: Vec<f64>,
    plush_cdf: Vec<f64>,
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
    /// Prepares generation on the feather mesh, interpolating its palette at every root.
    #[must_use]
    pub fn plumage(body: &Mesh, spec: CoatSpec, threads: usize) -> Self {
        let positions: Vec<Vec3> = body.vertices.iter().map(|v| Vec3::from(v.pos)).collect();
        let normals: Vec<Vec3> = body.vertices.iter().map(|v| Vec3::from(v.normal)).collect();
        // Strands grow on the outer faces of the feathers only.
        let (tris, frames): (Vec<[u32; 3]>, Vec<TriFrame>) =
            body.indices.as_chunks::<3>().0.iter().filter_map(|t| Some((*t, TriFrame::of(body, t)?))).unzip();
        let mut cdf = Vec::with_capacity(tris.len());
        let mut acc = 0.0f64;
        for t in &tris {
            let (a, b, c) = (positions[t[0] as usize], positions[t[1] as usize], positions[t[2] as usize]);
            acc += f64::from((b - a).cross(c - a).length() * 0.5);
            cdf.push(acc);
        }
        let mut me = Self {
            guard_cdf: Vec::new(),
            flush_cdf: Vec::new(),
            plush_cdf: Vec::new(),
            frames,
            spec,
            colors: body
                .vertices
                .iter()
                .map(|v| {
                    let [r, g, b, _] = v.color.to_le_bytes();
                    Vec3::new(r as f32, g as f32, b as f32) / 255.
                })
                .collect(),
            positions,
            normals,
            tris,
            cdf,
            guides: Vec::new(),
            grid: GuideGrid { cell: 1.0, map: HashMap::new() },
            stride: 1,
        };
        let guard_area = me.weigh();
        let guard = spec.guard_count();
        let gc = u64::from(spec.guide_count());
        me.stride = (guard / gc).max(1);
        let guide_ids = move |j: u64| j * (guard / gc).max(1);
        // Guides are guard strands, so they lie only where guards grow.
        let area = guard_area.max(1e-6) as f32;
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

    /// Fills the three placement tables. Returns the area that grows guard strands.
    fn weigh(&mut self) -> f64 {
        let (mut guard, mut flush, mut plush, mut grown) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for (t, &tri) in self.tris.iter().enumerate() {
            let area = self.cdf[t] - if t == 0 { 0.0 } else { self.cdf[t - 1] };
            let at = self.sample_at(t, tri, [1.0 / 3.0; 3]);
            // Hidden points are at the exposure floor of 0.35: they get next to nothing.
            let open = (plume_exposure(at.u, at.x.abs(), at.frame.cover) - 0.35) / 0.65;
            let weight = area * f64::from(open.max(0.03));
            let mean_overrun = overrun(&at, 1.0 / 3.0);
            let len = at.barb_path(at.guard_barb()).edge_distance() + mean_overrun;
            // Near the tip the remaining barb is short: there the shortest guard runs further out, so that the
            // feather ends in a brush and not in a point.
            let tip = at.u > 0.8 && at.frame.half_width > TIP_HALF_WIDTH && len < GUARD_LEN.1;
            if (GUARD_LEN.0..GUARD_LEN.1).contains(&len) || tip {
                guard += weight;
                grown += area;
            }
            flush += weight;
            if open > PLUSH_OPEN {
                plush += weight;
            }
            self.guard_cdf.push(guard);
            self.flush_cdf.push(flush);
            self.plush_cdf.push(plush);
        }
        grown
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

    /// The point of triangle `t` with barycentric weights `w`.
    fn sample_at(&self, t: usize, tri: [u32; 3], w: [f32; 3]) -> Sample {
        let frame = self.frames[t];
        let mut color = Vec3::ZERO;
        let mut p = Vec3::ZERO;
        let mut n = Vec3::ZERO;
        let (mut fu, mut fx) = (0.0, 0.0);
        for k in 0..3 {
            color += self.colors[tri[k] as usize] * w[k];
            p += self.positions[tri[k] as usize] * w[k];
            n += self.normals[tri[k] as usize] * w[k];
            fu += frame.uv[k].0 * w[k];
            fx += frame.uv[k].1 * w[k];
        }
        Sample { pos: p, n: n.try_normalize().unwrap_or(Vec3::Y), color, u: fu, x: fx, frame }
    }

    /// Stratified point `i` of `count`, distributed by the cumulative weights `cdf`.
    fn sample_surface(&self, cdf: &[f64], rng: &mut Pcg32, i: u64, count: u64) -> Sample {
        let total = cdf.last().copied().unwrap_or(0.0);
        let u = ((i as f64 + f64::from(rng.next_f32())) / count as f64) * total;
        let t = cdf.partition_point(|&c| c < u).min(self.tris.len().saturating_sub(1));
        let (mut r1, mut r2) = (rng.next_f32(), rng.next_f32());
        if r1 + r2 > 1.0 {
            r1 = 1.0 - r1;
            r2 = 1.0 - r2;
        }
        self.sample_at(t, self.tris[t], [1.0 - r1 - r2, r1, r2])
    }

    /// Guard strand `i` without guide assignment: a barb that runs past the vane's edge.
    fn make_guard(&self, i: u64) -> Root {
        let mut rng = Pcg32::for_item(self.spec.seed, POP_GUARD, i);
        let count = self.spec.guard_count();
        let mut at = self.sample_surface(&self.guard_cdf, &mut rng, i, count);
        // The tables weigh whole triangles: where the edge is out of this barb's reach, draw another point of the
        // same stratum, or the strand would end on the vane and fray nothing.
        for _ in 0..3 {
            if at.barb_path(at.guard_barb()).edge_distance() < GUARD_LEN.1 {
                break;
            }
            at = self.sample_surface(&self.guard_cdf, &mut rng, i, count);
        }
        let barb = at.guard_barb();
        // The barb lies in the face, so it is not projected onto the smoothed normal: that would swing it
        // round wherever the two differ, as they do near the edges. The lift along the normal is small.
        let dir = (barb + at.n * 0.06).normalize();
        let path = at.barb_path(barb);
        let edge = path.edge_distance();
        let r2 = rng.next_f32().powi(2);
        let len = (edge + overrun(&at, r2)).clamp(GUARD_LEN.0, GUARD_LEN.1);
        let bend = rng.range(0.04, 0.12);
        let jitter = rng.range(0.94, 1.06);
        // Its colour is the feather's as far as the edge.
        let end = path.at(edge.min(len));
        let mut r = at.root((end.0, end.1), jitter);
        r.dir = dir.into();
        r.len = len;
        r.bend = bend;
        r.seed = rng.next_u32();
        r.guide_w = 1.;
        r.clump |= pack_clump(at.clump_offset(end.0));
        if at.frame.free {
            r.flags |= FLAG_FREE;
        }
        r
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
            let feather = (r.flags >> 8) & 0xff;
            self.assign_guides(&mut r, Some(feather));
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

    /// Underfur strand `j`: a barb lying on the vane or, [`PLUSH_OF`] times, a plush strand standing off it.
    #[must_use]
    pub fn under_root(&self, j: u64) -> Root {
        let mut rng = Pcg32::for_item(self.spec.seed, POP_UNDER, j);
        let count = self.spec.under_count().max(1);
        let (share, of) = PLUSH_OF;
        let grows = self.plush_cdf.last().is_some_and(|&w| w > 0.0);
        let blocks = if grows { count / of } else { 0 };
        let (block, k) = (j / of, j % of);
        if block < blocks && k < share {
            return self.plush_root(&mut rng, block * share + k, blocks * share);
        }
        let i = j - (block * share + if block < blocks { share } else { 0 }).min(blocks * share);
        let at = self.sample_surface(&self.flush_cdf, &mut rng, i, count - blocks * share);
        let barb = at.painted_barb();
        let path = at.barb_path(barb);
        let len = path.edge_distance().clamp(FLUSH_LEN.0, FLUSH_LEN.1);
        let mut r = at.root(path.at(len), rng.range(0.94, 1.06));
        self.assign_guides(&mut r, Some(u32::from(at.frame.seed)));
        r.len = len;
        // The vertex shader lifts it a little off the vane.
        r.dir = barb.into();
        r.bend = 0.02;
        r.seed = rng.next_u32();
        r.flags |= FLAG_UNDERFUR;
        r
    }

    /// Plush strand `i` of `count`: it sweeps along the feather, stands off it and leans into its tuft.
    fn plush_root(&self, rng: &mut Pcg32, i: u64, count: u64) -> Root {
        let at = self.sample_surface(&self.plush_cdf, rng, i, count);
        // 0 on feathers that read by themselves, 1 on merged ones.
        let soft = ((at.frame.merge - 0.40) / 0.15).clamp(0.0, 1.0);
        let full = (1.15 * at.frame.half_width + 0.008) * (PLUSH_LOOSE + (1.0 - PLUSH_LOOSE) * soft);
        let lock = tuft(at.pos);
        let wisp = if rng.next_u32().is_multiple_of(WISP_OF) { WISP_LEN } else { 1.0 };
        // Only merged feathers break into unlike locks: the others keep their shape.
        let own_len = 1.0 + (lock.len - 1.0) * (0.3 + 0.7 * soft);
        let len = (full * own_len * wisp * rng.range(0.8, 1.1)).clamp(PLUSH_LEN.0, PLUSH_LEN.1);
        let lift = (PLUSH_LIFT[0] + (PLUSH_LIFT[1] - PLUSH_LIFT[0]) * soft) * lock.lift * rng.range(0.8, 1.2);
        let spread = at.outward() * (0.30 * at.x.abs() + rng.range(-0.18, 0.18));
        let dir = (at.frame.shaft + spread + at.n * lift).normalize_or(at.n);
        let end_u = (at.u + 0.35).min(1.0);
        let mut r = at.root((end_u, at.x.abs().min(1.0)), rng.range(0.86, 1.14));
        self.assign_guides(&mut r, Some(u32::from(at.frame.seed)));
        let to_tuft = (lock.centre - at.pos).reject_from_normalized(at.n);
        r.clump |= pack_clump(to_tuft * (TUFT_PULL * (len / TUFT_CELL).min(1.0)));
        r.dir = dir.into();
        r.len = len;
        r.bend = rng.range(0.10, 0.22);
        r.seed = rng.next_u32();
        r.flags |= FLAG_UNDERFUR | FLAG_DOWN;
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

/// How much of the room a point of a feather sees under the row in front of it: 1 open, 0.35 hidden. `u` runs
/// from root to tip, `ax` from shaft (0) to edge (1), `cover` is the hidden fraction. CPU twin of
/// `plume_exposure` in `common.wgsl`.
#[must_use]
pub fn plume_exposure(u: f32, ax: f32, cover: f32) -> f32 {
    fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
        let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }
    if cover <= 0.004 {
        return 1.0;
    }
    let line = cover - 0.22 * (1.0 - ax);
    let contact = smoothstep(-0.02, 0.05, u - line);
    let ambient = smoothstep(-0.15, 0.30, u - line);
    0.35 + (1.0 - 0.35) * (contact * 0.45 + ambient * 0.55)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fs_mesh` reads the merge value back out of a vertex's vane byte, and the strands out of a root's flags.
    #[test]
    fn packed_merge_reads_back_as_the_shaders_decode_it() {
        let surface = include_str!("../../shaders/surface.wgsl");
        assert!(surface.contains("o.merge = floor(round(in.shaft.w * 127.0) * 0.25) / 31.0;"));
        let strands = include_str!("../../shaders/strands.wgsl");
        assert!(strands.contains("f32((r.flags >> 3u) & 31u) / 31.0;"));
        for free in [false, true] {
            for blunt in [false, true] {
                for step in 0..=20 {
                    let merge = step as f32 / 20.0;
                    let word = pack_vane(free, blunt, merge);
                    assert_eq!(word & 0x00ff_ffff, 0, "only the fourth byte");
                    // `Snorm8x4`, then the shader's decode.
                    let byte = (word >> 24) as u8 as i8;
                    let w = (f32::from(byte) / 127.0).max(-1.0);
                    let read = ((w * 127.0).round() * 0.25).floor() / 31.0;
                    assert!((read - merge).abs() <= 0.5 / 31.0 + 1e-6, "{merge} read as {read}");
                    assert!(byte >= 0, "the top bit stays clear");
                    assert_eq!((byte & 1 != 0, byte & 2 != 0), (free, blunt));
                }
            }
        }
    }

    #[test]
    fn plume_exposure_matches_the_shader() {
        let wgsl = include_str!("../../shaders/common.wgsl");
        let body = &wgsl[wgsl.find("fn plume_exposure(").expect("in the shader")..];
        let body = &body[..body.find("\n}").expect("end of the function")];
        // Every statement of the body, comments and indentation removed: signs count too.
        let code: Vec<&str> = body.lines().skip(1).map(|l| l.split("//").next().unwrap_or_default().trim()).collect();
        assert_eq!(
            code,
            [
                "if (cover <= 0.004) { return 1.0; }",
                "let line = cover - 0.22 * (1.0 - ax);",
                "let contact = smoothstep(-0.02, 0.05, u - line);",
                "let ambient = smoothstep(-0.15, 0.30, u - line);",
                "return mix(0.35, 1.0, contact * 0.45 + ambient * 0.55);",
            ]
        );
        assert_eq!(plume_exposure(0.0, 0.0, 0.0), 1.0);
        assert!((plume_exposure(0.0, 1.0, 0.6) - 0.35).abs() < 1e-6);
        assert!((plume_exposure(1.0, 0.5, 0.5) - 1.0).abs() < 1e-6);
    }
}
