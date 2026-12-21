//! The bull moose as signed-distance fields, built from the primitives of
//! `docs/MOOSE_BENCH_CONCEPT.md` section 3, posed as in section 4.
//!
//! Coordinates: metres, `+X` toward the nose, `+Y` up, `+Z` the animal's left, ground `y = 0`.
//! Distances are negative inside. The body, the antlers, the hooves and the eyes are separate
//! fields (they become separate meshes with separate materials).

use super::rng::{MASTER_SEED, Pcg32};
use glam::{Mat3, Mat4, Quat, Vec2, Vec3};

/// Polynomial smooth minimum (Inigo Quilez) with blend width `k`.
#[must_use]
pub fn smin(a: f32, b: f32, k: f32) -> f32 {
    if k <= 0.0 {
        return a.min(b);
    }
    let h = (k - (a - b).abs()).max(0.0) / k;
    a.min(b) - h * h * k * 0.25
}

/// Polynomial smooth maximum.
#[must_use]
pub fn smax(a: f32, b: f32, k: f32) -> f32 {
    -smin(-a, -b, k)
}

/// A primitive shape in its own local frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    /// Ellipsoid centred at the local origin with these radii.
    Ellipsoid {
        /// Semi-axes.
        radii: Vec3,
    },
    /// A dished ellipsoid plate: the ellipsoid `radii`, bent so the outer half (`+Z` of the local frame)
    /// curls toward local `+Y` by `curl * z^2`. Used for the antler palms.
    Dish {
        /// Semi-axes of the flat plate.
        radii: Vec3,
        /// Curl coefficient in 1/m: the plate surface rises by `curl * z^2` for `z > 0`.
        curl: f32,
    },
    /// Tapered capsule ("round cone") from `a` (radius `ra`) to `b` (radius `rb`).
    Capsule {
        /// Start point.
        a: Vec3,
        /// End point.
        b: Vec3,
        /// Radius at `a`.
        ra: f32,
        /// Radius at `b`.
        rb: f32,
    },
}

/// A posed primitive: a [`Shape`] plus the inverse of its world transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prim {
    /// Local shape.
    pub shape: Shape,
    /// World-to-local transform (the inverse of the pose).
    pub inv: Mat4,
    /// Non-uniform scale of local Z (1 = none). The distance is scaled by this factor, which is
    /// conservative for factors below 1.
    pub zscale: f32,
}

fn sd_round_cone(p: Vec3, a: Vec3, b: Vec3, r1: f32, r2: f32) -> f32 {
    let ba = b - a;
    let l2 = ba.dot(ba);
    let rr = r1 - r2;
    let a2 = l2 - rr * rr;
    let il2 = 1.0 / l2;
    let pa = p - a;
    let y = pa.dot(ba);
    let z = y - l2;
    let x2 = (pa * l2 - ba * y).length_squared();
    let y2 = y * y * l2;
    let z2 = z * z * l2;
    let k = rr.signum() * rr * rr * x2;
    if z.signum() * a2 * z2 > k {
        return (x2 + z2).sqrt() * il2 - r2;
    }
    if y.signum() * a2 * y2 < k {
        return (x2 + y2).sqrt() * il2 - r1;
    }
    ((x2 * a2 * il2).sqrt() + y * rr) * il2 - r1
}

/// Distance to a plate bent by `curl * z^2` on its `z > 0` half. The warp is a shear along local Y, whose
/// gradient magnitude is at most `sqrt(1 + (2 * curl * rz)^2)`; dividing by that bound keeps the result a
/// conservative distance, which the mesher's block culling relies on.
fn sd_dish(p: Vec3, r: Vec3, curl: f32) -> f32 {
    let zc = p.z.clamp(0.0, r.z * 1.2);
    let q = Vec3::new(p.x, p.y - curl * zc * zc, p.z);
    let slope = 2.0 * curl.abs() * r.z * 1.2;
    sd_ellipsoid(q, r) / (1.0 + slope * slope).sqrt()
}

fn sd_ellipsoid(p: Vec3, r: Vec3) -> f32 {
    let k0 = (p / r).length();
    let k1 = (p / (r * r)).length();
    if k1 < 1e-9 { -r.min_element() } else { k0 * (k0 - 1.0) / k1 }
}

impl Prim {
    /// An ellipsoid at `c` with radii `r`, in the world frame.
    #[must_use]
    pub fn ellipsoid(c: Vec3, r: Vec3) -> Self {
        Self { shape: Shape::Ellipsoid { radii: r }, inv: Mat4::from_translation(-c), zscale: 1.0 }
    }

    /// A dished plate (see [`Shape::Dish`]) at `c` in the world frame.
    #[must_use]
    pub fn dish(c: Vec3, r: Vec3, curl: f32) -> Self {
        Self { shape: Shape::Dish { radii: r, curl }, inv: Mat4::from_translation(-c), zscale: 1.0 }
    }

    /// A sphere.
    #[must_use]
    pub fn sphere(c: Vec3, r: f32) -> Self {
        Self::ellipsoid(c, Vec3::splat(r))
    }

    /// A tapered capsule in the world frame.
    #[must_use]
    pub fn capsule(a: Vec3, b: Vec3, ra: f32, rb: f32) -> Self {
        Self { shape: Shape::Capsule { a, b, ra, rb }, inv: Mat4::IDENTITY, zscale: 1.0 }
    }

