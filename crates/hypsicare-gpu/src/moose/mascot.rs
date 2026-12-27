//! Hypsi in profile. Control points use the logo's 512-pixel coordinate system,
//! with a third coordinate for depth and two radii for each elliptical section.
//! Radii, feather lengths and lifts are in units of [`RADIUS`] in every direction.
//!
//! Every feather is a closed, thin lens: its top and underside share the two edges and both ends are capped.
use super::coat::{BARB_SPACING, PLUME_WIDTH_UNIT, pack_vane, plume_scale};
use super::mesh::{Mesh, MeshQuality, MooseMeshes, Vertex, pack_color};
use super::rng::{MASTER_SEED, Pcg32, splitmix64};
use glam::{Vec3, vec3};
use std::f32::consts::{FRAC_PI_2, PI, TAU};

type Section = [f32; 5];

/// Metres per logo unit along x, y (down in the logo) and depth.
const SCALE: Vec3 = vec3(0.0083, -0.0063, 0.0075);
/// Metres per unit of radius, feather length and lift, in every direction.
const RADIUS: f32 = 0.0063;

/// Conservative inner capsules along the torso, neck and tail, as the fur simulation collides with them:
/// `(start xyz + radius, end xyz + unused)`.
pub(super) const SPINE_CAPSULES: [([f32; 4], [f32; 4]); 3] = [
    ([0.42, 1.20, 0., 0.20], [0.95, 1.52, 0., 0.]),
    ([1.05, 1.62, 0., 0.085], [1.05, 2.18, 0., 0.]),
    ([-0.02, 1.03, 0., 0.045], [-1.15, 0.665, 0., 0.]),
];

/// The animal as capsules for the floor's contact shadow, in the body frame: `(a.xyz, radius)`,
/// `(b.xyz, strength)`. Near foot, far foot, torso, tail.
pub(super) const FLOOR_OCCLUDERS: [([f32; 4], [f32; 4]); 4] = [
    ([-0.04, 0.06, 0.195, 0.08], [0.30, 0.05, 0.195, 1.0]),
    ([0.88, 0.06, -0.195, 0.08], [1.22, 0.05, -0.195, 1.0]),
    ([0.35, 1.15, 0.0, 0.30], [0.95, 1.50, 0.0, 0.6]),
    ([-0.35, 0.90, 0.0, 0.14], [-1.6, 0.54, 0.0, 0.6]),
];

/// The crest, its shaft line, and the shoulder patches.
const HONEY: u32 = 0xc0861e;
const HONEY_RIB: u32 = 0xdcb258;
const GOLD: u32 = 0xc89a30;
/// Limb cores and the skin under the back.
const SKIN: u32 = 0x0a5a4c;
const NECK_CREAM: u32 = 0xd8c79c;
const CHIN_CREAM: u32 = 0xfff1d0;
const BELLY_SHADE: u32 = 0xdcb674;
const BELLY_LIME: u32 = 0x76904a;
const BEAK: u32 = 0x8d7f70;
/// `attr` of horn, for the satin gloss in `surface.wgsl`: below the feathers' 1 and more.
const HORN: f32 = 0.25;
/// The scaled skin of shanks, toes and fingers: a little of the same.
const SCALED: f32 = 0.15;
/// Part ids in byte 0 of a solid's `plume`, for `surface.wgsl`; 0 is plain.
const CLAW: u32 = 1;
const SKIN_SCALES: u32 = 2;
const BILL: u32 = 3;
const SCUTE: u32 = 4;
/// Claw horn from root to tip, on the feet and on the darker hands.
const FOOT_HORN: (u32, u32) = (0x8a7763, 0x3a312b);
const HAND_HORN: (u32, u32) = (0x7a6a5a, 0x2e2723);
/// The eyeball's centre in logo coordinates (at `z > 0`) and its radius.
const EYE: Vec3 = vec3(392.6, 77.2, 9.9);
const EYE_RADIUS: f32 = 8.4;
/// The light green that the tips of the scapulars, wing, tail and fan run towards, so that the layers separate.
const TIP_LIGHT: u32 = 0x56a86c;
/// The cheek patch and the crown.
const CHEEK: u32 = 0x60b252;
const CROWN: u32 = 0x127262;

/// Green feathers by the angle from the back.
const GREEN: &[(f32, u32)] =
    &[(0., 0x2b7e59), (0.5, 0x1b6e4e), (1.1, 0x0f6855), (1.7, 0x0a6256), (2.2, 0x07564d), (3.2, 0x0d6c5a)];
/// Cream feathers by the angle from the back.
const CREAM: &[(f32, u32)] = &[(0., 0xffdfa1), (2.0, 0xf3dca6), (2.5, 0xffefc6), (3.2, 0xfff1d0)];
/// The neck, from the nape over a lime side to the cream throat.
const NECK_SIDES: &[(f32, u32)] = &[
    (0., 0x226c51),
    (0.5, 0x196249),
    (1.1, 0x0c5849),
    (1.35, 0x145c43),
    (1.65, 0x357548),
    (1.9, 0x98a86a),
    (2.15, 0xf3dca6),
    (3.2, 0xfff1d0),
];
/// Limb feathers by `1 - cos` of the angle from the outer face.
const LIMB: &[(f32, u32)] = &[(0., 0x176b52), (0.8, 0x0f5f4d), (2., 0x0a5b4e)];

// Random streams, one per tract. Left and right limbs add 0 or 1.
const T_NECK: u64 = 0x10;
const T_TORSO: u64 = 0x1b;
const T_SCAPULAR: u64 = 0x12;
const T_GOLD: u64 = 0x14;
const T_HEAD: u64 = 0x20;
const T_CHIN: u64 = 0x21;
const T_EYE: u64 = 0x23;
const T_BROW: u64 = 0x24;
const T_THIGH: u64 = 0x30;
const T_ARM: u64 = 0x32;
const T_TAIL: u64 = 0x40;
const T_FAN: u64 = 0x41;
const T_WING: u64 = 0x42;
const T_CREST: u64 = 0x50;
const T_SCUTE: u64 = 0x60;
const NOTCH_STREAM: u64 = 0x70;
// Short rows that close the gaps the main tracts leave. Left and right limbs add 0 or 1.
const T_HIP: u64 = 0x82;
const T_CUFF: u64 = 0x84;
const T_SHOULDER: u64 = 0x86;
const T_ELBOW: u64 = 0x88;
const T_CREASE: u64 = 0x90;
const T_DRAPE: u64 = 0x92;

fn rgb(c: u32) -> Vec3 {
    vec3((c >> 16) as f32, ((c >> 8) & 255) as f32, (c & 255) as f32) / 255.
}

/// Piecewise linear interpolation over `(x, value)` stops, held flat outside them.
fn lerp_stops<T: Copy>(x: f32, stops: &[(f32, T)], mix: impl Fn(T, T, f32) -> T) -> T {
    let i = stops.iter().position(|s| x < s.0).unwrap_or(stops.len());
    if i == 0 {
        return stops[0].1;
    }
    if i == stops.len() {
        return stops[i - 1].1;
    }
    let ((a, p), (b, q)) = (stops[i - 1], stops[i]);
    mix(p, q, (x - a) / (b - a))
}

fn ramp(x: f32, stops: &[(f32, u32)]) -> Vec3 {
    let mut colours = [(0., Vec3::ZERO); 8];
    for (c, s) in colours.iter_mut().zip(stops) {
        *c = (s.0, rgb(s.1));
    }
    lerp_stops(x, &colours[..stops.len()], |a, b, t| a.lerp(b, t))
}

fn curve(x: f32, stops: &[(f32, f32)]) -> f32 {
    lerp_stops(x, stops, |a, b, t| a + (b - a) * t)
}

fn linspace(a: f32, b: f32, n: usize) -> impl Iterator<Item = f32> {
    (0..n).map(move |i| a + (b - a) * i as f32 / (n - 1) as f32)
}

fn world(p: Vec3) -> Vec3 {
    (p - vec3(244., 452., 0.)) * vec3(0.0083, -0.0063, 0.0075)
}

fn section(path: &[Section], u: f32) -> Section {
    let last = path.len() - 1;
    let u = u.clamp(0., last as f32);
    let i = (u as usize).min(last - 1);
    let t = u - i as f32;
    let [a, b, c, d] = [i.saturating_sub(1), i, i + 1, (i + 2).min(last)].map(|j| path[j]);
    std::array::from_fn(|k| {
        let (p, q, r, s) = (a[k], b[k], c[k], d[k]);
        q + 0.5 * t * ((r - p) + t * ((2. * p - 5. * q + 4. * r - s) + t * (3. * (q - r) + s - p)))
    })
}

/// The cross-section of a path at one `u`, with a frame that is perpendicular in world space.
#[derive(Clone, Copy)]
struct Ring {
    /// Centre in logo coordinates.
    centre: Vec3,
    /// World unit vector towards the back (`v = 0`).
    lateral: Vec3,
    w: f32,
    h: f32,
}

impl Ring {
    fn new(path: &[Section], u: f32) -> Self {
        let [x, y, z, w, h] = section(path, u);
        let [a, b] = [u - 0.01, u + 0.01].map(|t| section(path, t));
        let t = vec3((b[0] - a[0]) * SCALE.x, (b[1] - a[1]) * SCALE.y, 0.);
        Self { centre: vec3(x, y, z), lateral: vec3(t.y, -t.x, 0.).normalize_or_zero(), w, h }
    }

    /// World offset from the centre, in units of [`RADIUS`].
    fn offset(&self, v: f32, lift: f32) -> Vec3 {
        let (s, c) = v.sin_cos();
        self.lateral * ((self.w.max(0.03) + lift) * c) + Vec3::Z * ((self.h.max(0.03) + lift) * s)
    }

    fn point(&self, v: f32, lift: f32) -> Vec3 {
        world(self.centre) + self.offset(v, lift) * RADIUS
    }
}

/// [`Ring::point`] in logo coordinates. `v = 0` is the back, `v = PI` the front or underside.
#[cfg(test)]
fn skin(path: &[Section], u: f32, v: f32, lift: f32) -> Vec3 {
    let ring = Ring::new(path, u);
    ring.centre + ring.offset(v, lift) * RADIUS / SCALE
}

/// World distance along the path's centre line between two `u`, in units of [`RADIUS`].
fn along(path: &[Section], a: f32, b: f32) -> f32 {
    let at = |i: usize| {
        let [x, y, z, ..] = section(path, a + (b - a) * i as f32 / 8.);
        world(vec3(x, y, z))
    };
    (0..8).map(|i| at(i).distance(at(i + 1))).sum::<f32>() / RADIUS
}

fn vertex(pos: Vec3, colour: Vec3, normal: Vec3) -> Vertex {
    Vertex {
        pos: pos.to_array(),
        normal: normal.to_array(),
        color: pack_color(colour, 1.),
        attr: 0.,
        shaft: 0,
        plume: 0,
    }
}

/// Appends quads between consecutive rings of `sides` vertices.
fn stitch(m: &mut Mesh, base: usize, quads: usize, rings: usize, sides: usize) {
    for i in 0..quads {
        for j in 0..sides {
            let a = base + i * sides + j;
            let b = base + i * sides + (j + 1) % sides;
            let c = base + (i + 1) % rings * sides + j;
            let d = base + (i + 1) % rings * sides + (j + 1) % sides;
            m.indices.extend([a, c, b, b, c, d].map(|v| v as u32));
        }
    }
}

// Periodic rings. Use neighboring samples for normals so bent and tapering
// surfaces shade correctly even when the radii change faster than the spine.
// `closed` joins the last ring to the first.
fn surface(m: &mut Mesh, sides: usize, closed: bool, points: &[(Vec3, Vec3)]) {
    let base = m.vertices.len();
    let rings = points.len() / sides;
    for i in 0..rings {
        let (before, after) = if closed {
            ((i + rings - 1) % rings, (i + 1) % rings)
        } else {
            (i.saturating_sub(1), (i + 1).min(rings - 1))
        };
        for j in 0..sides {
            let du = points[after * sides + j].0 - points[before * sides + j].0;
            let dv = points[i * sides + (j + 1) % sides].0 - points[i * sides + (j + sides - 1) % sides].0;
            let (p, c) = points[i * sides + j];
            m.vertices.push(vertex(p, c, du.cross(dv).try_normalize().unwrap_or(Vec3::Y)));
        }
    }
    stitch(m, base, if closed { rings } else { rings - 1 }, rings, sides);
}

/// A tube along `path` with `rows` rings per control span. `paint` takes `u` and `cos v`.
fn loft(m: &mut Mesh, path: &[Section], rows: usize, sides: usize, paint: impl Fn(f32, f32) -> Vec3) {
    warped_loft(m, path, rows, sides, |p| p, paint);
}

