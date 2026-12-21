//! Fur-motion measurement for art review and tests: compares a frame rendered with the fur simulation on
//! against the same frame (same turntable angle) rendered with it off, so the difference is fur motion alone.

use super::render::RgbaFrame;
use super::scene::{CAMERA_EYE, CAMERA_FOV_DEG, CAMERA_TARGET, ReviewCamera, camera_view_proj, turntable_angle};
use super::sdf::MooseModel;
use glam::Vec3;

/// A disc on screen, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenDisc {
    /// Centre x.
    pub x: f32,
    /// Centre y (row 0 at the top).
    pub y: f32,
    /// Radius.
    pub r: f32,
}

impl ScreenDisc {
    /// Whether pixel `(px, py)` lies inside.
    #[must_use]
    pub fn contains(&self, px: u32, py: u32) -> bool {
        let (dx, dy) = (px as f32 + 0.5 - self.x, py as f32 + 0.5 - self.y);
        dx * dx + dy * dy <= self.r * self.r
    }
}

/// Rotates a body-frame point by the turntable angle of `frame`, as the shaders do.
fn turntable(p: Vec3, frame: u32) -> Vec3 {
    let (s, c) = turntable_angle(frame).sin_cos();
    Vec3::new(c * p.x + s * p.z, p.y, -s * p.x + c * p.z)
}

/// A review camera that turns with the animal: the benchmark camera's view of the animal at turntable frame
/// 0, carried around to `frame`. The animal then lands on exactly the same pixels in every frame (only the
/// fixed lights move over it), so differences between frames are fur motion and nothing else. Review only,
/// like every [`ReviewCamera`]: install it with `MooseRenderer::set_review_camera`.
#[must_use]
pub fn co_rotating_camera(frame: u32) -> ReviewCamera {
    ReviewCamera { eye: turntable(CAMERA_EYE, frame), target: turntable(CAMERA_TARGET, frame), fov_deg: CAMERA_FOV_DEG }
}

/// Screen discs (fixed benchmark camera, `width` x `height`, turntable at `frame`; pass 0 when the camera
/// co-rotates with the animal, see [`co_rotating_camera`]) that cover the mane over
/// the withers and the bell with its tassel: the parts of the coat whose hair is long enough to move visibly.
#[must_use]
pub fn mane_and_bell_discs(frame: u32, width: u32, height: u32) -> [ScreenDisc; 2] {
    let model = MooseModel::default();
    let lm = model.head_landmarks();
    let world = |p: Vec3| turntable(p, frame);
    let vp = camera_view_proj(width, height);
    let project = |p: Vec3| {
        let h = vp * p.extend(1.0);
        let n = h.truncate() / h.w;
        ((n.x * 0.5 + 0.5) * width as f32, (0.5 - n.y * 0.5) * height as f32)
    };
    let disc = |centre: Vec3, radius: f32| {
        let (x, y) = project(world(centre));
        // Radius in pixels from a point `radius` to the right of the centre as seen by the camera (the camera
        // looks along -Z, so its right vector is +X).
        let (x2, _) = project(world(centre) + Vec3::X * radius);
        ScreenDisc { x, y, r: (x2 - x).abs() }
    };
    let bell = (lm.bell_root + lm.bell_tip) * 0.5 - Vec3::new(0.0, 0.12, 0.0);
    [disc(Vec3::new(0.75, 1.98, 0.0), 0.55), disc(bell, 0.32)]
}

/// Difference between a frame with the fur simulation on and the same frame with it off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameMotion {
    /// Pixels lit in either frame.
    pub lit: u64,
    /// Pixels (or, for [`measure_step`], blocks) whose luminance changed by more than the threshold.
    pub changed: u64,
    /// Of those, the ones inside the mane or bell discs.
    pub changed_in_regions: u64,
    /// Pixels that are lit in exactly one of the two frames (the silhouette moved).
    pub silhouette_changed: u64,
    /// Sum of the absolute block changes inside the mane and bell discs ([`measure_step`] only).
    pub energy_in_regions: f32,
    /// Sum of the absolute block changes everywhere else.
    pub energy_elsewhere: f32,
    /// Lit blocks inside the discs ([`measure_step`] only).
    pub lit_blocks_in_regions: u64,
    /// Lit blocks elsewhere.
    pub lit_blocks_elsewhere: u64,
}

impl FrameMotion {
    /// Mean change per lit block inside the mane and bell discs.
    #[must_use]
    pub fn density_in_regions(&self) -> f32 {
        self.energy_in_regions / self.lit_blocks_in_regions.max(1) as f32
    }

    /// Mean change per lit block outside the discs.
    #[must_use]
    pub fn density_elsewhere(&self) -> f32 {
        self.energy_elsewhere / self.lit_blocks_elsewhere.max(1) as f32
    }
}

fn lum(p: [u8; 4]) -> i32 {
    (2126 * i32::from(p[0]) + 7152 * i32::from(p[1]) + 722 * i32::from(p[2])) / 10_000
}