    /// Applies a further world transform (pose) after the primitive's own placement.
    #[must_use]
    pub fn posed(mut self, pose: Mat4) -> Self {
        self.inv *= pose.inverse();
        self
    }

    /// Rotates an ellipsoid about its own centre `c` (call before [`Prim::posed`]).
    #[must_use]
    pub fn rotated_about(mut self, c: Vec3, rot: Quat) -> Self {
        let m = Mat4::from_translation(c) * Mat4::from_quat(rot) * Mat4::from_translation(-c);
        self.inv *= m.inverse();
        self
    }

    /// Scales local Z about the plane `z = 0` of the primitive's frame by `s`.
    #[must_use]
    pub fn with_zscale(mut self, s: f32) -> Self {
        self.zscale = s;
        self
    }

    /// Signed distance from `p` (world space).
    #[must_use]
    pub fn distance(&self, p: Vec3) -> f32 {
        let mut q = self.inv.transform_point3(p);
        if (self.zscale - 1.0).abs() > f32::EPSILON {
            q.z /= self.zscale;
        }
        let d = match self.shape {
            Shape::Ellipsoid { radii } => sd_ellipsoid(q, radii),
            Shape::Dish { radii, curl } => sd_dish(q, radii, curl),
            Shape::Capsule { a, b, ra, rb } => sd_round_cone(q, a, b, ra, rb),
        };
        d * self.zscale.min(1.0)
    }
}

/// Pose parameters from concept section 4.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    /// Head yaw toward the animal's left, degrees.
    pub head_yaw_deg: f32,
    /// Head pitch down, degrees.
    pub head_pitch_deg: f32,
    /// Near (left) fore leg forward offset, metres.
    pub left_fore_forward: f32,
    /// Off (right) hind leg backward offset, metres.
    pub right_hind_back: f32,
    /// Extra forward rotation of the left ear, degrees.
    pub left_ear_forward_deg: f32,
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            head_yaw_deg: 8.0,
            head_pitch_deg: 4.0,
            left_fore_forward: 0.06,
            right_hind_back: 0.08,
            left_ear_forward_deg: 10.0,
        }
    }
}

/// Soft-mask regions of the coat (concept section 5 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    /// Body and flanks.
    Body,
    /// Withers hump and top of neck.
    Mane,
    /// Hanging bell.
    Bell,
    /// Belly and brisket.
    Belly,
    /// Rump and upper thighs.
    Rump,
    /// Lower legs ("stockings").
    LowerLegs,
    /// Face and muzzle.
    Face,
    /// Ears.
    Ears,
}

impl Region {
    /// Every region, in table order.
    pub const ALL: [Self; 8] =
        [Self::Body, Self::Mane, Self::Bell, Self::Belly, Self::Rump, Self::LowerLegs, Self::Face, Self::Ears];
}

/// One collision capsule for the fur simulation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Collider {
    /// Start point (rest pose).
    pub a: Vec3,
    /// End point.
    pub b: Vec3,
    /// Radius.
    pub r: f32,
}

/// Key points of the posed head (see [`MooseModel::head_landmarks`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadLandmarks {
    /// Back of the skull (neck junction).
    pub skull_back: Vec3,
    /// Front of the skull, where the muzzle starts.
    pub skull_front: Vec3,
    /// End of the muzzle capsule (the nose bulb sits just beyond).
    pub muzzle_end: Vec3,
    /// Centre of the wet patch on the nose.
    pub nose_tip: Vec3,
    /// Where the bell leaves the throat.
    pub bell_root: Vec3,
    /// Free end of the bell capsule (its hair hangs further).
    pub bell_tip: Vec3,
}

/// The complete posed moose.
#[derive(Debug, Clone)]
pub struct MooseModel {
    torso: Vec<Prim>,
    neck: Prim,
    head: Vec<Prim>,
    bell: Prim,
    ears: Vec<Prim>,
    legs: Vec<Vec<Prim>>,
    nostrils: Vec<Prim>,
    withers: Prim,
    hind: Prim,
    nose: Vec<Prim>,
    antler_parts: Vec<Prim>,
    antler_burr: [Vec3; 2],
    hoof_parts: Vec<Prim>,
    /// Eye centres in world space, left then right.
    pub eye_centres: [Vec3; 2],
    /// Eye radius.
    pub eye_radius: f32,
    /// Head pose matrix (applied to head parts, eyes and antlers).
    pub head_pose: Mat4,
    /// Foot contact centres (toe pivot), used to place hooves: fore-left, fore-right, hind-left, hind-right.
    pub feet: [Vec3; 4],
    colliders: Vec<Collider>,
}

const K_BODY: f32 = 0.08;
const K_LIMB: f32 = 0.04;
const K_ANTLER: f32 = 0.02;

const fn v(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3::new(x, y, z)
}