/// [`loft`] with every point moved by `warp` before the normals are taken.
fn warped_loft(
    m: &mut Mesh,
    path: &[Section],
    rows: usize,
    sides: usize,
    warp: impl Fn(Vec3) -> Vec3,
    paint: impl Fn(f32, f32) -> Vec3,
) {
    let n = (path.len() - 1) * rows;
    let mut points = Vec::with_capacity((n + 1) * sides);
    for i in 0..=n {
        let u = i as f32 / rows as f32;
        let ring = Ring::new(path, u);
        for j in 0..sides {
            let v = TAU * j as f32 / sides as f32;
            points.push((warp(ring.point(v, 0.)), paint(u, v.cos())));
        }
    }
    surface(m, sides, false, &points);
}

fn tube(m: &mut Mesh, path: &[Section], rows: usize, sides: usize, c: u32) {
    loft(m, path, rows, sides, |_, _| rgb(c));
}

/// Sets `attr` of the vertices from `from` on.
fn mark(m: &mut Mesh, from: usize, attr: f32) {
    for v in &mut m.vertices[from..] {
        v.attr = attr;
    }
}

/// World unit tangent of a path's centre line.
fn tangent(path: &[Section], u: f32) -> Vec3 {
    let [a, b] = [u - 0.01, u + 0.01].map(|t| {
        let [x, y, z, ..] = section(path, t);
        world(vec3(x, y, z))
    });
    (b - a).normalize_or_zero()
}

/// The data contract of a solid part with `surface.wgsl`: its id, how far it is from the root (0) to the tip (1),
/// and the direction of its centre line.
fn tag(v: &mut Vertex, part: u32, t: f32, along: Vec3) {
    v.plume = part;
    v.color = (v.color & 0x00ff_ffff) | (((t.clamp(0., 1.) * 255.).round() as u32) << 24);
    v.shaft = snorm8x4(along);
}

/// [`tag`]s the vertices of a [`loft`] that began at `from`.
fn tag_loft(m: &mut Mesh, from: usize, path: &[Section], rows: usize, sides: usize, part: u32) {
    for (i, v) in m.vertices[from..].iter_mut().enumerate() {
        let u = (i / sides) as f32 / rows as f32;
        tag(v, part, u / (path.len() - 1) as f32, tangent(path, u));
    }
}

/// A [`loft`] of scaled skin.
fn skin_loft(m: &mut Mesh, path: &[Section], rows: usize, sides: usize) {
    let from = m.vertices.len();
    loft(m, path, rows, sides, scales);
    mark(m, from, SCALED);
    tag_loft(m, from, path, rows, sides, SKIN_SCALES);
}

/// A claw: horn darkening to the tip, with a cuticle round its base where it leaves the digit at `u = emerge`.
fn claw(m: &mut Mesh, path: &[Section], (root, tip): (u32, u32), emerge: f32) {
    let (rows, sides) = (8, 16);
    let from = m.vertices.len();
    let last = (path.len() - 1) as f32;
    loft(m, path, rows, sides, |u, _| rgb(root).lerp(rgb(tip), (u / last - 0.2) / 0.7));
    mark(m, from, HORN);
    tag_loft(m, from, path, rows, sides, CLAW);
    cuticle(m, path, emerge);
}

/// A low rounded collar of skin round a claw's base, heavier on the outside of the curve, so that the horn visibly
/// grows out of it.
fn cuticle(m: &mut Mesh, path: &[Section], u: f32) {
    const AROUND: usize = 24;
    const PROFILE: usize = 10;
    let ring = Ring::new(path, u);
    let along = tangent(path, u);
    let turn = tangent(path, 1.).cross(tangent(path, path.len() as f32 - 1.3)).z;
    let dorsal = if turn < 0. { PI } else { 0. };
    let from = m.vertices.len();
    let mut points = Vec::with_capacity(AROUND * PROFILE);
    for i in 0..AROUND {
        let v = TAU * i as f32 / AROUND as f32;
        let offset = ring.offset(v, 0.);
        let out = offset.normalize_or_zero();
        let heavy = 1. + 0.5 * (v - dorsal).cos().max(0.);
        for j in 0..PROFILE {
            let (sin, cos) = (TAU * j as f32 / PROFILE as f32).sin_cos();
            // The skirt towards the digit is the longer, so that no horn shows between the two.
            let skirt = if sin > 0. { 2.2 } else { 1.1 };
            let p = offset + out * (heavy * (0.3 * cos - 0.02)) - along * (skirt * heavy * sin);
            points.push((world(ring.centre) + p * RADIUS, rgb(0x8f7f60)));
        }
    }
    surface(m, PROFILE, true, &points);
    mark(m, from, SCALED);
    for v in &mut m.vertices[from..] {
        tag(v, SKIN_SCALES, 0., along);
    }
}

/// Two axes perpendicular to `axis`.
fn frame(axis: Vec3) -> (Vec3, Vec3) {
    let e1 = Vec3::Y.cross(axis).normalize();
    (e1, axis.cross(e1))
}

/// A sphere of radius `r` at logo position `c`. `paint` takes the angle from `axis`.
fn ball(m: &mut Mesh, c: Vec3, r: f32, detail: usize, axis: Vec3, paint: impl Fn(f32) -> Vec3) {
    let axis = axis.normalize();
    let (e1, e2) = frame(axis);
    let mut points = Vec::with_capacity((detail + 1) * detail);
    for i in 0..=detail {
        let u = (PI - 0.002) * (i as f32 / detail as f32 - 0.5);
        for j in 0..detail {
            let v = -TAU * j as f32 / detail as f32;
            let n = (e1 * v.cos() + e2 * v.sin()) * u.cos() + axis * u.sin();
            points.push((world(c) + n * r * RADIUS, paint(FRAC_PI_2 - u)));
        }
    }
    surface(m, detail, false, &points);
}

/// The eyeball's world centre and gaze axis on side `s`.
fn eye_frame(s: f32) -> (Vec3, Vec3) {
    (world(EYE * vec3(1., 1., s)), vec3(0.30, 0.10, s).normalize())
}

/// Where `p` lies from the eyeball on its side: the angle from the gaze axis, and the distance in eyeball radii.
fn from_eye(p: Vec3) -> (f32, f32) {
    let (centre, axis) = eye_frame(1f32.copysign(p.z));
    let d = p - centre;
    (d.normalize_or_zero().dot(axis).clamp(-1., 1.).acos(), d.length() / (EYE_RADIUS * RADIUS))
}

/// Hollows the skull's skin into a socket: round each eye it may reach no farther than just under the lid.
fn socket(p: Vec3) -> Vec3 {
    let (centre, _) = eye_frame(1f32.copysign(p.z));
    let (angle, distance) = from_eye(p);
    let most = curve(angle, &[(0.95, 0.93), (1.08, 0.99), (1.2, 1.08), (1.32, 1.3), (1.45, 1.8)]);
    // Only near the eye: the beak and the far side of the head lie at these angles too.
    if distance <= most || distance > 1.8 { p } else { centre + (p - centre) * (most / distance) }
}

/// An eyelid: a closed shell concentric with the eyeball, so that no gap can open between them. It has a soft
/// almond opening, a rounded rim, a crease and a second fold that is heavier above, and it ends under the skin.
fn lid(m: &mut Mesh, s: f32) {
    const AROUND: usize = 64;
    /// Across the outer face from the margin out: `(fraction of the way to the outer edge, radius)`; radii are in
    /// eyeball radii. The entry at 1.12 is the second fold.
    const OUTER: [(f32, f32); 11] = [
        (0., 1.02),
        (0.05, 1.08),
        (0.12, 1.105),
        (0.20, 1.09),
        (0.28, 1.05),
        (0.36, 1.045),
        (0.46, 1.09),
        (0.57, 1.12),
        (0.70, 1.10),
        (0.84, 1.03),
        (1., 0.95),
    ];
    /// The inner face, inside the ball.
    const INNER: [(f32, f32); 5] = [(0., 0.97), (0.25, 0.95), (0.5, 0.94), (0.75, 0.93), (1., 0.92)];
    const SIDES: usize = OUTER.len() + INNER.len();
    let (centre, axis) = eye_frame(s);
    let up = (Vec3::Y - axis * axis.y).normalize();
    let fore = (Vec3::X - axis * axis.x - up * up.x).normalize();
    let mut points = Vec::with_capacity(AROUND * SIDES);
    for i in 0..AROUND {
        // Mirrored on the far side, so that both shells face outwards.
        let (sin, cos) = (s * TAU * i as f32 / AROUND as f32).sin_cos();
        let radial = fore * cos + up * sin;
        // 0.98 at the pointed corners, 0.80 at the top (the lid rests on the iris), 0.92 at the bottom.
        let x = sin.abs();
        let open = x * x * (3. - 2. * x) * 0.4 + x * (2. - x) * 0.6;
        let inner = 0.98 - open * if sin > 0. { 0.18 } else { 0.06 };
        // The upper lid is the heavier.
        let weight = 1. + 0.5 * sin;
        // Outer face from the edge in to the margin, then back underneath.
        for &(k, r) in OUTER.iter().rev().chain(&INNER) {
            let th = inner + (1.45 - inner) * k;
            let r = if r > 1.045 && k > 0.4 { 1.06 + (r - 1.06) * weight } else { r };
            let colour = ramp(k, &[(0.05, 0x173c3c), (0.45, 0x235a52), (1., 0x2f6b4c)]);
            let dir = axis * th.cos() + radial * th.sin();
            points.push((centre + dir * (r * EYE_RADIUS * RADIUS), colour));
        }
    }
    surface(m, SIDES, true, &points);
}

// ---- feathers ----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Class {
    S,
    M,
    L,
}

/// `(rows, top columns, bottom columns)` of a feather.
fn lens_lod(detail: MeshQuality, class: Class) -> (usize, usize, usize) {
    let [s, m, l] = match detail {
        MeshQuality::Low => [(4, 4, 1), (8, 6, 2), (14, 8, 2)],
        MeshQuality::Medium => [(6, 4, 2), (12, 8, 2), (20, 10, 2)],
        MeshQuality::High => [(8, 4, 2), (14, 8, 2), (28, 14, 4)],
        MeshQuality::Ultra => [(8, 4, 2), (14, 8, 2), (40, 18, 4)],
    };
    match class {
        Class::S => s,
        Class::M => m,
        Class::L => l,
    }
}

/// The exponent of [`width_profile`] of a contour feather that melts into its neighbours: a blunt, round tip.
pub(super) const BLUNT: f32 = 0.6;
/// ... and of one that is read by itself (scapulars, tail, wing). Barb strands are laid with one of these two; the
/// crest, which is solid and grows none, has its own.
pub(super) const POINTED: f32 = 1.0;

/// Position along the shaft of row `i`: closer together at the tip, where the outline turns.
fn row_t(i: usize, rows: usize) -> f32 {
    1. - (1. - i as f32 / rows as f32).powf(1.4)
}

/// Half width of a feather at `t` along its shaft, as a fraction of its largest: calamus, widest at 0.42, then
/// an ogive tip. `point` is the exponent of the taper.
pub(super) fn width_profile(t: f32, point: f32) -> f32 {
    let a = (FRAC_PI_2 * (t / 0.42).min(1.)).sin().max(0.).powf(0.7);
    let q = ((t - 0.42) / 0.58).clamp(0., 1.);
    (a * (1. - q.powf(1.9)).max(0.).powf(point)).max(0.012)
}

/// What a feather is, apart from where it lies.
#[derive(Clone, Copy)]
struct Plume {
    class: Class,
    colour: Vec3,
    length: f32,
    /// Half width.
    width: f32,
    /// Exponent of the taper to the tip: larger is more pointed.
    point: f32,
    /// Fraction of the length hidden under the row nearer the head.
    cover: f32,
    /// Tract and index, for the random choices that are not placement.
    key: u64,
    /// 1: melts into its neighbours; 0: reads by itself.
    merge: f32,
    /// A scale: no barbs, no splits.
    scute: bool,
    /// A quill standing free of the body, which is seen from both sides.
    free: bool,
    /// The webs may be split.
    notched: bool,
    /// Colour of the midrib, where it differs from the vane's.
    rib: Option<Vec3>,
    /// How far the colour runs towards [`TIP_LIGHT`] over the outer half.
    tip: f32,
}

impl Plume {
    fn new(class: Class, colour: Vec3, length: f32, width: f32, tract: u64, index: usize) -> Self {
        let key = (tract << 20) | index as u64;
        let (point, merge, cover) = (POINTED, 0.15, 0.);
        let (scute, free, notched, rib, tip) = (false, false, true, None, 0.);
        Self { class, colour, length, width, point, merge, cover, key, scute, free, notched, rib, tip }
    }

