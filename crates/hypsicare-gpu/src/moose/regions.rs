//! Coat region table (concept section 5): hair length, colour and direction per body region.

use super::mesh::pack_color;
use super::sdf::{MooseModel, Region};
use glam::Vec3;

/// sRGB hex colour to linear RGB.
#[must_use]
pub fn srgb_hex(hex: u32) -> Vec3 {
    let c = |shift: u32| {
        let s = ((hex >> shift) & 0xff) as f32 / 255.0;
        if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    Vec3::new(c(16), c(8), c(0))
}

/// Coat parameters of one region.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RegionParams {
    /// Guard-hair length range in metres.
    pub length: (f32, f32),
    /// Root colour (linear).
    pub root: Vec3,
    /// Tip colour (linear).
    pub tip: Vec3,
    /// 0 = lies along the surface flow, 1 = stands along the normal.
    pub upright: f32,
    /// Droop of the hair under gravity (0 = straight).
    pub bend: f32,
    /// World-space flow direction hairs lie along (projected onto the surface).
    pub flow: Vec3,
}

/// Parameters of `region`.
#[must_use]
pub fn params(region: Region) -> RegionParams {
    let p = |len: (f32, f32), root: u32, tip: u32, upright: f32, bend: f32, flow: Vec3| RegionParams {
        length: len,
        root: srgb_hex(root),
        tip: srgb_hex(tip),
        upright,
        bend,
        flow,
    };
    match region {
        Region::Body => p((0.06, 0.10), 0x1f140e, 0x4a3524, 0.25, 0.30, Vec3::new(-1.0, -0.7, 0.0)),
        Region::Mane => p((0.14, 0.18), 0x150e0a, 0x3a2a1c, 0.70, 0.30, Vec3::new(-0.4, -0.25, 0.0)),
        Region::Bell => p((0.20, 0.26), 0x120c08, 0x2e2118, 0.15, 0.45, Vec3::new(0.0, -1.0, 0.0)),
        Region::Belly => p((0.08, 0.11), 0x120c08, 0x32241a, 0.20, 0.30, Vec3::new(-1.0, -0.5, 0.0)),
        Region::Rump => p((0.05, 0.08), 0x241810, 0x55402c, 0.20, 0.25, Vec3::new(-0.6, -1.0, 0.0)),
        Region::LowerLegs => p((0.015, 0.03), 0x6e5f50, 0x9a8a74, 0.20, 0.10, Vec3::new(0.0, -1.0, 0.0)),
        Region::Face => p((0.006, 0.015), 0x2a1f19, 0x5c4c40, 0.20, 0.05, Vec3::new(1.0, -0.5, 0.0)),
        Region::Ears => p((0.010, 0.020), 0x2a1f19, 0x5c4c40, 0.30, 0.05, Vec3::new(0.0, 1.0, 0.0)),
    }
}

/// Lighter grey-brown the muzzle fur turns toward (`#7d6e62`, linear).
#[must_use]
pub fn muzzle_tint() -> Vec3 {
    srgb_hex(0x7d6e62)
}

/// Grey-brown of the fur ring around the eyes (`#7a6858`, linear).
#[must_use]
pub fn eye_ring_tint() -> Vec3 {
    srgb_hex(0x7a6858)
}

/// Blends `root` and `tip` toward the face tints at `p`: lighter, greyer fur around the muzzle and a pale ring
/// around each eye (concept section 5: "greyer toward the nose"). The tip takes more of the tint than the root,
/// so the lightening reads as frosted guard hairs over a dark undercoat.
#[must_use]
pub fn face_tinted(model: &MooseModel, p: Vec3, root: Vec3, tip: Vec3) -> (Vec3, Vec3) {
    let (m, e) = (model.muzzle_mask(p), model.eye_ring_mask(p));
    let (root, tip) = (root.lerp(muzzle_tint(), m * 0.25), tip.lerp(muzzle_tint(), m * 0.45));
    (root.lerp(eye_ring_tint(), e * 0.60), tip.lerp(eye_ring_tint(), e * 0.85))
}

/// Underfur colour (`#5d4c3d`, linear).
#[must_use]
pub fn underfur_color() -> Vec3 {
    srgb_hex(0x5d4c3d)
}

/// Skin colour under the coat (`#0c0806`, linear).
#[must_use]
pub fn skin_color() -> Vec3 {
    srgb_hex(0x0c0806)
}

/// Weighted blend of the region parameters.
#[must_use]
pub fn blend(weights: &[f32; 8]) -> RegionParams {
    let mut out = RegionParams {
        length: (0.0, 0.0),
        root: Vec3::ZERO,
        tip: Vec3::ZERO,
        upright: 0.0,
        bend: 0.0,
        flow: Vec3::ZERO,
    };
    for (i, r) in Region::ALL.iter().enumerate() {
        let w = weights[i];
        if w <= 0.0 {
            continue;
        }
        let q = params(*r);
        out.length.0 += q.length.0 * w;
        out.length.1 += q.length.1 * w;
        out.root += q.root * w;
        out.tip += q.tip * w;
        out.upright += q.upright * w;
        out.bend += q.bend * w;
        out.flow += q.flow.normalize() * w;
    }
    out
}

/// Colour (packed linear RGBA8) and wetness attribute of a body-mesh vertex: the apparent coat colour
/// under the strands, so thin coats still read brown rather than black.
#[must_use]
pub fn body_vertex_color(model: &MooseModel, p: Vec3, n: Vec3) -> (u32, f32) {
    let w = model.region_weights(p, n);
    let b = blend(&w);
    let (root, tip) = face_tinted(model, p, b.root, b.tip);
    let c = (root * 0.80 + tip * 0.10 + skin_color() * 0.10).min(Vec3::ONE);
    (pack_color(c, 1.0), model.nose_wetness(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_conversion() {
        assert!((srgb_hex(0xffffff) - Vec3::ONE).length() < 1e-5);
        assert!(srgb_hex(0x000000).length() < 1e-6);
        let c = srgb_hex(0x808080);
        assert!((c.x - 0.2158).abs() < 1e-3);
    }

    #[test]
    fn region_lengths_follow_the_concept_table() {
        assert_eq!(params(Region::Mane).length, (0.14, 0.18));
        assert_eq!(params(Region::Bell).length, (0.20, 0.26));
        assert_eq!(params(Region::LowerLegs).length, (0.015, 0.03));
        let mut w = [0.0; 8];
        w[1] = 1.0;
        assert_eq!(blend(&w).length, (0.14, 0.18));
    }
}