// Head landmarks in the unposed head frame (the head pose is applied on top). Everything that has to stay
// on the face when the head is reshaped (nostrils, wet nose, eyes, collision capsules) derives from these.
/// Back of the skull (neck junction).
const SKULL_A: Vec3 = v(1.30, 1.80, 0.0);
/// Front of the skull / start of the muzzle.
const SKULL_B: Vec3 = v(1.58, 1.72, 0.0);
/// End of the muzzle capsule (the nose bulb sits just beyond it). With the 4 degree head pitch the muzzle
/// line runs about 25 degrees below horizontal (art direction note 2).
const MUZZLE_B: Vec3 = v(2.06, 1.54, 0.0);
/// Centre of the bulbous nose.
const NOSE_C: Vec3 = v(2.15, 1.49, 0.0);
/// Nose radii.
const NOSE_R: Vec3 = v(0.15, 0.135, 0.14);
/// Centre of the bare wet patch between the nostrils (on the nose front).
const NOSE_TIP: Vec3 = v(2.265, 1.49, 0.0);
/// Nostril centre offset in Z (each side).
const NOSTRIL_Z: f32 = 0.065;
/// Lower jaw start and end: it ends well behind the nose so the upper lip overhangs it.
const JAW_A: Vec3 = v(1.40, 1.62, 0.0);
const JAW_B: Vec3 = v(1.92, 1.43, 0.0);
/// Bell: a short thin tassel hanging from the throat, about 22 cm long.
const BELL_A: Vec3 = v(1.42, 1.50, 0.0);
const BELL_B: Vec3 = v(1.43, 1.28, 0.0);

// Leg landmarks (unposed). Knees and hocks sit a little higher than the first draft so the cannon bones are
// longer, and the pasterns end above the ground so the hooves show below the fur.
const FORE_KNEE: Vec3 = v(0.55, 0.62, 0.0);
const FORE_FETLOCK: Vec3 = v(0.56, 0.17, 0.0);
const FORE_COFFIN: Vec3 = v(0.60, 0.10, 0.0);
const HIND_HOCK: Vec3 = v(-1.04, 0.68, 0.0);
const HIND_FETLOCK: Vec3 = v(-0.96, 0.17, 0.0);
const HIND_COFFIN: Vec3 = v(-0.91, 0.10, 0.0);

impl Default for MooseModel {
    fn default() -> Self {
        Self::new(&Pose::default())
    }
}