    fn covered(self, pitch: f32) -> Self {
        Self { cover: (1. - pitch / self.length).clamp(0., 0.65), ..self }
    }

    fn merged(self, merge: f32) -> Self {
        Self { merge, point: if merge > 0.5 { BLUNT } else { POINTED }, ..self }
    }

    fn half_width(&self, t: f32) -> f32 {
        self.width * width_profile(t, self.point)
    }

    /// Rows at which each web (`-X`, `+X`) is split. Chosen along the shaft, so every quality agrees.
    fn splits(&self, rows: usize) -> [[usize; 2]; 2] {
        // Row 0 is never split, so it marks an unused slot.
        let mut webs = [[0; 2]; 2];
        if self.scute || !self.notched || rows < 12 {
            return webs;
        }
        let mut rng = Pcg32::for_item(MASTER_SEED, NOTCH_STREAM, self.key);
        for web in &mut webs {
            let count = rng.next_u32() % 3;
            for (i, row) in web.iter_mut().enumerate() {
                let t = rng.range(0.35, 0.85);
                if (i as u32) < count {
                    *row = (t * rows as f32).round() as usize;
                }
            }
            web.sort_unstable();
        }
        if webs[0] == webs[1] && webs[0][1] != 0 {
            let row = &mut webs[1][1];
            *row = if *row * 2 > rows { *row - 1 } else { *row + 1 };
        }
        webs
    }
}

fn snorm8x4(v: Vec3) -> u32 {
    let q = |x: f32| u32::from((x.clamp(-1., 1.) * 127.).round() as i8 as u8);
    q(v.x) | (q(v.y) << 8) | (q(v.z) << 16)
}

/// Unit normals of a lens, `n` vertices to a row. They come from the top face alone, one-sided at its edges and
/// ends, and the underside copies the one at the same `x`: averaging round the edge makes feathers look like puffed
/// plastic.
fn top_normals(points: &[Vec3], n: usize, top: usize) -> Vec<Vec3> {
    let rows = points.len() / n - 1;
    let bottom = n - top;
    let mut normals = vec![Vec3::Y; points.len()];
    for i in 0..=rows {
        for j in 0..=top {
            let du = points[(i + 1).min(rows) * n + j] - points[i.saturating_sub(1) * n + j];
            let dv = points[i * n + (j + 1).min(top)] - points[i * n + j.saturating_sub(1)];
            let fallback = if i > 0 { normals[(i - 1) * n + j] } else { Vec3::Y };
            normals[i * n + j] = du.cross(dv).try_normalize().unwrap_or(fallback);
        }
        for j in top + 1..n {
            // The column of the top face, usually whole, that lies over this one.
            let x = (PI * (j - top) as f32 / bottom as f32).cos();
            let k = (-x).clamp(-1., 1.).acos() / PI * top as f32;
            let a = (k as usize).min(top - 1);
            let (p, q) = (normals[i * n + a], normals[i * n + a + 1]);
            normals[i * n + j] = p.lerp(q, k - a as f32).try_normalize().unwrap_or(p);
        }
    }
    normals
}

/// Whether a lens is inside out, or some triangle of it disagrees with a normal at one of its corners.
fn folded(points: &[Vec3], normals: &[Vec3], triangles: &[usize], n: usize, top: usize) -> bool {
    // The normals come from the same surface, so a lens that is inverted as a whole agrees with them everywhere.
    // Only its signed volume shows that.
    let volume: f32 = triangles
        .as_chunks::<3>()
        .0
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| (points[i] - points[0]) / RADIUS);
            a.cross(b).dot(c)
        })
        .sum();
    volume <= 0.
        || triangles.as_chunks::<3>().0.iter().any(|t| {
            let [a, b, c] = t.map(|i| points[i]);
            let face = (b - a).cross(c - a);
            // Underneath when a corner is below the edges, or the whole triangle spans the underside's columns.
            let under = t.iter().any(|&i| i % n > top) || t.iter().all(|&i| matches!(i % n, 0) || i % n == top);
            let side = if under { -1. } else { 1. };
            face.length() > 1e-10 && t.iter().any(|&i| face.dot(normals[i]) * side <= 0.)
        })
}

/// Appends one closed lens. `row(i, t)` prepares row `i` and returns its point at `(x, z, half width)`, where
/// `x` runs across the feather and `z` is positive on the outer face.
fn lens<P: Fn(f32, f32, f32) -> Vec3>(
    m: &mut Mesh,
    detail: MeshQuality,
    f: &Plume,
    mut row: impl FnMut(usize, f32) -> P,
) {
    let (rows, top, bottom) = lens_lod(detail, f.class);
    let n = top + bottom;
    // Top face first, from one edge to the other, then the underside back again.
    let columns: Vec<(f32, f32)> = (0..n)
        .map(|j| {
            let a = if j < top { PI * j as f32 / top as f32 } else { PI + PI * (j - top) as f32 / bottom as f32 };
            (-a.cos(), a.sin())
        })
        .collect();
    let splits = f.splits(rows);
    let mut points = Vec::with_capacity((rows + 1) * n);
    let mut mid: Vec<Vec3> = Vec::with_capacity(rows + 1);
    for i in 0..=rows {
        let t = row_t(i, rows);
        let at = row(i, t);
        let w = f.half_width(t);
        mid.push(at(0., 0., w));
        let split = splits.map(|web| i > 0 && web.contains(&i));
        for &(x, z) in &columns {
            points.push(if x.abs() > 0.5 && split[usize::from(x > 0.)] {
                // The edge draws in to 0.88 of the width and back by a quarter row. Columns between it and the
                // middle of the web draw in less, so that they keep their order and nothing folds over.
                at((0.5 + 0.76 * (x.abs() - 0.5)).copysign(x), z, w) - (mid[i] - mid[i - 1]) * 0.25
            } else {
                at(x, z, w)
            });
        }
    }

    // The two webs take mirrored diagonals, which is what lets an edge be drawn back into a split.
    let mut triangles = Vec::with_capacity(rows * n * 6);
    for i in 0..rows {
        for j in 0..n {
            let next = (j + 1) % n;
            let [a, b, c, d] = [i * n + j, i * n + next, (i + 1) * n + j, (i + 1) * n + next];
            triangles.extend(if columns[next].0.abs() > columns[j].0.abs() {
                [a, c, d, a, d, b]
            } else {
                [a, c, b, b, c, d]
            });
        }
    }

    // A loft folds over itself on the inside of the knee and the elbow, where its radius is larger than the
    // bend. A feather that would fold with it is straightened, as far as needed, so that it bridges the crease.
    let mut normals = top_normals(&points, n, top);
    if folded(&points, &normals, &triangles, n, top) {
        // (Or the next row below that is not split.)
        let mut widest = (0.42 * rows as f32).round() as usize;
        while splits.iter().any(|web| web.contains(&widest)) {
            widest += 1;
        }
        // The straight feather: the widest row's cross-section, turned square to the chord and carried along it
        // at the feather's full length.
        let chord = (mid[rows] - mid[0]).normalize_or_zero();
        let at = |j: usize| points[widest * n + j];
        let across = (at(top) - at(0)).normalize_or_zero();
        // Camber and thickness raise the midrib above the edges, on the outer side however the surface lies.
        let rise = at(top / 2) - (at(0) + at(top)) * 0.5;
        let out = rise.reject_from_normalized(across).normalize_or_zero();
        let straight_out = out.reject_from_normalized(chord).normalize_or_zero();
        // Rows run along the chord and columns from `-x` to `+x`, so the outer face stays outside only if
        // across is `out x chord`, whatever the folded feather's own edges say.
        let side = straight_out.cross(chord);
        let flat: Vec<Vec3> = (0..points.len())
            .map(|k| {
                let t = row_t(k / n, rows);
                let scale = f.half_width(t) / f.half_width(row_t(widest, rows));
                let offset = at(k % n) - mid[widest];
                let turned = side * offset.dot(across) + straight_out * offset.dot(out);
                mid[0] + chord * (f.length * RADIUS * t) + turned * scale
            })
            .collect();
        let curved = points.clone();
        for blend in [0.25, 0.5, 0.75, 1.] {
            for (p, (a, b)) in points.iter_mut().zip(curved.iter().zip(&flat)) {
                *p = a.lerp(*b, blend);
            }
            normals = top_normals(&points, n, top);
            if !folded(&points, &normals, &triangles, n, top) {
                break;
            }
        }
    }

    let base = m.vertices.len();
    let seed = splitmix64(f.key) as u8;
    let unit = |x: f32| (x.clamp(0., 1.) * 255.).round() as u8;
    let half_width = unit(f.width * RADIUS / PLUME_WIDTH_UNIT);
    // From the width as the shader will read it.
    let spacing = BARB_SPACING * plume_scale(f32::from(half_width) / 255. * PLUME_WIDTH_UNIT);
    let barbs = (f.length * RADIUS / spacing).round().min(255.) as u8;
    let plume = u32::from_le_bytes([seed, barbs, unit(f.cover), half_width]);
    for i in 0..=rows {
        // The midrib is the column over the middle of the top face.
        let shaft =
            (points[(i + 1).min(rows) * n + top / 2] - points[i.saturating_sub(1) * n + top / 2]).normalize_or_zero();
        for (j, &(x, _)) in columns.iter().enumerate() {
            let mut v = vertex(points[i * n + j], f.colour, normals[i * n + j]);
            let colour = match f.rib {
                Some(rib) if x.abs() < 0.2 => rib,
                _ if f.tip > 0. => {
                    let k = ((row_t(i, rows) - 0.35) / 0.55).clamp(0., 1.);
                    f.colour.lerp(rgb(TIP_LIGHT), f.tip * k * k * (3. - 2. * k))
                }
                _ => f.colour,
            };
            v.color = pack_color(colour, (x + 1.) * 0.5);
            if f.scute {
                tag(&mut v, SCUTE, row_t(i, rows), shaft);
            } else {
                v.attr = 1. + row_t(i, rows);
                v.shaft = snorm8x4(shaft) | pack_vane(f.free, f.point == BLUNT, f.merge);
                v.plume = plume;
            }
            m.vertices.push(v);
        }
    }
    m.indices.extend(triangles.iter().map(|&i| (base + i) as u32));
    let e = rows * n;
    for k in 1..n - 1 {
        m.indices.extend([0, k, k + 1, e, e + k + 1, e + k].map(|v| (base + v) as u32));
    }
}

/// Where a feather lies on a loft.
#[derive(Clone, Copy)]
struct Lie {
    u: f32,
    v: f32,
    /// Lift at the root and at the tip.
    lift: (f32, f32),
    /// Change of `v` from root to tip.
    drift: f32,
    roll: f32,
    camber: f32,
    thick: f32,
    curl: f32,
}

impl Lie {
    fn new(u: f32, v: f32, lift: (f32, f32), drift: f32, roll: f32) -> Self {
        Self { u, v, lift, drift, roll, camber: 0.10, thick: 0.05, curl: 0. }
    }
}

/// A feather lying on a loft.
fn contour(m: &mut Mesh, detail: MeshQuality, path: &[Section], lie: Lie, f: &Plume) {
    let (rows, ..) = lens_lod(detail, f.class);
    // Integrate the along-path speed, so long feathers keep their length on tapering or stretched sections.
    let mut us = Vec::with_capacity(rows + 1);
    let mut u = lie.u;
    for i in 0..=rows {
        us.push(u.min(path.len() as f32 - 1.02));
        let speed =
            Ring::new(path, u).point(lie.v, 0.).distance(Ring::new(path, u + 0.02).point(lie.v, 0.)) / (0.02 * RADIUS);
        u += f.length * (row_t((i + 1).min(rows), rows) - row_t(i, rows)) / speed.max(4.);
    }
    lens(m, detail, f, |i, t| {
        let ring = Ring::new(path, us[i]);
        let v = lie.v + lie.drift * t;
        let arc = (ring.w.max(2.) * v.sin()).hypot(ring.h.max(2.) * v.cos()) + 2.;
        let lift = lie.lift.0 + (lie.lift.1 - lie.lift.0) * t + lie.curl * t * t * t;
        move |x, z, w| {
            let across = (x * w / arc).clamp(-1.2, 1.2);
            let shape = lie.camber * (1. - x * x) + lie.roll * x + lie.thick * if z >= 0. { z } else { 2. * z };
            ring.point(v + across, lift + w * shape)
        }
    });
}

/// A free feather: world root and direction, and the normal of its vane.
#[derive(Clone, Copy)]
struct Free {
    root: Vec3,
    dir: Vec3,
    normal: Vec3,
    sag: f32,
    bend: f32,
    twist: f32,
}