/// Compares `on` with `off` (equal size, both rendered at `frame` with the fixed camera). A pixel counts as
/// changed when its luminance differs by more than `threshold` (0..=255).
#[must_use]
pub fn measure(on: &RgbaFrame, off: &RgbaFrame, frame: u32, threshold: i32) -> FrameMotion {
    let mut m = FrameMotion {
        lit: 0,
        changed: 0,
        changed_in_regions: 0,
        silhouette_changed: 0,
        energy_in_regions: 0.0,
        energy_elsewhere: 0.0,
        lit_blocks_in_regions: 0,
        lit_blocks_elsewhere: 0,
    };
    if on.width != off.width || on.height != off.height {
        return m;
    }
    let discs = mane_and_bell_discs(frame, on.width, on.height);
    for y in 0..on.height {
        for x in 0..on.width {
            let (a, b) = (on.pixel(x, y), off.pixel(x, y));
            let (la, lb) = (lum(a), lum(b));
            // "Lit" ignores the faint dither noise of the dark floor: more than 2 of 255.
            let (lit_a, lit_b) = (la > 2, lb > 2);
            if lit_a || lit_b {
                m.lit += 1;
            }
            if lit_a != lit_b {
                m.silhouette_changed += 1;
            }
            if (la - lb).abs() > threshold {
                m.changed += 1;
                if discs.iter().any(|d| d.contains(x, y)) {
                    m.changed_in_regions += 1;
                }
            }
        }
    }
    m
}

/// Motion between two samples of a sequence, measured on `block` x `block` pixel blocks.
///
/// The fur's contribution to a block is the mean of `on - off` (luminance, same turntable angle). It is the
/// change of that contribution between the previous and the current sample that counts: the turntable's
/// rotation and the static difference between the simulated and the rest pose cancel, and averaging over a
/// block removes the flicker of hair-thin strands that move by a fraction of a pixel. A block counts as
/// moved when its contribution changed by more than `threshold` (luminance levels, 0..=255, may be
/// fractional); `frame` is the turntable frame the mane and bell discs are placed for (0 with a co-rotating
/// camera, see [`mane_and_bell_discs`]); `FrameMotion::changed` counts blocks, `changed_in_regions` those whose centre is inside the
/// mane or bell discs, and the `energy*` fields sum the absolute changes. `silhouette_changed` is the number of
/// pixels lit in exactly one of `on` and `off` of the current sample (how far the simulated pose drifted from
/// the rest silhouette).
#[must_use]
pub fn measure_step(
    prev: (&RgbaFrame, &RgbaFrame),
    cur: (&RgbaFrame, &RgbaFrame),
    frame: u32,
    block: u32,
    threshold: f32,
) -> FrameMotion {
    let base = measure(cur.0, cur.1, frame, i32::MAX);
    let mut m = FrameMotion { changed: 0, changed_in_regions: 0, ..base };
    let same_size = [prev.0, prev.1, cur.1].iter().all(|f| f.width == cur.0.width && f.height == cur.0.height);
    if !same_size {
        return m;
    }
    let discs = mane_and_bell_discs(frame, cur.0.width, cur.0.height);
    let (w, h) = (cur.0.width, cur.0.height);
    let block = block.max(1);
    for by in (0..h).step_by(block as usize) {
        for bx in (0..w).step_by(block as usize) {
            let (x1, y1) = ((bx + block).min(w), (by + block).min(h));
            let mut delta = 0i64;
            let mut lit = false;
            for y in by..y1 {
                for x in bx..x1 {
                    lit |= lum(cur.0.pixel(x, y)) > 2 || lum(cur.1.pixel(x, y)) > 2;
                    let now = lum(cur.0.pixel(x, y)) - lum(cur.1.pixel(x, y));
                    let before = lum(prev.0.pixel(x, y)) - lum(prev.1.pixel(x, y));
                    delta += i64::from(now - before);
                }
            }
            let mean = delta as f32 / ((x1 - bx) * (y1 - by)) as f32;
            let (cx, cy) = ((bx + x1) / 2, (by + y1) / 2);
            let inside = discs.iter().any(|d| d.contains(cx, cy));
            if lit {
                if inside {
                    m.lit_blocks_in_regions += 1;
                    m.energy_in_regions += mean.abs();
                } else {
                    m.lit_blocks_elsewhere += 1;
                    m.energy_elsewhere += mean.abs();
                }
            }
            if mean.abs() > threshold {
                m.changed += 1;
                if inside {
                    m.changed_in_regions += 1;
                }
            }
        }
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discs_lie_on_the_screen_at_frame_zero() {
        for d in mane_and_bell_discs(0, 960, 540) {
            assert!(d.x > 0.0 && d.x < 960.0 && d.y > 0.0 && d.y < 540.0 && d.r > 5.0, "{d:?}");
        }
    }

    #[test]
    fn identical_frames_have_no_motion() {
        let f = RgbaFrame { width: 4, height: 4, rgba: vec![40; 64] };
        let m = measure(&f, &f.clone(), 0, 0);
        assert_eq!((m.changed, m.silhouette_changed), (0, 0));
        assert_eq!(m.lit, 16);
    }

    #[test]
    fn size_mismatch_reports_nothing() {
        let a = RgbaFrame { width: 2, height: 2, rgba: vec![0; 16] };
        let b = RgbaFrame { width: 4, height: 2, rgba: vec![0; 32] };
        assert_eq!(measure(&a, &b, 0, 0).lit, 0);
    }
}