impl MooseModel {
    /// Builds the posed moose.
    #[must_use]
    pub fn new(pose: &Pose) -> Self {
        // Head pose: rotate about the neck/skull junction.
        let pivot = v(1.30, 1.78, 0.0);
        let head_pose = Mat4::from_translation(pivot)
            * Mat4::from_rotation_y((-pose.head_yaw_deg).to_radians())
            * Mat4::from_rotation_z((-pose.head_pitch_deg).to_radians())
            * Mat4::from_translation(-pivot);

        let torso = vec![
            Prim::ellipsoid(v(0.35, 1.45, 0.0), v(0.62, 0.50, 0.36)),
            Prim::ellipsoid(v(0.50, 1.86, 0.0), v(0.38, 0.24, 0.20)),
            Prim::ellipsoid(v(-0.25, 1.38, 0.0), v(0.62, 0.42, 0.36)),
            Prim::ellipsoid(v(-0.85, 1.42, 0.0), v(0.42, 0.40, 0.33)),
            Prim::capsule(v(-1.25, 1.55, 0.0), v(-1.33, 1.40, 0.0), 0.045, 0.03),
        ];
        let neck = Prim::capsule(v(0.80, 1.62, 0.0), v(1.30, 1.78, 0.0), 0.27, 0.19);
        let withers = torso[1];
        let hind = torso[3];

        let hp = |p: Prim| p.posed(head_pose);
        let mut head = vec![
            hp(Prim::capsule(SKULL_A, SKULL_B, 0.17, 0.14)),
            hp(Prim::capsule(SKULL_B, MUZZLE_B, 0.14, 0.105)),
            hp(Prim::ellipsoid(NOSE_C, NOSE_R)),
            hp(Prim::capsule(JAW_A, JAW_B, 0.085, 0.055)),
        ];
        let nose = vec![head[2]];
        for s in [-1.0f32, 1.0] {
            head.push(hp(Prim::ellipsoid(v(1.46, 1.86, 0.11 * s), v(0.07, 0.04, 0.05))));
        }
        let bell = hp(Prim::capsule(BELL_A, BELL_B, 0.035, 0.016).with_zscale(0.6));
        // Ears: rolled 30 deg outward, 15 deg back; the left ear 10 deg further forward.
        let mut ears = Vec::new();
        for s in [-1.0f32, 1.0] {
            let c = v(1.22, 1.98, 0.17 * s);
            let back = if s > 0.0 { 15.0 - pose.left_ear_forward_deg } else { 15.0 };
            let rot = Quat::from_rotation_z(back.to_radians()) * Quat::from_rotation_x((-30.0f32 * s).to_radians());
            ears.push(hp(Prim::ellipsoid(c, v(0.05, 0.14, 0.07)).rotated_about(c, rot)));
        }
        let nostrils: Vec<Prim> = [-1.0f32, 1.0]
            .iter()
            .map(|&s| {
                hp(Prim::ellipsoid(NOSE_TIP - v(0.01, 0.0, 0.0) + v(0.0, 0.0, NOSTRIL_Z * s), v(0.035, 0.022, 0.03)))
            })
            .collect();

        // Legs: index 0 fore-left, 1 fore-right, 2 hind-left, 3 hind-right.
        let mut legs = Vec::new();
        let mut feet = [Vec3::ZERO; 4];
        for (i, (fore, s)) in [(true, 1.0f32), (true, -1.0), (false, 1.0), (false, -1.0)].into_iter().enumerate() {
            let shift = if fore && s > 0.0 {
                Mat4::from_translation(v(pose.left_fore_forward, 0.0, 0.0))
            } else if !fore && s < 0.0 {
                Mat4::from_translation(v(-pose.right_hind_back, 0.0, 0.0))
            } else {
                Mat4::IDENTITY
            };
            let z = if fore { 0.22 * s } else { 0.24 * s };
            let prims: Vec<Prim> = if fore {
                let at = |p: Vec3| v(p.x, p.y, z);
                vec![
                    Prim::capsule(v(0.55, 1.30, z), v(0.52, 0.98, z), 0.15, 0.085),
                    Prim::capsule(v(0.52, 0.98, z), at(FORE_KNEE), 0.072, 0.05),
                    Prim::sphere(at(FORE_KNEE), 0.074),
                    Prim::capsule(at(FORE_KNEE), at(FORE_FETLOCK), 0.044, 0.036),
                    Prim::capsule(at(FORE_FETLOCK), at(FORE_COFFIN), 0.042, 0.042),
                ]
            } else {
                let at = |p: Vec3| v(p.x, p.y, z);
                vec![
                    Prim::capsule(v(-0.85, 1.35, z), v(-0.78, 0.97, z), 0.22, 0.11),
                    Prim::capsule(v(-0.78, 0.97, z), at(HIND_HOCK), 0.10, 0.052),
                    Prim::sphere(at(HIND_HOCK), 0.080),
                    Prim::capsule(at(HIND_HOCK), at(HIND_FETLOCK), 0.046, 0.036),
                    Prim::capsule(at(HIND_FETLOCK), at(HIND_COFFIN), 0.042, 0.042),
                ]
            };
            feet[i] = shift.transform_point3(if fore { v(FORE_COFFIN.x, 0.0, z) } else { v(HIND_COFFIN.x, 0.0, z) });
            legs.push(prims.into_iter().map(|p| p.posed(shift)).collect());
        }

        // Fur-collision capsules from the (posed) body primitives. Ellipsoids are replaced by
        // inscribed capsules so hair is never pushed out of a place it is allowed to be.
        let mut colliders = Vec::new();
        let torso_caps = [
            (v(0.35, 1.45, 0.0), v(0.62, 0.50, 0.36)),
            (v(-0.25, 1.38, 0.0), v(0.62, 0.42, 0.36)),
            (v(-0.85, 1.42, 0.0), v(0.42, 0.40, 0.33)),
            (v(0.50, 1.86, 0.0), v(0.38, 0.24, 0.20)),
        ];
        for (c, r) in torso_caps {
            let rad = r.z.min(r.y) * 0.92;
            let half = (r.x - rad).max(0.0) * 0.9;
            colliders.push(Collider { a: c - v(half, 0.0, 0.0), b: c + v(half, 0.0, 0.0), r: rad });
        }
        colliders.push(Collider { a: v(0.80, 1.62, 0.0), b: v(1.30, 1.78, 0.0), r: 0.19 });
        let hpt = |p: Vec3| head_pose.transform_point3(p);
        colliders.push(Collider { a: hpt(SKULL_A), b: hpt(SKULL_B), r: 0.13 });
        colliders.push(Collider { a: hpt(SKULL_B), b: hpt(MUZZLE_B), r: 0.11 });
        for i in 0..4 {
            let fore = i < 2;
            let shift_x = match (fore, i) {
                (true, 0) => pose.left_fore_forward,
                (false, 3) => -pose.right_hind_back,
                _ => 0.0,
            };
            let z = if fore { 0.22 } else { 0.24 } * if i % 2 == 0 { 1.0 } else { -1.0 };
            let segs: &[(Vec3, Vec3, f32)] = if fore {
                &[
                    (v(0.55, 1.30, z), v(0.52, 0.98, z), 0.085),
                    (v(0.52, 0.98, z), v(FORE_FETLOCK.x, FORE_FETLOCK.y, z), 0.045),
                ]
            } else {
                &[
                    (v(-0.85, 1.35, z), v(-0.78, 0.97, z), 0.11),
                    (v(-0.78, 0.97, z), v(HIND_FETLOCK.x, HIND_FETLOCK.y, z), 0.05),
                ]
            };
            for &(a, b, r) in segs {
                colliders.push(Collider { a: a + v(shift_x, 0.0, 0.0), b: b + v(shift_x, 0.0, 0.0), r });
            }
        }

        // The eyes sit a little forward on the cheek (x = 1.52, where the skull narrows toward the muzzle) with their
        // centres on the skin surface (half exposed), so that both stay visible in a near head-on view.
        let eye_centres = [v(1.52, 1.78, 0.155), v(1.52, 1.78, -0.155)].map(|p| head_pose.transform_point3(p));

        let (antler_parts, antler_burr) = build_antlers(&head_pose);
        let hoof_parts = build_hooves(&feet);

        Self {
            torso,
            neck,
            head,
            bell,
            ears,
            legs,
            nostrils,
            withers,
            hind,
            nose,
            antler_parts,
            antler_burr,
            hoof_parts,
            eye_centres,
            eye_radius: 0.028,
            head_pose,
            feet,
            colliders,
        }
    }

    /// Fur-collision capsules.
    #[must_use]
    pub fn colliders(&self) -> &[Collider] {
        &self.colliders
    }