fn quill(m: &mut Mesh, detail: MeshQuality, q: Free, f: &Plume) {
    let d = q.dir.normalize();
    let n = (q.normal - d * q.normal.dot(d)).normalize();
    let side = n.cross(d);
    lens(m, detail, &Plume { free: true, ..*f }, |_, t| {
        let spine = q.root + (d * t - n * (q.sag * t * t) + side * (q.bend * t * t)) * (RADIUS * f.length);
        let tangent = (d - n * (2. * q.sag * t) + side * (2. * q.bend * t)).normalize();
        let normal = (n - tangent * tangent.dot(n)).normalize();
        let across = normal.cross(tangent);
        let (s, c) = (q.twist * t).sin_cos();
        let (across, normal) = (across * c + normal * s, normal * c - across * s);
        move |x, z, w| {
            let shape = 0.12 * (1. - x * x) + 0.045 * if z >= 0. { z } else { 2. * z };
            spine + (across * (x * w) + normal * (w * shape)) * RADIUS
        }
    });
}

/// How a tract is feathered, relative to its guide rows.
#[derive(Clone, Copy)]
struct Coat {
    /// Feathers per row and rows, as multiples of the guide layout.
    crowd: f32,
    dense: f32,
    /// Full width in lateral pitches and length in row pitches, so that coverage does not depend on the size of
    /// the loft.
    wide: f32,
    long: f32,
    /// Shortest and longest, as fractions of the tract's length.
    span: (f32, f32),
    /// Least half width, for a loft that ends in a point, where the pitch round it says too little.
    least: f32,
}

impl Coat {
    const fn new(crowd: f32, dense: f32, wide: f32, long: f32) -> Self {
        Self { crowd, dense, wide, long, span: (0.45, 0.95), least: 0. }
    }
}

const NECK_COAT: Coat = Coat::new(1.8, 1.9, 1.85, 5.2);
const TORSO_COAT: Coat = Coat::new(1.6, 1.9, 1.95, 3.9);
const LEG_COAT: Coat = Coat::new(1.6, 1.8, 1.95, 3.8);
const ARM_COAT: Coat = Coat::new(1.5, 1.6, 1.95, 3.6);
const HEAD_COAT: Coat = Coat::new(1.5, 1.6, 2.1, 3.0);
const FILL_COAT: Coat = Coat::new(1.4, 1.4, 2.0, 4.5);
/// The flank feathers over the thigh: long, narrow and apart.
const DRAPE_COAT: Coat = Coat { crowd: 1., dense: 1., wide: 1.5, long: 4., span: (1., 1.), least: 4. };
/// The root of the arm, under the gold feathers: full length, or skin shows.
const SHOULDER_COAT: Coat = Coat { span: (1., 1.), least: 6., ..FILL_COAT };

/// Rows of contour feathers all round a loft.
struct Tract<'a> {
    id: u64,
    path: &'a [Section],
    /// Guide rows along the loft and feathers per guide row; [`Coat`] multiplies both.
    rows: &'a [f32],
    count: &'a dyn Fn(f32) -> usize,
    coat: Coat,
    /// Lift by where along the loft and at what angle round it; asked once for the root and once for the tip.
    lift: &'a dyn Fn(f32, f32) -> (f32, f32),
    length: &'a dyn Fn(f32) -> f32,
    colour: &'a dyn Fn(f32, f32) -> Vec3,
    /// 1: melts into its neighbours; 0: reads by itself. Above 0.5 the tip is blunt.
    merge: &'a dyn Fn(f32, f32) -> f32,
    keep: &'a dyn Fn(f32, f32) -> bool,
    drift: &'a dyn Fn(f32) -> f32,
}

/// A few short rows under or between the main ones, where skin would otherwise show.
#[allow(clippy::too_many_arguments)]
fn fill(
    m: &mut Mesh,
    detail: MeshQuality,
    id: u64,
    path: &[Section],
    rows: &[f32],
    count: usize,
    length: f32,
    coat: Coat,
    colour: &dyn Fn(f32, f32) -> Vec3,
    keep: &dyn Fn(f32, f32) -> bool,
) {
    let length = move |_| length;
    let count = move |_| count;
    Tract {
        id,
        path,
        rows,
        count: &count,
        coat,
        lift: &|_, _| (0.2, 1.),
        length: &length,
        colour,
        merge: &|_, _| 0.62,
        keep,
        drift: &|_| 0.,
    }
    .grow(m, detail);
}

/// Brightness and hue variation of one feather.
fn shade(colour: Vec3, brightness: f32, hue: f32) -> Vec3 {
    colour * (1. + 0.07 * brightness) * vec3(1. + 0.03 * hue, 1., 1. - 0.03 * hue)
}

/// Broad patches of value and hue over the green plumage, one sample per feather, at world position `p`. Cream,
/// gold and other colours that are not green stay as they are.
fn patch(c: Vec3, p: Vec3) -> Vec3 {
    if c.y <= c.x.max(c.z) * 1.12 {
        return c;
    }
    let w = p + 0.11 * vec3((9. * p.y).sin(), (9. * p.z).sin(), (9. * p.x).sin());
    let wave = |a: Vec3, shift: f32| (a.dot(w) + shift).sin();
    let value = (wave(vec3(7.3, 3.1, 0.), 0.) + wave(vec3(0., 5.9, -6.7), 1.7) + wave(vec3(4.3, 0., 6.1), 4.1)) / 3.;
    let hue = (wave(vec3(4.7, -5.3, 0.), 2.3) + wave(vec3(0., 6.9, 3.7), 0.4) + wave(vec3(5.1, 0., 7.9), 0.)) / 3.;
    let k = (hue + 0.5).clamp(0., 1.);
    let tint = vec3(1., 1., 0.80).lerp(vec3(0.95, 0.97, 1.10), k * k * (3. - 2. * k));
    // The factors are of linear light; colours here are encoded.
    let f = tint * (1. + 0.30 * value);
    c * vec3(f.x.sqrt(), f.y.sqrt(), f.z.sqrt())
}

impl Tract<'_> {
    /// Feathers in brick courses: at `v = 2 pi (j + half on odd rows) / count`, a little out of true. Their size
    /// follows from the pitch on the surface, so that neighbours always overlap. Placement does not depend on
    /// `detail`.
    fn grow(&self, m: &mut Mesh, detail: MeshQuality) {
        let guides = self.rows.len();
        let many = ((guides - 1) as f32 * self.coat.dense).round() as usize + 1;
        let rows: Vec<f32> = (0..many)
            .map(|i| {
                let x = i as f32 / (many - 1).max(1) as f32 * (guides - 1) as f32;
                let k = (x as usize).min(guides - 2);
                self.rows[k] + (self.rows[k + 1] - self.rows[k]) * (x - k as f32)
            })
            .collect();
        // Head feathers lie close and straight.
        let flowing = if matches!(self.id, T_HEAD | T_CHIN | T_EYE) || self.id >> 1 == T_BROW >> 1 { 0.4 } else { 1. };
        for (i, &u) in rows.iter().enumerate() {
            let mut row = Pcg32::for_item(MASTER_SEED, self.id ^ 0x1000, i as u64);
            let phase = 0.5 * (i % 2) as f32 + row.range(-0.12, 0.12);
            let count = ((self.count)(u) as f32 * self.coat.crowd).round().max(6.) as usize;
            // The first row takes the spacing of the second.
            let previous = i.max(1) - 1;
            let spacing = rows[previous + 1] - rows[previous];
            for j in 0..count {
                let mut v = TAU * (j as f32 + phase) / count as f32;
                if v > PI + 1e-6 {
                    v -= TAU;
                }
                if !(self.keep)(u, v) {
                    continue;
                }
                // Pitches on the surface where the feather lies. The centre line says too little on the outside
                // of a bend, and the overlap shade would then lie in the open.
                let at = |u: f32, v: f32| Ring::new(self.path, u).point(v, 1.);
                let pitch = at(rows[previous], v).distance(at(rows[previous + 1], v)) / RADIUS;
                let lateral = at(u, v).distance(at(u, v + TAU / count as f32)) / RADIUS;
                let index = i * 256 + j;
                let mut rng = Pcg32::for_item(MASTER_SEED, self.id, index as u64);
                let [root_u, root_v, length, width, yaw, tip, brightness, hue] =
                    std::array::from_fn(|_| rng.range(-1., 1.));
                // Less jitter in place and yaw on the midline, but never none: the ridge of the back would show
                // brick courses.
                let edge = (v.sin().abs() * 2.).clamp(0.55, 1.);
                let most = (self.length)(u);
                let l = (self.coat.long * pitch).clamp(self.coat.span.0 * most, self.coat.span.1 * most);
                let w = (0.5 * self.coat.wide * lateral).max(self.coat.least).min(0.45 * l);
                // The colour is taken a little off the root, which frays the borders between colours.
                let colour = patch(shade((self.colour)(u, v + 0.15 * yaw), 0.6 * brightness, hue), at(u, v));
                let f = Plume::new(Class::S, colour, l * (1. + 0.12 * length), w * (1. + 0.08 * width), self.id, index)
                    .merged((self.merge)(u, v))
                    .covered(pitch);
                // Neighbours lean together, in slow waves over the body.
                let flow = 0.12 * (2.7 * u + 2. * v.abs()).sin() * (4.1 * v.abs() - 1.3 * u).cos();
                // The tip's lift is that of the place it reaches: `l` is in units of radius, about 50 to one of `u`.
                let lift = ((self.lift)(u, v).0, (self.lift)((u + l / 50.).min(6.5), v).1);
                let lie = Lie::new(
                    u + 0.25 * spacing * root_u * edge,
                    v + 0.18 * TAU / count as f32 * root_v * edge,
                    (lift.0, lift.1 * (1. + 0.30 * tip)),
                    (self.drift)(v) + (0.14 * yaw + flow * v.signum()) * edge * flowing,
                    -0.08 * v.sin().signum() * edge,
                );
                let lie = Lie { camber: 0.07, ..lie };
                let (base, first) = (m.vertices.len(), m.indices.len());
                contour(m, detail, self.path, lie, &f);
                soften(&mut m.vertices[base..], &m.indices[first..], base, detail, self.path, lie);
            }
        }
    }
}

/// Leans one contour feather's normals towards the body's, by as much as no triangle disagrees with: the coat is
/// lit as one surface.
fn soften(vertices: &mut [Vertex], indices: &[u32], base: usize, detail: MeshQuality, path: &[Section], lie: Lie) {
    let (_, top, bottom) = lens_lod(detail, Class::S);
    let n = top + bottom;
    let samples: [(Vec3, Vec3); 10] = std::array::from_fn(|k| {
        let ring = Ring::new(path, (lie.u + 0.12 * k as f32).min(path.len() as f32 - 1.02));
        let at = ring.point(lie.v, 0.);
        (at, (ring.point(lie.v, 1.) - at).normalize_or_zero())
    });
    let body: Vec<Vec3> = vertices
        .iter()
        .map(|v| {
            let p = Vec3::from(v.pos);
            let nearest = samples.iter().min_by(|a, b| a.0.distance_squared(p).total_cmp(&b.0.distance_squared(p)));
            nearest.map_or(Vec3::Y, |s| s.1)
        })
        .collect();
    let triangles: Vec<[usize; 3]> = indices.as_chunks::<3>().0.iter().map(|t| t.map(|i| i as usize - base)).collect();
    for soft in [0.55, 0.4, 0.25, 0.1] {
        let new: Vec<Vec3> = vertices
            .iter()
            .zip(&body)
            .map(|(v, &b)| Vec3::from(v.normal).lerp(b, soft).normalize_or(v.normal.into()))
            .collect();
        let agrees = triangles.iter().all(|k| {
            let [a, b, c] = k.map(|i| Vec3::from(vertices[i].pos));
            let under = k.iter().any(|&i| i % n > top) || k.iter().all(|&i| i % n == 0 || i % n == top);
            let face = (b - a).cross(c - a) * if under { -1. } else { 1. };
            let cap = k.iter().all(|&i| i / n == k[0] / n);
            cap || face.length() <= 1e-10 || k.iter().all(|&i| face.dot(new[i]) > 0.02 * face.length())
        });
        if agrees {
            for (v, n) in vertices.iter_mut().zip(new) {
                v.normal = n.into();
            }
            return;
        }
    }
}

// ---- the animal --------------------------------------------------------------------------------

const BACK: &[Section] = &[
    [382.7, 200., 0., 1., 1.],
    [375., 203., 0., 30., 28.],
    [353.8, 219., 0., 44., 38.],
    [325., 241., 0., 52., 44.],
    [291.5, 264., 0., 45., 40.],
    [246., 287., 0., 30., 29.],
    [196., 311., 0., 21., 20.],
    [147., 333., 0., 14.5, 13.5],
    [98., 350., 0., 9.5, 8.5],
    [56., 365., 0., 6., 5.5],
    [28., 378., 0., 0., 0.],
];