    /// Signed distance to the furred body (torso, neck, head, ears, bell, legs), nostrils carved out.
    #[must_use]
    pub fn body_distance(&self, p: Vec3) -> f32 {
        let mut d = f32::MAX;
        for pr in &self.torso {
            d = smin(d, pr.distance(p), K_BODY);
        }
        d = smin(d, self.neck.distance(p), K_BODY);
        for pr in &self.head {
            d = smin(d, pr.distance(p), K_BODY);
        }
        d = smin(d, self.bell.distance(p), K_BODY);
        for pr in &self.ears {
            d = smin(d, pr.distance(p), K_BODY * 0.5);
        }
        for leg in &self.legs {
            let mut dl = f32::MAX;
            for pr in leg {
                dl = smin(dl, pr.distance(p), K_LIMB);
            }
            d = smin(d, dl, K_LIMB);
        }
        for n in &self.nostrils {
            d = smax(d, -n.distance(p), 0.01);
        }
        d
    }

    /// Signed distance to both antlers.
    #[must_use]
    pub fn antler_distance(&self, p: Vec3) -> f32 {
        let mut d = f32::MAX;
        for pr in &self.antler_parts {
            d = smin(d, pr.distance(p), K_ANTLER);
        }
        d
    }

    /// Signed distance to the hooves and dewclaws.
    #[must_use]
    pub fn hoof_distance(&self, p: Vec3) -> f32 {
        let mut d = f32::MAX;
        for pr in &self.hoof_parts {
            d = smin(d, pr.distance(p), 0.006);
        }
        // Flat sole on the floor.
        smax(d, -p.y, 0.004)
    }

    /// Bounding box of the furred body (generous).
    #[must_use]
    pub fn body_bounds(&self) -> (Vec3, Vec3) {
        (v(-1.45, 0.0, -0.55), v(2.45, 2.30, 0.55))
    }

    /// Bounding box of the antlers (generous).
    #[must_use]
    pub fn antler_bounds(&self) -> (Vec3, Vec3) {
        (v(0.1, 1.7, -1.5), v(2.1, 3.3, 1.5))
    }

    /// Bounding boxes of the four feet (min, max), generous.
    #[must_use]
    pub fn hoof_bounds(&self) -> Vec<(Vec3, Vec3)> {
        self.feet.iter().map(|f| (*f + v(-0.12, -0.002, -0.11), *f + v(0.14, 0.13, 0.11))).collect()
    }

    /// Burr (antler base) points, left then right, used to colour antlers from dark base to pale tips.
    #[must_use]
    pub fn antler_burrs(&self) -> [Vec3; 2] {
        self.antler_burr
    }

    /// Soft coat-region weights at `p` (rest pose), normalised to sum 1. `n` is the surface normal.
    #[must_use]
    pub fn region_weights(&self, p: Vec3, n: Vec3) -> [f32; 8] {
        let prox = |d: f32, w: f32| 1.0 - smoothstep(0.0, w, d);
        let torso_d = self.torso[..4].iter().map(|pr| pr.distance(p)).fold(f32::MAX, f32::min);
        let neck_d = self.neck.distance(p);
        let mut w = [0.0f32; 8];
        let withers = prox(self.withers.distance(p) - 0.05, 0.10);
        let neck_top = prox(neck_d, 0.10) * smoothstep(0.0, 0.5, n.y) * smoothstep(0.7, 0.95, p.x);
        w[1] = withers.max(neck_top) * smoothstep(-0.1, 0.4, n.y + 0.3);
        // The tassel's hair is long (20-26 cm), so its mask hugs the thin bell: a wide halo would paint long
        // hair over the throat and jaw and read as a second chin.
        w[2] = prox(self.bell.distance(p), 0.035) * smoothstep(1.3, 1.4, p.x) * smoothstep(1.50, 1.42, p.y);
        let belly_band = smoothstep(1.32, 1.12, p.y);
        w[3] = prox(torso_d, 0.10) * belly_band;
        w[4] = prox(self.hind.distance(p), 0.10) * smoothstep(-0.45, -0.72, p.x);
        let leg_d = self.legs.iter().flatten().map(|pr| pr.distance(p)).fold(f32::MAX, f32::min);
        // The stockings blend into the dark upper leg over 15 cm (0.78 m down to 0.63 m).
        let leg_zone = prox(leg_d, 0.07) * smoothstep(0.78, 0.63, p.y);
        w[5] = leg_zone;
        let head_d = self.head.iter().map(|pr| pr.distance(p)).fold(f32::MAX, f32::min);
        w[6] = prox(head_d, 0.08) * smoothstep(1.30, 1.50, p.x);
        let ear_d = self.ears.iter().map(|pr| pr.distance(p)).fold(f32::MAX, f32::min);
        w[7] = prox(ear_d, 0.06) * smoothstep(1.85, 1.95, p.y);
        let others: f32 = w[1..].iter().sum();
        w[0] = (1.0 - others).max(0.0);
        let sum: f32 = w.iter().sum();
        if sum > 1e-6 {
            for x in &mut w {
                *x /= sum;
            }
        } else {
            w[0] = 1.0;
        }
        w
    }

    /// Wet-skin mask (0..1) around the nostrils and the bare patch between them.
    #[must_use]
    pub fn nose_wetness(&self, p: Vec3) -> f32 {
        let c = self.head_pose.transform_point3(NOSE_TIP);
        let d = ((p - c) * v(1.0, 1.4, 0.8)).length();
        1.0 - smoothstep(0.045, 0.085, d)
    }