const NECK: &[Section] = &[
    [383., 80., 0., 13., 13.],
    [371., 92., 0., 21., 19.],
    [365.5, 121., 0., 21.5, 19.],
    [373., 150., 0., 23., 21.],
    [379., 178., 0., 28., 27.],
    [377., 206., 0., 33., 32.],
    [364., 232., 0., 30., 30.],
    [347., 250., 0., 0., 0.],
];

/// Runs nape to snout; here `v = 0` is the underside.
const SKULL: &[Section] = &[
    [350., 88., 0., 0., 0.],
    [361., 83., 0., 17., 15.5],
    [376.5, 78.5, 0., 21.5, 18.5],
    [393., 78., 0., 19.5, 17.],
    [408., 82., 0., 13.2, 12.],
    [419., 86.3, 0., 8.8, 8.],
    [428., 90.6, 0., 4.9, 4.4],
    [431.2, 96., 0., 0., 0.],
];

const JAW: &[Section] = &[
    [368., 93., 0., 0., 0.],
    [379., 95.5, 0., 8., 13.5],
    [394., 97., 0., 5.8, 11.2],
    [409., 97.2, 0., 4.2, 7.8],
    [420., 97., 0., 3., 4.8],
    [426.5, 96.2, 0., 0., 0.],
];

// The far leg and arm sit behind and slightly ahead of the near ones.
fn stride(s: f32) -> f32 {
    if s > 0. { 0. } else { 74. }
}

fn thigh_path(s: f32) -> [Section; 7] {
    let d = stride(s);
    [
        [300. + 0.10 * d, 214., s * 10., 14., 10.],
        [294. + 0.30 * d, 243., s * 26., 34., 24.],
        [294. + 0.52 * d, 286., s * 35., 38., 28.],
        [298. + 0.74 * d, 325., s * 33., 27., 21.],
        [273. + 0.92 * d, 357., s * 30., 16.5, 14.5],
        [252. + d, 382., s * 27., 10., 9.5],
        [249. + d, 392., s * 27., 0., 0.],
    ]
}

fn arm_path(s: f32) -> [Section; 6] {
    let x = stride(s) * 0.36;
    [
        [374. + 0.3 * x, 194., s * 30., 0., 0.],
        [369. + 0.4 * x, 213., s * 34., 15., 13.],
        [351. + x, 245., s * 38., 11., 10.],
        [361. + x, 256., s * 38., 9.5, 9.],
        [382. + x, 272., s * 36., 5.5, 5.],
        [387. + x, 277., s * 35., 0., 0.],
    ]
}

/// The cream belly: it reaches back to `u` 2.75 on the midline and less far up the flanks, and mixes into the
/// green over its last rows.
fn belly(u: f32, v: f32) -> Vec3 {
    let a = v.abs();
    let edge = curve(u, &[(1.2, 1.95), (1.7, 2.3), (2.1, 2.5), (2.75, 3.05)]);
    // The change to green narrows towards the legs, so that no half-cream feathers lie up the flanks there.
    let soft = curve(u, &[(1.8, 0.8), (2.3, 0.35)]);
    let k = ((a - edge) / soft + 0.6).clamp(0., 1.) * ((3.05 - u) / 0.45).clamp(0., 1.);
    // Warmer and deeper before the legs: pale cream shows there as a grey strip, seen edge on in the shade.
    let cream =
        ramp(a, CREAM).lerp(rgb(BELLY_SHADE), 0.85 * ((u - 1.7) / 0.6).clamp(0., 1.) * ((2.8 - u) / 0.4).clamp(0., 1.));
    // Through a lime, as on the neck: green mixed straight into cream turns grey.
    ramp(a, GREEN).lerp(rgb(BELLY_LIME), (2. * k).min(1.)).lerp(cream, (2. * k - 1.).max(0.))
}

/// The torso's merge: a little less towards the ridge of the back, so that back feathers read a little more than
/// the breast but keep their blunt tips (above one half), and 0.62 where it meets the tail.
fn torso_merge(u: f32, v: f32) -> f32 {
    let back = 0.78 - 0.16 * v.cos().max(0.);
    let seam = ((u - 3.3) / 0.4).clamp(0., 1.);
    if v.abs() > 1.9 { 0.8 } else { back + (0.62 - back) * seam }
}

/// The torso's lift. The tail's quills start at `u` 4.2 and follow the centre line while the body under them tapers
/// steeply, so they rise out through the coat on one line. From there on the torso's last feathers are lifted over
/// them, by the height of the cone the quills make, or a collar shows across the rump.
fn torso_lift(u: f32, v: f32) -> (f32, f32) {
    const TAIL: f32 = 4.2;
    let radius = |u: f32| Ring::new(BACK, u).offset(v, 1.).length();
    let over = if u <= TAIL { 0. } else { radius(TAIL.max(u - 0.8)) - radius(u) + ((u - TAIL) / 0.8).clamp(0., 1.) };
    // Less at the root than at the tip: more showed small grey root spots.
    (0.4 + 0.45 * over, 3.1 + 0.85 * over)
}

/// Trunk, neck and tail: skin and feathers.
fn plumage(m: &mut Mesh, detail: MeshQuality) {
    // The cream belly fades to the green of the tail's underside behind the legs.
    loft(m, BACK, 6, 48, |u, cos| rgb(if cos < -0.38 && u < 3.0 { NECK_CREAM } else { SKIN }));
    loft(m, NECK, 6, 48, |_, cos| rgb(if cos < -0.12 { NECK_CREAM } else { SKIN }));

    let rows: Vec<f32> = linspace(0.55, 5.6, 13).collect();
    Tract {
        id: T_NECK,
        path: NECK,
        rows: &rows,
        count: &|_| 18,
        coat: NECK_COAT,
        // Shaggy over the nape and sides, close on the throat.
        lift: &|_, v| (0.3, if v.abs() < 1.5 { 3.8 } else { 2.6 }),
        length: &|u| curve(u, &[(0.5, 17.), (3., 28.), (5.6, 38.)]),
        colour: &|_, v| ramp(v.abs(), NECK_SIDES),
        merge: &|_, v| if v.abs() > 1.9 { 0.8 } else { 0.62 },
        keep: &|_, _| true,
        drift: &|v| 0.18 * v.sin(),
    }
    .grow(m, detail);

    Tract {
        id: T_TORSO,
        path: BACK,
        rows: &[0.35, 0.8, 1.25, 1.65, 2.05, 2.45, 2.85, 3.25, 3.65, 4.05, 4.45, 4.85],
        count: &|_| 20,
        coat: TORSO_COAT,
        lift: &torso_lift,
        length: &|u| curve(u, &[(0.3, 34.), (2., 46.), (4.3, 58.)]),
        colour: &belly,
        merge: &torso_merge,
        keep: &|_, _| true,
        drift: &|v| 0.10 * v.sin(),
    }
    .grow(m, detail);

    shoulders(m, detail);
    tail(m, detail);
}

/// One draped row of scapulars: its root `(u, v)`, the step between feathers, their number and size.
struct Scapulars {
    start: (f32, f32),
    step: (f32, f32),
    count: usize,
    size: (f32, f32),
    drift: f32,
    colour: u32,
}

/// Lowest first.
#[rustfmt::skip]
const SCAPULARS: [Scapulars; 5] = [
    Scapulars { start: (1.05, 1.62), step: (0.42, -0.08), count: 6, size: (56., 7.8), drift: 0.28, colour: 0x09594b },
    Scapulars { start: (0.86, 1.36), step: (0.42, -0.07), count: 6, size: (54., 7.7), drift: 0.26, colour: 0x0b6150 },
    Scapulars { start: (1.02, 1.10), step: (0.42, -0.06), count: 6, size: (52., 7.5), drift: 0.23, colour: 0x0e6a56 },
    Scapulars { start: (0.84, 0.84), step: (0.42, -0.05), count: 6, size: (50., 7.3), drift: 0.20, colour: 0x117058 },
    Scapulars { start: (1.00, 0.58), step: (0.42, -0.04), count: 5, size: (48., 7.0), drift: 0.16, colour: 0x16785d },
];

/// One gold feather: its root `(u, v)`, length, half width and drift.
type Gold = (f32, f32, f32, f32, f32);

/// A cluster on the back edge and one on the shoulder, each listed from the front: every feather lies over the
/// ones after it. Roots are staggered and lengths uneven, so that the tips never line up.
const GOLD_PATCHES: [&[Gold]; 2] = [
    &[
        (1.80, 0.86, 30., 3.8, 0.00),
        (1.95, 0.66, 36., 4.2, 0.14),
        (2.14, 0.92, 27., 3.6, -0.06),
        (2.30, 0.72, 32., 3.8, 0.08),
    ],
    &[
        (0.55, 1.06, 30., 4.0, 0.08),
        (0.56, 1.36, 24., 3.6, 0.42),
        (0.72, 0.90, 36., 4.2, 0.08),
        (0.78, 1.22, 32., 4.0, 0.34),
        (0.98, 1.04, 30., 3.8, 0.20),
        (1.02, 1.36, 24., 3.4, 0.52),
    ],
];

/// Scapulars draped from the shoulder, with the gold patches on them.
fn shoulders(m: &mut Mesh, detail: MeshQuality) {
    for (side, s) in [-1.0f32, 1.].into_iter().enumerate() {
        let tract = T_SCAPULAR + side as u64;
        for (i, row) in SCAPULARS.iter().enumerate() {
            let &Scapulars { start: (u0, v0), step: (du, dv), count: n, size: (length, width), drift, colour } = row;
            let at = |u: f32, v: f32| Ring::new(BACK, u).point(v, 1.);
            for j in (0..n).rev() {
                let index = i * 64 + j;
                let mut rng = Pcg32::for_item(MASTER_SEED, tract, index as u64);
                let [brightness, hue, long, turn, along_u, along_v] = std::array::from_fn(|_| rng.range(-1., 1.));
                let (u, v) = (u0 + du * (j as f32 + 0.15 * along_u), v0 + dv * (j as f32 + 0.15 * along_v));
                let colour = patch(shade(rgb(colour), brightness, hue), at(u, s * v));
                // Longer towards the hip.
                let length = length * (0.86 + 0.28 * j as f32 / (n - 1) as f32);
                let pitch = at(u0, s * v0).distance(at(u0 + du, s * (v0 + dv))) / RADIUS;
                let f = Plume::new(Class::M, colour, length * (1. + 0.18 * long), width, tract, index)
                    .merged(0.35)
                    .covered(pitch);
                let f = Plume { tip: 0.6, ..f };
                let rise = 0.12 * (n - j) as f32;
                let lift = (2.4 + 0.9 * i as f32 + rise, 5.0 + 1.0 * i as f32 + rise);
                let lie = Lie::new(u, s * v, lift, s * (drift + 0.12 * turn), -s * 0.10);
                contour(m, detail, BACK, Lie { curl: 1., ..lie }, &f);
            }
        }
        let tract = T_GOLD + side as u64;
        for (i, patch) in GOLD_PATCHES.into_iter().enumerate() {
            for (j, &(u, v, length, width, drift)) in patch.iter().enumerate() {
                let index = i * 64 + j;
                let mut rng = Pcg32::for_item(MASTER_SEED, tract, index as u64);
                let [tone, long, turn] = std::array::from_fn(|_| rng.range(-1., 1.));
                // Every other one deeper, so that they read one by one.
                let deep = if j % 2 == 0 { 1. } else { 0.74 };
                let base = rgb(GOLD).lerp(rgb(HONEY), 0.3);
                let colour = base.lerp(rgb(HONEY_RIB), 0.35 * tone.max(0.)) * (deep + 0.10 * tone.min(0.));
                let f = Plume::new(Class::M, colour, length * (1. + 0.06 * long), width, tract, index);
                let f = Plume { merge: 0., notched: false, ..f };
                let under = (patch.len() - j) as f32;
                let lift = (5.2 + 0.4 * under, 11.4 + 0.4 * under);
                let lie = Lie::new(u, s * v, lift, s * (drift + 0.06 * turn), -s * 0.04);
                contour(m, detail, BACK, lie, &f);
            }
        }
    }
}

/// Rows of free quills that open towards the tip, and the fan at the end.
fn tail(m: &mut Mesh, detail: MeshQuality) {
    const COUNTS: [usize; 19] = [26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 12, 11, 11, 10];
    let step = (9.1 - 4.2) / 18.;
    for (i, (u, n)) in linspace(4.2, 9.1, 19).zip(COUNTS).enumerate() {
        let f = i as f32 / 18.;
        let ring = Ring::new(BACK, u);
        let next = Ring::new(BACK, u + 0.05);
        let tangent = (world(next.centre) - world(ring.centre)).normalize();
        let pitch = along(BACK, u - step, u);
        // The first rows continue the torso's length; the last open into a fuller end.
        let start = (i as f32 / 3.).min(1.);
        let end = ((f - 0.75) / 0.25).clamp(0., 1.);
        for j in 0..n {
            let mut v = TAU * (j as f32 + 0.5 * (i % 2) as f32) / n as f32;
            if v > PI + 1e-6 {
                v -= TAU;
            }
            let index = i * 64 + j;
            let mut rng = Pcg32::for_item(MASTER_SEED, T_TAIL, index as u64);
            let [length, brightness, bend, hue] = std::array::from_fn(|_| rng.range(-1., 1.));
            v += 0.18 * TAU / n as f32 * bend;
            let root = ring.point(v, -0.5);
            let normal = (root - ring.point(v + PI, -0.5)).normalize();
            let splay = (0.05 + 0.13 * (f * 2.2).min(1.) + 0.07 * v.sin().abs() * f - 0.06 * v.cos().max(0.) * f
                + 0.09 * (-v.cos()).max(0.) * (f * 2.).min(1.))
                * (1. + 0.6 * end);
            // Longer, narrower and more merged along the ridge, which is seen from behind.
            let ridge = ((v.cos() - 0.4) / 0.4).clamp(0., 1.);
            let l = (58. + 32. * (PI * (f * 1.05).min(1.) * 0.62).sin())
                * (1. + 0.2 * length)
                * (0.78 + 0.22 * start)
                * (1. + 0.15 * ridge + 0.08 * end);
            // Wider at the root, where the rows lie on the thick of the tail.
            let width = (7.0 - 1.4 * f + 0.8 * end) * (1. - ridge) + 5.5 * ridge;
            // Never narrower than the pitch round the tail asks for, or skin shows where the tail is thick.
            let lateral = root.distance(ring.point(v + TAU / n as f32, -0.5)) / RADIUS;
            let width = width.max(1.05 * lateral);
            let under = if v.cos() < -0.3 { 0.5 } else { 0. };
            let merge = (0.5 - 0.3 * f + under) * (1. - ridge) + 0.55 * ridge;
            // The first rows merge a little more, so that the root of the tail runs on from the torso.
            let merge = (merge + 0.2 * (1. - (i as f32 / 5.).min(1.))).min(0.85);
            let colour = patch(shade(ramp(v.abs(), GREEN), brightness, hue), root);
            let plume = Plume { merge, ..Plume::new(Class::M, colour, l, width, T_TAIL, index).covered(pitch) };
            // Only along the ridge: light tips on the flanks of the tail make the skipped barbs behind them show.
            let plume = Plume { tip: 0.15 * ridge, ..plume };
            // The first rows lie out from under the torso: the full overlap shade there drew a band across the
            // root of the tail.
            let plume = Plume { cover: plume.cover * (0.55 + 0.45 * (i as f32 / 4.).min(1.)), ..plume };
            let free = Free {
                root,
                dir: tangent + normal * splay,
                normal,
                sag: 0.05 + 0.07 * f,
                bend: 0.05 * bend,
                twist: 0.,
            };
            quill(m, detail, free, &plume);
        }
    }
    let end = world(Ring::new(BACK, 8.7).centre);
    for k in 0..13 {
        let q = 0.5 * (k as f32 - 6.);
        let a = 0.075 * q;
        let odd = (k % 2) as f32;
        let free = Free {
            root: end + vec3(0.02, 0.004 * (5. - q.abs()), 0.),
            dir: vec3(-0.90 * a.cos(), -0.33 - 0.015 * q.abs() - 0.03 * odd, 0.90 * a.sin()),
            normal: vec3(-0.3, 1. - 0.12 * q.abs(), 0.24 * q),
            sag: 0.05,
            bend: 0.02 * q,
            twist: 0.,
        };
        let colour = rgb(if k % 2 == 0 { 0x0c6a58 } else { 0x0a5f50 });
        let f = Plume::new(Class::L, colour, 90. - 4. * q.abs() - 9. * odd, 6.0, T_FAN, k);
        // Only a little lighter: brighter tips showed as pale chips between the untipped flank quills.
        quill(m, detail, free, &Plume { tip: 0.15, ..f.covered(45.) });
    }
}

/// Skull, jaw, their feathers, brows, nostrils and crest at Low quality.
#[cfg(test)]
fn head(body: &mut Mesh, m: &mut Mesh) {
    head_at(body, m, MeshQuality::Low);
}

/// 0 on the face, 1 where the head's feathers (`u` of the reversed skull) meet the neck's.
fn nape(u: f32) -> f32 {
    let k = ((u - 3.6) / 2.).clamp(0., 1.);
    k * k * (3. - 2. * k)
}

/// Head feathers by the angle from the crown: a teal crown, a bright green patch on the cheek that fades softly
/// all round, and over the nape the neck's own colours.
fn head_colour(u: f32, v: f32) -> Vec3 {
    let a = v.abs();
    let face = ramp(a, &[(0., CROWN), (0.8, 0x106c5a), (1.35, 0x1d704e), (1.8, 0x35804a)]);
    // Over the nape the sides stay green: the neck's cream is its throat, which the chin continues.
    let head = face.lerp(ramp(a.min(1.6), NECK_SIDES), nape(u));
    // Behind and below the eye.
    let d = ((u - 4.1) / 1.3).powi(2) + ((a - 1.85) / 0.75).powi(2);
    let k = (1. - d).clamp(0., 1.);
    head.lerp(rgb(CHEEK), k * k * (3. - 2. * k))
}

fn head_at(body: &mut Mesh, m: &mut Mesh, detail: MeshQuality) {
    let from = m.vertices.len();
    warped_loft(m, SKULL, 12, 64, socket, |u, cos| {
        if u > 5.05 {
            rgb(BEAK)
        } else if cos > 0.80 {
            rgb(0xf3dca6)
        } else {
            // The skin takes its feathers' colour, or it shows as dark specks in the cheek patch.
            head_colour((SKULL.len() - 1) as f32 - u, (-cos).clamp(-1., 1.).acos()) * 0.9
        }
    });
    horn_bill(&mut m.vertices[from..], SKULL, 12, 64, 5.05);
    // Between the lid and the first feathers the skin is bare: pebbled, and deeper in colour next to the lid.
    for v in &mut m.vertices[from..] {
        let p = Vec3::from(v.pos);
        let (angle, distance) = from_eye(p);
        let off = distance * angle.min(FRAC_PI_2).sin();
        if v.plume == 0 && distance < 2.4 && off < 1.9 {
            let [r, g, b, _] = v.color.to_le_bytes();
            let skin = vec3(f32::from(r), f32::from(g), f32::from(b)) / 255.;
            v.color = pack_color(skin.lerp(rgb(0x2a6a50), 0.75 * ((1.9 - off) / 0.7).clamp(0., 1.)), 1.);
            tag(v, SKIN_SCALES, 0., Vec3::X);
        }
    }
    let from = m.vertices.len();
    loft(m, JAW, 5, 24, |u, _| rgb(if u > 3.6 { BEAK } else { 0xf0dbaa }));
    horn_bill(&mut m.vertices[from..], JAW, 5, 24, 3.6);

    // Feathers follow the skull from snout to nape, so there `v = 0` is the crown.
    let mut skull = SKULL.to_vec();
    skull.reverse();
    // The last rows over the beak's edge (the low end) are tiny, so that the feathers fade out.
    let length = |u| curve(u, &[(1.85, 4.5), (2.8, 7.), (4., 10.), (6., 15.)]);
    // 0 at the middle of the eye, 1 on the edge of the ring that the head's feathers leave clear.
    let eye = |u: f32, v: f32| {
        let [x, y, _, w, _] = section(&skull, u + 0.15);
        let y = y - w * v.cos();
        // Wider towards the snout, so that no feather reaches over the front of the lid.
        let reach = if x > 392.6 { 14.5 } else { 12. };
        ((x - 392.6) * 1.32 / reach).powi(2) + ((y - 76.5) / 9.5).powi(2)
    };
    // Whether a feather, root and tip, stays outside the lid as seen along the gaze.
    let off_lid = |u: f32, v: f32, long: f32| {
        let clear = |u: f32, reach: f32| {
            let (angle, distance) = from_eye(Ring::new(&skull, u).point(v, 1.));
            distance * angle.min(FRAC_PI_2).sin() > reach
        };
        clear(u, 1.16) && clear(u + long / 20., 1.08)
    };
    let rows: Vec<f32> = linspace(1.85, 6.45, 15).collect();
    Tract {
        id: T_HEAD,
        path: &skull,
        rows: &rows,
        count: &|_| 26,
        coat: HEAD_COAT,
        lift: &|_, _| (0.15, 0.66),
        length: &length,
        colour: &head_colour,
        // Down to the neck's over the nape, so that no border shows behind the cheek.
        merge: &|u, _| 0.9 - 0.28 * nape(u),
        keep: &|u, v| v.abs() <= 2.45 && eye(u, v) > 1. && off_lid(u, v, 0.7 * length(u)),
        drift: &|v| 0.12 * v.sin(),
    }
    .grow(body, detail);

    // Very short feathers round the lid, in the ring that the longer ones above keep clear.
    let ring_rows: Vec<f32> = linspace(2.4, 5.2, 12).collect();
    fill(body, detail, T_EYE, &skull, &ring_rows, 26, 4., HEAD_COAT, &head_colour, &|u, v| {
        v.abs() <= 2.45 && (0.45..=1.45).contains(&eye(u, v)) && off_lid(u, v, 4.)
    });

    let mut jaw = JAW.to_vec();
    jaw.reverse();
    let rows: Vec<f32> = linspace(1.5, 4.1, 7).collect();
    Tract {
        id: T_CHIN,
        path: &jaw,
        rows: &rows,
        count: &|_| 14,
        coat: HEAD_COAT,
        lift: &|_, _| (0.15, 0.66),
        length: &|u| curve(u, &[(1.5, 6.), (4.1, 13.)]),
        colour: &|_, _| rgb(CHIN_CREAM),
        merge: &|_, _| 0.9,
        keep: &|_, v| v.abs() > 1.35,
        drift: &|_| 0.,
    }
    .grow(body, detail);

    for s in [-1.0f32, 1.] {
        let brow = [
            // It ends short of the snout, where the face feathers are too small to cover it.
            [402., 69., s * 9.2, 0., 0.],
            [398., 67.1, s * 10.4, 1.9, 1.1],
            [392.6, 65.6, s * 11.6, 2.5, 1.2],
            [382., 66.8, s * 13.8, 2.9, 1.2],
            [372., 71.5, s * 14.8, 2.2, 1.],
            [361., 79.5, s * 13.3, 0., 0.],
        ];
        tube(m, &brow.map(|[x, y, z, w, h]| [x, y, z, 0.72 * w, 0.8 * h]), 8, 14, 0xffebbb);
        eyebrow(body, detail, &brow, s);
        nostril(m, s);
    }

    // Seven soft crest quills with staggered roots and uneven lengths: (root, tip, half width, bend).
    let crest = [
        (vec3(386.5, 58.5, 0.), vec3(357., 35., 0.), 5.6, 0.34),
        (vec3(377.5, 59., 3.), vec3(332., 41., 5.), 5.9, 0.22),
        (vec3(377.5, 59., -3.), vec3(339., 45., -6.), 5.5, 0.22),
        (vec3(372., 61., 1.5), vec3(340., 52., 3.), 4.8, 0.05),
        (vec3(369., 63.5, 4.5), vec3(324., 57., 10.), 5.4, -0.16),
        (vec3(369., 63.5, -4.5), vec3(334., 62., -11.), 5.0, -0.16),
        (vec3(362., 68., 0.), vec3(336., 70., 0.), 4.4, 0.),
    ];
    for (i, (root, tip, width, bend)) in crest.into_iter().enumerate() {
        let k: f32 = if root.z < 0. { -1. } else { 1. };
        let dir = world(tip) - world(root);
        let free =
            Free { root: world(root), dir, normal: vec3(-0.4, 0.35, k), sag: 0.26, bend: -bend * k * 1.4, twist: 0.3 };
        let f = Plume::new(Class::L, rgb(HONEY), dir.length() / RADIUS, width, T_CREST, i);
        quill(m, detail, free, &Plume { point: 0.8, merge: 0.45, rib: Some(rgb(HONEY_RIB)), ..f });
    }
}