    /// Bare-skin mask (no fur): only the nose tip, the wet patch between the nostrils (concept section 3). The
    /// eyes sit in the short velvet fur of the face; there is no bare disc around them.
    #[must_use]
    pub fn bare_skin(&self, p: Vec3) -> f32 {
        let c = self.head_pose.transform_point3(NOSE_TIP);
        let d = ((p - c) * v(1.0, 1.3, 0.7)).length();
        1.0 - smoothstep(0.05, 0.075, d)
    }

    /// Muzzle tint mask (0..1): 1 along the muzzle between the skull front and the nose, fading out over about
    /// 5 cm to the sides and 12 cm behind the skull front.
    #[must_use]
    pub fn muzzle_mask(&self, p: Vec3) -> f32 {
        let h = self.head_landmarks();
        let (a, b) = (h.skull_front, h.nose_tip);
        let ab = b - a;
        let t = ((p - a).dot(ab) / ab.length_squared().max(1e-9)).clamp(-0.6, 1.0);
        let d = (p - (a + ab * t)).length();
        // Behind the skull front the tint fades with the (negative) axis parameter, so it blends into the face.
        let along = smoothstep(-0.6, 0.15, t);
        along * (1.0 - smoothstep(0.075, 0.13, d))
    }

    /// Eye-ring tint mask (0..1): 1 within 3.5 cm of an eye centre, gone by 7.5 cm.
    #[must_use]
    pub fn eye_ring_mask(&self, p: Vec3) -> f32 {
        let d = self.eye_centres.iter().map(|e| (p - *e).length()).fold(f32::MAX, f32::min);
        1.0 - smoothstep(0.035, 0.075, d)
    }

    /// Length factor (0..1) of the fur around the eyes: the short velvet thins out over the eyeball (0 within
    /// 2.3 cm of an eye centre, full length from 4 cm) so the eyes, their lids and catchlights are not hidden
    /// by the hair that grows from the skin next to them.
    #[must_use]
    pub fn eye_clearance(&self, p: Vec3) -> f32 {
        let d = self.eye_centres.iter().map(|e| (p - *e).length()).fold(f32::MAX, f32::min);
        smoothstep(0.023, 0.04, d)
    }

    /// The nose tip (centre of the bare patch).
    #[must_use]
    pub fn nose_tip(&self) -> Vec3 {
        self.head_pose.transform_point3(NOSE_TIP)
    }

    /// Key points of the posed head in world (body) coordinates, for tests and art review tooling.
    #[must_use]
    pub fn head_landmarks(&self) -> HeadLandmarks {
        let h = |p: Vec3| self.head_pose.transform_point3(p);
        HeadLandmarks {
            skull_back: h(SKULL_A),
            skull_front: h(SKULL_B),
            muzzle_end: h(MUZZLE_B),
            nose_tip: h(NOSE_TIP),
            bell_root: h(BELL_A),
            bell_tip: h(BELL_B),
        }
    }

    /// The nose primitives (for tests).
    #[must_use]
    pub fn nose_prims(&self) -> &[Prim] {
        &self.nose
    }
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Palm plate semi-axes: a long, shallow, swept-back blade (art direction note 1).
const PALM_RADII: Vec3 = v(0.46, 0.035, 0.20);
/// How far the outer edge of the palm curls up (m) at the rim.
const PALM_CURL_HEIGHT: f32 = 0.06;
/// The palm's long axis rises this far above horizontal, running backward from the beam.
const PALM_RISE_DEG: f32 = 35.0;
/// ... and runs this far outward from the sagittal plane.
const PALM_OUT_DEG: f32 = 25.0;
/// Tilt of the blade's width axis from "outward" toward "up": 0 lays the plate flat, 90 stands it on edge.
const PALM_TILT_DEG: f32 = 25.0;
/// Tines on the outer/upper rim of each palm.
const PALM_TINES: usize = 7;
/// Height of the beam's end above the ground (m); the palm grows from here.
const ANTLER_BEAM_Y: f32 = 1.93;
/// Distance from the beam's end to the palm centre along the blade (m).
const PALM_OFFSET: f32 = 0.22;
/// Upward bias of the tine directions (the outward component has weight 0.75).
const TINE_UP: f32 = 0.12;

/// Orthonormal right-handed frame `(L, N, W)` of the left palm (`+Z` side): `L` the long axis (backward and
/// up), `W` the width axis toward the outer/upper rim and `N` the plate normal on the dished (concave) side,
/// with `L x N = W`. The right antler is the mirror image of the left one.
fn palm_frame() -> (Vec3, Vec3, Vec3) {
    let (rise, out) = (PALM_RISE_DEG.to_radians(), PALM_OUT_DEG.to_radians());
    let l = v(-rise.cos() * out.cos(), rise.sin(), rise.cos() * out.sin()).normalize();
    let w_out = (Vec3::Z - l * l.z).normalize();
    let w_up = (Vec3::Y - l * l.y).normalize();
    let tilt = PALM_TILT_DEG.to_radians();
    let w = (w_out * tilt.cos() + w_up * tilt.sin()).normalize();
    let w = (w - l * w.dot(l)).normalize();
    let n = w.cross(l);
    (l, n, w)
}

/// One antler in the unposed head frame, built for the left side (`+Z`); `rng` supplies the tine-length
/// asymmetry. Returns the primitives and the burr position.
fn left_antler(rng: &mut Pcg32) -> (Vec<Prim>, Vec3) {
    let mut parts: Vec<Prim> = Vec::new();
    let burr = v(1.30, 1.93, 0.10);
    let beam_end = v(1.26, ANTLER_BEAM_Y, 0.40);
    // Pedicle + beam.
    parts.push(Prim::capsule(burr, beam_end, 0.038, 0.032));
    // Palm plate. Local frame: x along the blade (toward the tail), y the thin axis (dished side), z toward the
    // outer/upper rim.
    let (l, n, w) = palm_frame();
    let rot = Quat::from_mat3(&Mat3::from_cols(l, n, w));
    let palm_c = beam_end + l * PALM_OFFSET;
    // Curl so the rim rises PALM_CURL_HEIGHT above the plate at z = PALM_RADII.z.
    // `n` may point either way; the rim must curl toward the upward-facing side.
    let facing = if n.dot(v(0.3, 1.0, 0.0)) >= 0.0 { 1.0 } else { -1.0 };
    let curl = facing * PALM_CURL_HEIGHT / (PALM_RADII.z * PALM_RADII.z);
    parts.push(Prim::dish(palm_c, PALM_RADII, curl).rotated_about(palm_c, rot));
    // The beam runs on into the front of the palm, so each antler is one connected piece.
    parts.push(Prim::capsule(beam_end, palm_c - l * 0.12, 0.030, 0.034));
    // Tines on the outer/upper rim only: plate-local angle 0 = tail, 90 = outermost, 180 = front.
    for k in 0..PALM_TINES {
        let f = k as f32 / (PALM_TINES - 1) as f32;
        let theta = (18.0 + 140.0 * f).to_radians();
        let (px, pz) = (PALM_RADII.x * theta.cos() * 0.93, PALM_RADII.z * theta.sin() * 0.93);
        let rim_h = curl * pz * pz;
        let base = palm_c + l * px + w * pz + n * rim_h;
        let out2 = Vec2::new(theta.cos() / PALM_RADII.x, theta.sin() / PALM_RADII.z).normalize();
        let front = ((theta.to_degrees() - 100.0) / 80.0).clamp(0.0, 1.0);
        let dir = (l * out2.x + w * out2.y) * 0.75 + Vec3::Y * TINE_UP + Vec3::X * (0.30 * front);
        let len = (0.27 - 0.12 * f) * (1.0 + rng.range(-0.08, 0.08));
        // Tines near the front of the palm would otherwise point down along the blade: keep every one rising.
        let mut dir = dir;
        dir.y = dir.y.max(0.35 * Vec2::new(dir.x, dir.z).length());
        push_tine(&mut parts, base, dir.normalize(), len, 0.022, 0.007, 20.0);
    }
    // Brow palm with three forward tines.
    let brow_c = v(1.40, 1.99, 0.27);
    parts.push(Prim::ellipsoid(brow_c, v(0.12, 0.025, 0.09)));
    for k in 0..3 {
        let a = (-25.0 + 25.0 * k as f32).to_radians();
        let len = (0.14 + 0.03 * k as f32) * (1.0 + rng.range(-0.08, 0.08));
        let dir = v(a.cos(), 0.12, a.sin()).normalize();
        let base = brow_c + v(0.10 * a.cos(), 0.0, 0.07 * a.sin());
        push_tine(&mut parts, base, dir, len, 0.020, 0.007, 20.0);
    }
    (parts, burr)
}

/// Builds the antler primitives (both sides, with seeded asymmetry) and the two burr points.
///
/// Each antler is a beam leaving the burr outward, a long shallow dished palm swept back and up from the
/// beam's end (an ellipsoid plate bent so its outer edge curls up), tines growing only from the outer and
/// upper rim of the palm (pointing up and out, slightly forward at the front), and a small forward brow palm
/// with three tines. The right antler is the left one mirrored in Z (a mirrored signed-distance field is
/// still a distance field), with its own seeded tine lengths.
fn build_antlers(head_pose: &Mat4) -> (Vec<Prim>, [Vec3; 2]) {
    let mut parts: Vec<Prim> = Vec::new();
    let mut burrs = [Vec3::ZERO; 2];
    let mirror = Mat4::from_scale(v(1.0, 1.0, -1.0));
    for (si, s) in [1.0f32, -1.0].into_iter().enumerate() {
        let mut rng = Pcg32::for_item(MASTER_SEED, 0xA17_1E75, si as u64);
        let (side, burr) = left_antler(&mut rng);
        burrs[si] = head_pose.transform_point3(v(burr.x, burr.y, burr.z * s));
        for p in side {
            let p = if s < 0.0 { p.posed(mirror) } else { p };
            parts.push(p.posed(*head_pose));
        }
    }
    (parts, burrs)
}

#[allow(clippy::too_many_arguments)]
fn push_tine(parts: &mut Vec<Prim>, base: Vec3, dir: Vec3, len: f32, r0: f32, r1: f32, curl_deg: f32) {
    let mid = base + dir * (len * 0.5);
    // The second half curves `curl_deg` upward: rotate the direction about the horizontal axis perpendicular
    // to it, in the sense that raises it.
    let axis = dir.cross(Vec3::Y);
    let up_dir = if axis.length_squared() > 1e-8 {
        (Quat::from_axis_angle(axis.normalize(), curl_deg.to_radians()) * dir).normalize()
    } else {
        dir
    };
    let tip = mid + up_dir * (len * 0.5);
    let rm = (r0 + r1) * 0.5;
    parts.push(Prim::capsule(base, mid, r0, rm));
    parts.push(Prim::capsule(mid, tip, rm, r1));
}

/// Cloven hooves (two half-cones per foot, about 9 cm long and 6-7 cm tall, 1 cm gap) plus two dewclaws.
/// They sit under the pasterns, which end 10 cm above the ground, and the coat is faded out around them, so
/// the horn shows below the fur.
fn build_hooves(feet: &[Vec3; 4]) -> Vec<Prim> {
    let mut parts = Vec::new();
    for f in feet {
        for s in [-1.0f32, 1.0] {
            let z = f.z + 0.031 * s;
            parts.push(Prim::capsule(v(f.x - 0.025, 0.080, z), v(f.x + 0.070, 0.016, z), 0.029, 0.013));
        }
        for s in [-1.0f32, 1.0] {
            let z = f.z + 0.032 * s;
            parts.push(Prim::sphere(v(f.x - 0.045, 0.105, z), 0.016));
        }
    }
    parts
}

/// Finite-difference gradient of `f` at `p` (central, step `h`).
pub fn gradient(f: &impl Fn(Vec3) -> f32, p: Vec3, h: f32) -> Vec3 {
    Vec3::new(
        f(p + v(h, 0.0, 0.0)) - f(p - v(h, 0.0, 0.0)),
        f(p + v(0.0, h, 0.0)) - f(p - v(0.0, h, 0.0)),
        f(p + v(0.0, 0.0, h)) - f(p - v(0.0, 0.0, h)),
    ) / (2.0 * h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_nose_is_bare_skin_not_the_eyes() {
        let m = MooseModel::default();
        assert!(m.bare_skin(m.nose_tip()) > 0.9);
        for e in m.eye_centres {
            for off in [Vec3::ZERO, Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.03, 0.0, 0.0), Vec3::new(0.0, 0.04, 0.0)] {
                assert!(m.bare_skin(e + off) < 0.01, "bare skin near the eye at {off:?}");
            }
        }
    }

    #[test]
    fn smooth_min_is_between_min_and_min_minus_quarter_k() {
        let k = 0.08;
        for (a, b) in [(0.0, 0.0), (0.03, 0.01), (1.0, 0.0), (-0.2, 0.1)] {
            let s = smin(a, b, k);
            assert!(s <= a.min(b) + 1e-6);
            assert!(s >= a.min(b) - k * 0.25 - 1e-6);
        }
    }

    #[test]
    fn primitives_have_correct_sign_and_scale() {
        let sph = Prim::sphere(Vec3::ZERO, 0.5);
        assert!((sph.distance(Vec3::new(1.0, 0.0, 0.0)) - 0.5).abs() < 1e-4);
        assert!(sph.distance(Vec3::ZERO) < 0.0);
        let cap = Prim::capsule(Vec3::ZERO, Vec3::new(1.0, 0.0, 0.0), 0.1, 0.1);
        assert!((cap.distance(Vec3::new(0.5, 0.3, 0.0)) - 0.2).abs() < 1e-4);
        assert!((cap.distance(Vec3::new(2.0, 0.0, 0.0)) - 0.9).abs() < 1e-4);
    }

    #[test]
    fn the_moose_has_the_concept_proportions() {
        let m = MooseModel::default();
        // Hump higher than rump: the field is negative at the hump top and positive above the rump top.
        assert!(m.body_distance(Vec3::new(0.50, 2.0, 0.0)) < 0.0);
        assert!(m.body_distance(Vec3::new(-0.85, 1.95, 0.0)) > 0.0);
        // Daylight under the belly (clear gap between belly bottom and the floor along the centre line).
        assert!(m.body_distance(Vec3::new(0.0, 0.5, 0.0)) > 0.3);
        // Legs reach the ground.
        assert!(m.body_distance(Vec3::new(0.56, 0.2, 0.22 + 0.0)) < 0.05);
        // Inside the torso.
        assert!(m.body_distance(Vec3::new(0.0, 1.4, 0.0)) < 0.0);
        // Nostrils are carved.
        let tip = m.nose_tip();
        assert!(m.body_distance(tip + Vec3::new(0.0, 0.0, 0.06)) > -0.02);
    }

    #[test]
    fn region_weights_are_a_partition_of_unity() {
        let m = MooseModel::default();
        for p in
            [Vec3::new(0.5, 2.0, 0.0), Vec3::new(1.43, 1.3, 0.0), Vec3::new(0.56, 0.2, 0.22), Vec3::new(-0.8, 1.7, 0.1)]
        {
            let w = m.region_weights(p, Vec3::Y);
            let s: f32 = w.iter().sum();
            assert!((s - 1.0).abs() < 1e-4, "{w:?}");
            assert!(w.iter().all(|&x| (0.0..=1.0001).contains(&x)));
        }
    }

    #[test]
    fn antlers_differ_left_to_right() {
        let m = MooseModel::default();
        // Mirror a sample of points; the seeded +-8 % tine lengths make the fields differ somewhere.
        let mut differs = false;
        for i in 0..400 {
            let t = i as f32 / 400.0;
            let p = Vec3::new(1.0 + t * 0.8, 2.1 + 0.2 * (t * 13.0).sin(), 0.7 + t * 0.8);
            let q = Vec3::new(p.x, p.y, -p.z);
            if (m.antler_distance(p) - m.antler_distance(q)).abs() > 1e-3 {
                differs = true;
            }
        }
        assert!(differs);
    }
}