/// Turns the bare end of a skull or jaw [`loft`], from `u = base` on, into horn.
fn horn_bill(vertices: &mut [Vertex], path: &[Section], rows: usize, sides: usize, base: f32) {
    for (i, v) in vertices.iter_mut().enumerate() {
        let u = (i / sides) as f32 / rows as f32;
        if u > base {
            v.attr = HORN;
            tag(v, BILL, (u - base) / ((path.len() - 1) as f32 - base), tangent(path, u));
        }
    }
}

/// Small cream plumes swept back over the brow's core.
fn eyebrow(body: &mut Mesh, detail: MeshQuality, brow: &[Section], s: f32) {
    let rows: Vec<f32> = linspace(0.35, 4.3, 12).collect();
    Tract {
        id: T_BROW + u64::from(s > 0.),
        path: brow,
        rows: &rows,
        count: &|_| 9,
        coat: Coat { crowd: 1., dense: 1., wide: 2.1, long: 7., span: (0.75, 1.), least: 1.1 },
        lift: &|_, _| (0., 0.9),
        length: &|u| curve(u, &[(0.3, 6.), (2., 8.), (4.3, 7.)]),
        colour: &|u, v| rgb(0xffebbb).lerp(rgb(CHIN_CREAM), 0.5 + 0.5 * (7. * u + 3. * v).sin()),
        merge: &|_, _| 0.6,
        // Not on the side that lies in the head.
        keep: &|_, v| s * v.sin() > -0.45,
        drift: &|_| 0.,
    }
    .grow(body, detail);
}

/// A slim, slanted almond with a low raised rim and a dark hollow, lying on the side of the beak.
fn nostril(m: &mut Mesh, s: f32) {
    const AROUND: usize = 24;
    /// From the outside in over the top, then out underneath: `(fraction of the almond, height)`.
    const PROFILE: [(f32, f32); 8] =
        [(1.35, -0.15), (1.05, 0.22), (0.78, 0.45), (0.55, 0.2), (0.02, 0.12), (0.02, -0.5), (0.8, -0.5), (1.3, -0.4)];
    let (u0, v0) = (5.45, s * 0.66 * PI);
    let ring = Ring::new(SKULL, u0);
    // World lengths per unit of `u` and of `v`, in units of radius.
    let per_u = along(SKULL, u0 - 0.1, u0 + 0.1) / 0.2;
    let per_v = ring.point(v0 - 0.05, 0.).distance(ring.point(v0 + 0.05, 0.)) / (0.1 * RADIUS);
    let from = m.vertices.len();
    let mut points = Vec::with_capacity(AROUND * PROFILE.len());
    for i in 0..AROUND {
        let (sin, cos) = (TAU * i as f32 / AROUND as f32).sin_cos();
        for (k, height) in PROFILE {
            // Higher at the back.
            let (a, b) = (2.3 * k * cos, 0.85 * k * sin * sin.abs().sqrt());
            let p = Ring::new(SKULL, u0 + a / per_u).point(v0 + (b - s * 0.3 * a) / per_v, height);
            points.push((p, rgb(if k < 0.6 { 0x15130f } else { BEAK })));
        }
    }
    surface(m, PROFILE.len(), true, &points);
    mark(m, from, HORN);
    let along = tangent(SKULL, u0);
    for v in &mut m.vertices[from..] {
        if v.color == pack_color(rgb(BEAK), 1.) {
            tag(v, BILL, (u0 - 5.05) / 1.95, along);
        }
    }
}

/// Eyeballs with a painted iris, and a lid round each.
fn eyes(balls: &mut Mesh, lids: &mut Mesh) {
    for s in [-1.0f32, 1.] {
        let (centre, axis) = eye_frame(s);
        let from = balls.vertices.len();
        ball(balls, EYE * vec3(1., 1., s), EYE_RADIUS, 32, axis, |a| {
            rgb(match a {
                a if a < 0.44 => 0x0b0708,
                a if a < 0.50 => 0xc9791c,
                a if a < 0.74 => 0xffb231,
                a if a < 0.92 => 0xc9791c,
                _ => 0x2a1a10,
            })
        });
        // The gaze axis goes where feathers carry their shaft (snorm8), for the iris in `surface.wgsl`.
        let [x, y, z] = axis.to_array().map(|c| u32::from((c * 127.).round() as i8 as u8));
        for v in &mut balls.vertices[from..] {
            v.shaft = x | y << 8 | z << 16;
            // Exact: the ring at the pole has only one neighbour, and its tilt would notch the catch light.
            v.normal = (Vec3::from(v.pos) - centre).normalize().to_array();
        }
        lid(lids, s);
    }
}

/// One leg with its foot, and one arm with its hand. Feathered skin goes to `body`, the rest to `m`.
fn limbs(body: &mut Mesh, m: &mut Mesh, s: f32, detail: MeshQuality) {
    let side = u64::from(s > 0.);
    let thigh = thigh_path(s);
    let arm = arm_path(s);
    tube(body, &thigh, 6, 32, SKIN);
    tube(body, &arm, 5, 20, SKIN);
    let outward = |v: f32| (v - s * FRAC_PI_2).cos();
    let green = |_: f32, v: f32| ramp(1. - outward(v), LIMB);

    let flank = |u: f32, v: f32| ramp(1.6, GREEN).lerp(green(u, v), ((u - 0.8) / 1.6).clamp(0., 1.));
    let thigh_length = |u| curve(u, &[(0.4, 36.), (2., 38.), (3.2, 27.), (4.6, 13.)]);
    Tract {
        id: T_THIGH + side,
        path: &thigh,
        rows: &[0.5, 0.85, 1.2, 1.55, 1.9, 2.25, 2.6, 2.95, 3.25, 3.55, 3.8, 4.05, 4.3, 4.5, 4.68],
        count: &|u| {
            if u < 2.8 {
                16
            } else if u < 3.7 {
                14
            } else {
                12
            }
        },
        coat: LEG_COAT,
        lift: &|_, _| (0.3, 3.3),
        length: &thigh_length,
        colour: &flank,
        merge: &|_, _| 0.62,
        // The top of the inner thigh is buried in the belly.
        keep: &|u, v| !(u < 1.5 && outward(v) < -0.45),
        drift: &|_| 0.,
    }
    .grow(body, detail);

    let arm_length = |u| curve(u, &[(0.4, 26.), (1.1, 20.), (1.65, 10.), (1.75, 12.), (2.6, 15.), (4.4, 9.)]);
    Tract {
        id: T_ARM + side,
        path: &arm,
        rows: &[0.5, 0.8, 1.1, 1.4, 1.65, 2., 2.35, 2.65, 2.95, 3.25, 3.55, 3.85, 4.1],
        count: &|u| if u < 2. { 14 } else { 11 },
        coat: ARM_COAT,
        lift: &|_, _| (0.25, 1.5),
        length: &arm_length,
        colour: &green,
        merge: &|_, _| 0.62,
        keep: &|u, v| !(u < 0.9 && outward(v) < -0.5),
        drift: &|_| 0.,
    }
    .grow(body, detail);

    // Long loose feathers from the hip line, sweeping back and down over the top of the thigh.
    Tract {
        id: T_DRAPE + side,
        path: &thigh,
        // Rooted high, inside the flank, so that only the free ends show.
        rows: &[0.25, 0.6, 1.0],
        count: &|_| 20,
        coat: DRAPE_COAT,
        lift: &|_, _| (0.6, 6.8),
        length: &|_| 44.,
        colour: &|u, v| flank(u, v) * 0.9,
        merge: &|_, _| 0.5,
        keep: &|_, v| outward(v) > 0.15,
        drift: &|v| -0.55 * s * (v - s * FRAC_PI_2).cos().max(0.),
    }
    .grow(body, detail);

    let hip = |u, v| !(u < 1.5 && outward(v) < -0.45);
    fill(body, detail, T_HIP + side, &thigh, &[0.08, 0.28], 16, 24., FILL_COAT, &green, &hip);
    fill(body, detail, T_CUFF + side, &thigh, &[4.85, 5.08], 12, 12., FILL_COAT, &green, &|_, _| true);
    let shoulder = |u, v| !(u < 0.9 && outward(v) < -0.5);
    fill(body, detail, T_SHOULDER + side, &arm, &[0.0, 0.04, 0.32], 14, 18., SHOULDER_COAT, &green, &shoulder);
    fill(body, detail, T_ELBOW + side, &arm, &[1.25, 1.52, 1.82, 2.18], 12, 15., FILL_COAT, &green, &|_, _| true);
    // The elbow's crease, where the tract above parts as the arm bends.
    let crease = |_: f32, v: f32| (0.8..2.4).contains(&v.abs());
    fill(body, detail, T_CREASE + side, &arm, &[1.72, 1.95, 2.15], 18, 16., FILL_COAT, &green, &crease);

    // Secondaries on the ulnar edge, longest at the elbow.
    for k in 0..11 {
        // 0 at the elbow to 6 at the wrist.
        let f = 0.6 * k as f32;
        let [x, y, z, w, _] = section(&arm, 2.15 + 0.30 * f);
        let free = Free {
            root: world(vec3(x - 1., y + 0.55 * w, z + 2. * s)),
            dir: vec3(-1.25 + 0.09 * f, -0.48 - 0.05 * f, 0.16 * s),
            normal: vec3(-0.25, 0.25, s),
            sag: 0.10,
            bend: -0.05 * s,
            twist: 0.,
        };
        let colour = rgb(if k % 2 == 1 { 0x137a62 } else { 0x0c6a58 });
        let length = (42. - 3.6 * f) * [1., 0.82, 0.93][k % 3];
        let feather = Plume::new(Class::M, colour, length, 5.6 - 0.3 * f, T_WING + side, k);
        // Some merge, or the pale tips make a comb of them.
        quill(body, detail, free, &Plume { merge: 0.45, tip: 0.5, ..feather });
    }

    foot(m, s, detail);
    hand(m, detail, s, arm[4]);
}

/// Scaled front of the shank and toes, horn behind.
fn scales(_: f32, cos: f32) -> Vec3 {
    rgb(if cos < 0.2 { 0x9a8a6a } else { 0x857757 })
}

/// Broad, blunt, overlapping shields down the front of a shank or the top of a digit (`v = PI` on both), `count`
/// of them evenly from `u = from` to `to`. Each tucks under the one before and shrinks with the limb.
fn scutes(m: &mut Mesh, detail: MeshQuality, path: &[Section], (from, to): (f32, f32), count: usize) {
    let step = along(path, from, to) / count as f32;
    let mut u = from;
    for k in 0..count {
        let width = 1.2 * Ring::new(path, u).h;
        let f = Plume::new(Class::M, rgb(0xb5a684), 1.55 * step, width, T_SCUTE, k);
        let f = Plume { scute: true, point: 0.35, ..f };
        // Domed by no more than about half a radius, however broad.
        let lie = Lie { camber: 0.35 / width, thick: 0.25 / width, ..Lie::new(u, PI, (0., 0.45), 0., 0.) };
        contour(m, detail, path, lie, &f);
        u += 0.1 * step / along(path, u, u + 0.1).max(0.1);
    }
}

fn foot(m: &mut Mesh, s: f32, detail: MeshQuality) {
    let d = stride(s);
    let z = s * 26.;
    let f = 246. + 1.5 * d;
    let shank = [
        [254. + d, 372., s * 27., 0., 0.],
        [251. + d, 383., s * 27., 9.2, 8.6],
        [250. + 1.08 * d, 393., s * 26.8, 7.2, 6.8],
        [247.5 + 1.25 * d, 411., s * 26.5, 6., 5.6],
        [f, 431., s * 26., 7., 7.5],
        [f, 442., s * 26., 0., 0.],
    ];
    skin_loft(m, &shank, 8, 20);
    scutes(m, detail, &shank, (1.25, 3.85), 11);
    let f0 = f - 1.;
    for (dx, dz) in [(27., -11.), (35., 1.5), (25., 12.)] {
        let zz = z + s * dz;
        // It starts inside the shank; knuckles and pads swell at the joints.
        let toe = [
            [f0 - 2., 435., z, 0., 0.],
            [f0 + 2., 438., z + 0.25 * s * dz, 6.4, 5.9],
            [f0 + 0.32 * dx, 442.4, z + 0.62 * s * dz, 6., 5.3],
            [f0 + 0.50 * dx, 442., z + 0.78 * s * dz, 3.8, 3.8],
            [f0 + 0.68 * dx, 443.6, z + 0.90 * s * dz, 5.1, 4.5],
            [f0 + 0.84 * dx, 443.7, z + 0.98 * s * dz, 3.2, 3.2],
            [f0 + dx, 444.2, zz, 4.4, 3.7],
            [f0 + dx + 3.5, 444.5, zz, 0., 0.],
        ];
        skin_loft(m, &toe, 6, 16);
        scutes(m, detail, &toe, (1.45, 5.5), 6);
        let e = f0 + dx;
        let claw_path = [
            [e - 3., 444.5, zz, 0., 0.],
            [e + 1., 443., zz, 3., 2.35],
            [e + 6., 441.7, zz + 0.03 * s * dz, 2.6, 1.85],
            [e + 10.5, 443.2, zz + 0.05 * s * dz, 1.7, 1.15],
            [e + 13.2, 446., zz + 0.06 * s * dz, 0.85, 0.6],
            [e + 13.9, 449.4, zz + 0.065 * s * dz, 0., 0.],
        ];
        claw(m, &claw_path, FOOT_HORN, 1.35);
    }
    let hallux = [
        [f0, 427., z - 2. * s, 0., 0.],
        [f0 - 5.5, 432., z - 7. * s, 3.5, 3.3],
        [f0 - 10., 438., z - 9. * s, 3., 2.7],
        [f0 - 11.5, 441., z - 9.5 * s, 0., 0.],
    ];
    skin_loft(m, &hallux, 6, 12);
    scutes(m, detail, &hallux, (1., 2.), 2);
    let claw_path = [
        [f0 - 9., 436.5, z - 9. * s, 0., 0.],
        [f0 - 11.5, 439.8, z - 9.4 * s, 2.2, 1.75],
        [f0 - 13.6, 443.8, z - 9.9 * s, 1.5, 1.1],
        [f0 - 13.6, 447., z - 10.2 * s, 0.8, 0.6],
        [f0 - 11.8, 448.8, z - 10.3 * s, 0., 0.],
    ];
    claw(m, &claw_path, FOOT_HORN, 1.3);
}

fn hand(m: &mut Mesh, detail: MeshQuality, s: f32, [wx, wy, wz, ..]: Section) {
    let palm = [
        [wx - 6., wy - 4., wz, 0., 0.],
        [wx - 1., wy + 0.5, wz, 4.9, 5.],
        [wx + 5., wy + 5.5, wz, 5.2, 5.4],
        [wx + 8., wy + 9., wz, 0., 0.],
    ];
    skin_loft(m, &palm, 5, 16);
    // Digits from the outer edge (-1) to the thumb (1), which lies towards the body and a little ahead. Everything
    // sideways goes through `s`, so that the left hand mirrors the right.
    for inner in [-1_f32, 0., 1.] {
        let (x, y) = (wx + 5. + 1.8 * inner, wy + 5.);
        let l = if inner > 0. { 0.82 } else { 1.1 + 0.12 * inner };
        // Sideways at `t` along the digit (0 knuckle, 1 claw): the digits spread, and the hand turns in slightly.
        let z = |t: f32| wz - s * (inner * (3.4 + 2.4 * t) + 1.6 * t);
        // It starts inside the palm, carries on the forearm's line and curls down.
        let finger = [
            [x - 3., y - 3., wz - s * 1.6 * inner, 0., 0.],
            [x + 2., y + 1.5, z(0.), 2.7, 2.4],
            [x + 8. * l, y + 6. * l, z(0.3), 1.75, 1.65],
            [x + 11.2 * l, y + 9.8 * l, z(0.5), 2.4, 2.1],
            [x + 13. * l, y + 15. * l, z(0.72), 2.05, 1.8],
            [x + 13.3 * l, y + 17. * l, z(0.78), 0., 0.],
        ];
        skin_loft(m, &finger, 6, 12);
        scutes(m, detail, &finger, (1.3, 3.8), 3);
        let claw_path = [
            [x + 12.6 * l, y + 12.6 * l, z(0.64), 0., 0.],
            [x + 13.2 * l, y + 15.8 * l, z(0.74), 1.75, 1.35],
            [x + 13.2 * l, y + 20.6 * l, z(0.86), 1.45, 1.05],
            [x + 11.4 * l, y + 24.6 * l, z(0.95), 0.8, 0.55],
            [x + 8.4 * l, y + 26.4 * l, z(1.), 0., 0.],
        ];
        claw(m, &claw_path, HAND_HORN, 1.25);
    }
}

/// Generates the feathered mascot and its smooth details separately.
#[must_use]
pub(super) fn meshes(detail: MeshQuality) -> MooseMeshes {
    let mut model = MooseMeshes::default();
    plumage(&mut model.body, detail);
    head_at(&mut model.body, &mut model.antlers, detail);
    eyes(&mut model.eyes, &mut model.lids);
    for s in [-1., 1.] {
        limbs(&mut model.body, &mut model.antlers, s, detail);
    }
    model
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: MeshQuality = MeshQuality::Low;

    /// World position back to the logo's coordinates.
    fn logo(v: &Vertex) -> Vec3 {
        Vec3::from(v.pos) / vec3(0.0083, -0.0063, 0.0075) + vec3(244., 452., 0.)
    }

    fn channels(v: &Vertex) -> [f32; 3] {
        let [r, g, b, _] = v.color.to_le_bytes();
        [r, g, b].map(f32::from)
    }

    // Ratios, not brightness: feathers are shaded darker at the root.
    fn green(v: &Vertex) -> bool {
        let [r, g, _] = channels(v);
        r < 0.7 * g
    }

    fn pale(v: &Vertex) -> bool {
        let [r, g, b] = channels(v);
        r > 0.8 * g && b > 0.45 * r
    }

    fn nearest_feather(m: &Mesh, p: Vec3) -> (f32, &Vertex) {
        m.vertices
            .iter()
            .filter(|v| v.attr >= 1.)
            .map(|v| (logo(v).distance(p), v))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .expect("feather vertices")
    }

    fn limb(s: f32) -> Mesh {
        let (mut body, mut details) = (Mesh::default(), Mesh::default());
        limbs(&mut body, &mut details, s, LOW);
        body
    }

    fn torso() -> Mesh {
        let mut m = Mesh::default();
        plumage(&mut m, LOW);
        m
    }

    #[test]
    fn thighs_and_shins_are_unmarked_green() {
        for s in [-1., 1.] {
            // Above y = 225 are the gold shoulder feathers.
            let marked = limb(s).vertices.iter().filter(|v| logo(v).y > 225. && !green(v)).count();
            assert_eq!(marked, 0, "side {s}");
        }
    }

    #[test]
    fn tail_is_unmarked_green() {
        let body = torso();
        let tail: Vec<_> = body.vertices.iter().filter(|v| logo(v).x < 215.).collect();
        assert!(tail.len() > 100);
        assert_eq!(tail.iter().filter(|v| !green(v)).count(), 0);
    }

    #[test]
    fn crest_is_gold() {
        let (mut body, mut details) = (Mesh::default(), Mesh::default());
        head(&mut body, &mut details);
        let crest: Vec<_> = details.vertices.iter().filter(|v| logo(v).y < 55.).collect();
        assert!(!crest.is_empty());
        for v in crest {
            let [r, g, b] = channels(v);
            assert!(r > 1.1 * g && g > 1.5 * b, "{r} {g} {b}");
        }
    }

    #[test]
    fn throat_is_cream() {
        let body = torso();
        for u in [1.5, 2.5, 3.5, 4.5] {
            let (_, v) = nearest_feather(&body, skin(NECK, u, PI, 4.));
            assert!(pale(v), "u {u}: {:?}", channels(v));
        }
    }

    #[test]
    fn belly_is_cream_and_tail_underside_green_under_feathers() {
        let body = torso();
        for u in [2., 2.5, 3., 3.8, 4.2, 5.5, 6.5, 8.] {
            let (distance, v) = nearest_feather(&body, skin(BACK, u, PI, 3.));
            assert!(distance < 14., "bare underside at u {u}: {distance}");
            assert!(if u < 3.5 { pale(v) } else { green(v) }, "u {u}: {:?}", channels(v));
        }
        // Behind the legs nothing pale may show, feathers or skin, out to the flanks.
        for u in [4., 4.4, 5.] {
            for around in [PI - 0.7, PI, PI + 0.7] {
                let p = skin(BACK, u, around, 3.);
                let marked = body.vertices.iter().filter(|v| logo(v).distance(p) < 10. && pale(v)).count();
                assert_eq!(marked, 0, "u {u}, angle {around}");
            }
        }
    }

    #[test]
    fn legs_are_feathered_all_round_down_to_the_ankle() {
        for s in [-1., 1.] {
            let body = limb(s);
            for u in [3., 3.8, 4.5] {
                for i in 0..8 {
                    let v = TAU * i as f32 / 8.;
                    let (distance, _) = nearest_feather(&body, skin(&thigh_path(s), u, v, 2.));
                    assert!(distance < 11., "bare leg {s} at u {u}, angle {v}: {distance}");
                }
            }
        }
    }

    /// The two hands are mirror images: digits that lean the same way on both sides look broken.
    #[test]
    fn the_hands_mirror_each_other() {
        let points = |s: f32| {
            let mut m = Mesh::default();
            hand(&mut m, LOW, s, [380., 270., s * 36., 5., 5.]);
            m.vertices.iter().map(|v| Vec3::from(v.pos)).collect::<Vec<_>>()
        };
        let (left, right) = (points(1.), points(-1.));
        assert_eq!(left.len(), right.len());
        let far = |from: &[Vec3], to: &[Vec3]| {
            from.iter()
                .map(|p| to.iter().map(|q| p.distance(vec3(q.x, q.y, -q.z))).fold(f32::MAX, f32::min))
                .fold(0., f32::max)
        };
        // Rings are sampled the same way round on both sides, so the vertices need not match exactly.
        let off = far(&left, &right).max(far(&right, &left));
        assert!(off < 0.012, "the hands differ by {off} m");
    }

    #[test]
    fn arms_are_feathered_and_stay_green() {
        for s in [-1., 1.] {
            let body = limb(s);
            for (u, around) in [(1.5, s * PI / 2.), (2.6, s * PI / 2.), (2.6, 0.), (2.6, PI)] {
                let (distance, v) = nearest_feather(&body, skin(&arm_path(s), u, around, 2.));
                assert!(distance < 9., "bare arm {s} at u {u}, angle {around}: {distance}");
                assert!(green(v));
            }
        }
    }

    /// The strand simulation collides with the capsules, so they have to stay under the skin.
    #[test]
    fn spine_capsules_lie_inside_the_back_or_the_neck() {
        let slices: Vec<(Vec3, Vec3, Ring)> = [BACK, NECK]
            .into_iter()
            .flat_map(|path| {
                (0..=(path.len() - 1) * 200).map(move |i| {
                    let u = i as f32 / 200.;
                    let ring = Ring::new(path, u);
                    let tangent = world(Ring::new(path, u + 0.01).centre) - world(Ring::new(path, u - 0.01).centre);
                    (world(ring.centre), tangent.normalize_or_zero(), ring)
                })
            })
            .collect();
        let inside = |p: Vec3| {
            slices.iter().any(|(centre, tangent, ring)| {
                let r = p - *centre;
                let side = r.dot(ring.lateral) / (ring.w.max(0.5) * RADIUS);
                r.dot(*tangent).abs() < 0.012 && side.hypot(r.z / (ring.h.max(0.5) * RADIUS)) <= 1.
            })
        };
        for (i, (a, b)) in SPINE_CAPSULES.into_iter().enumerate() {
            let [ax, ay, az, radius] = a;
            let [bx, by, bz, _] = b;
            let (a, b) = (vec3(ax, ay, az), vec3(bx, by, bz));
            let axis = (b - a).normalize();
            let (e1, e2) = axis.any_orthonormal_pair();
            for step in 0..=8 {
                let centre = a.lerp(b, step as f32 / 8.);
                assert!(inside(centre), "capsule {i} step {step}: centre");
                for k in 0..16 {
                    let angle = TAU * k as f32 / 16.;
                    let p = centre + (e1 * angle.cos() + e2 * angle.sin()) * radius;
                    assert!(inside(p), "capsule {i} step {step} angle {k}: {p:?}");
                }
            }
        }
    }

    #[test]
    fn each_foot_occluder_lies_in_its_foot() {
        let m = meshes(LOW);
        for (a, b) in [FLOOR_OCCLUDERS[0], FLOOR_OCCLUDERS[1]] {
            let side = a[2].signum();
            let (mut lo, mut hi) = (Vec3::MAX, Vec3::MIN);
            for p in [&m.body, &m.antlers, &m.hooves].into_iter().flat_map(|x| &x.vertices).map(|v| Vec3::from(v.pos)) {
                if p.y < 0.12 && p.z * side > 0.0 {
                    (lo, hi) = (lo.min(p), hi.max(p));
                }
            }
            for end in [a, b] {
                let p = vec3(end[0], end[1], end[2]);
                assert!(p.cmpge(lo).all() && p.cmple(hi).all(), "{p} outside {lo} .. {hi}");
            }
        }
    }
}
