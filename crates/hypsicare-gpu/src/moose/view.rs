//! The user's view of the model: grab, turn, tilt, zoom and pan. No GPU types in here.
//!
//! The interface writes a [`ViewTarget`] into a [`ViewHandle`]; whoever draws the frames (the benchmark thread
//! or the idle preview) eases towards it with a [`ViewDriver`] and hands the resulting [`ViewOffset`] to the
//! renderer. The view changes only what the camera sees: the simulation never receives it. Until the user
//! touches the view the driver returns `None`, and the renderer draws exactly the fixed benchmark camera.

use super::scene::{CAMERA_EYE, CAMERA_TARGET};
use parking_lot::Mutex;
use std::f32::consts::{PI, TAU};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Elevation of the fixed benchmark camera above its target (rad).
pub const BASE_PITCH: f32 = 1.4755 * PI / 180.0;
/// Lowest and highest pitch offset (rad).
pub const PITCH_LIMITS: (f32, f32) = (-8.0 * PI / 180.0, 70.0 * PI / 180.0);
/// Widest and closest zoom, as log2 of the magnification.
pub const ZOOM_LIMITS: (f32, f32) = (-0.45, 1.6);
/// Largest sideways pan (m).
pub const PAN_X_LIMIT: f32 = 1.6;
/// Range of the height of the point looked at (m).
pub const TARGET_Y_LIMITS: (f32, f32) = (0.25, 2.4);
/// The camera never goes below this height (m).
pub const EYE_Y_MIN: f32 = 0.15;
/// Bound on the accumulated yaw (rad): more than a thousand turns, small enough to keep `f32` precision.
const YAW_BOUND: f32 = 10_000.0;
/// Below this an offset counts as arrived (rad, log2 or m).
const SETTLED: f32 = 1e-3;

/// Where the user wants the view to be.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ViewTarget {
    /// Turn of the model about the vertical axis (rad), on top of the turntable.
    pub yaw: f32,
    /// Camera elevation on top of the fixed camera's (rad).
    pub pitch: f32,
    /// log2 of the magnification.
    pub zoom: f32,
    /// Movement of the point looked at, to the right and along the camera's up vector (m).
    pub pan: [f32; 2],
    /// The pointer holds the model: the turntable must not carry it away.
    pub held: bool,
    /// Return to the fixed benchmark view.
    pub home: bool,
}

/// The view a frame is drawn from, relative to the fixed benchmark camera.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ViewOffset {
    /// Turn of the model (rad).
    pub yaw: f32,
    /// Camera elevation (rad).
    pub pitch: f32,
    /// log2 of the magnification.
    pub zoom: f32,
    /// Movement of the point looked at (m).
    pub pan: [f32; 2],
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// The angle in `-PI..PI` that points the same way as `a`.
#[must_use]
pub fn wrap_pi(a: f32) -> f32 {
    let w = (finite(a) + PI).rem_euclid(TAU) - PI;
    if w.is_finite() { w } else { 0.0 }
}

/// Applies every limit to pitch, zoom and pan. The limits on the target's and the camera's height depend on
/// pan and pitch together: the pan runs along the camera's up vector, which tilts with the pitch.
fn limit(pitch: f32, zoom: f32, pan: [f32; 2]) -> (f32, f32, [f32; 2]) {
    let distance = (CAMERA_EYE - CAMERA_TARGET).length();
    let mut pitch = finite(pitch).clamp(PITCH_LIMITS.0, PITCH_LIMITS.1);
    let zoom = finite(zoom).clamp(ZOOM_LIMITS.0, ZOOM_LIMITS.1);
    let x = finite(pan[0]).clamp(-PAN_X_LIMIT, PAN_X_LIMIT);
    let target_y = CAMERA_TARGET.y + finite(pan[1]) * (BASE_PITCH + pitch).cos();
    let limited_y = target_y.clamp(TARGET_Y_LIMITS.0, TARGET_Y_LIMITS.1);
    // Lift the camera if it would end up in the floor (a hair above the limit, against rounding).
    let lowest = ((EYE_Y_MIN + 1e-4 - limited_y) / distance).clamp(-1.0, 1.0).asin() - BASE_PITCH;
    let lifted = pitch < lowest;
    if lifted {
        pitch = lowest;
    }
    // Leave a pan that is within its limits untouched, so that limiting twice changes nothing.
    let y = if lifted || limited_y != target_y {
        (limited_y - CAMERA_TARGET.y) / (BASE_PITCH + pitch).cos()
    } else {
        finite(pan[1])
    };
    (pitch, zoom, [x, y])
}

impl ViewTarget {
    /// This target with non-finite values zeroed and every limit applied.
    #[must_use]
    pub fn limited(self) -> Self {
        let (pitch, zoom, pan) = limit(self.pitch, self.zoom, self.pan);
        Self { yaw: finite(self.yaw).clamp(-YAW_BOUND, YAW_BOUND), pitch, zoom, pan, ..self }
    }
}

impl ViewOffset {
    /// The fixed benchmark view.
    pub const ZERO: Self = Self { yaw: 0.0, pitch: 0.0, zoom: 0.0, pan: [0.0; 2] };

    /// This offset with non-finite values zeroed and every limit on pitch, zoom and pan applied.
    #[must_use]
    pub fn limited(self) -> Self {
        let (pitch, zoom, pan) = limit(self.pitch, self.zoom, self.pan);
        Self { yaw: finite(self.yaw), pitch, zoom, pan }
    }

    fn lerp_to(&mut self, t: &ViewTarget, k: f32) {
        let mix = |a: &mut f32, b: f32| *a += (b - *a) * k;
        mix(&mut self.yaw, t.yaw);
        mix(&mut self.pitch, t.pitch);
        mix(&mut self.zoom, t.zoom);
        mix(&mut self.pan[0], t.pan[0]);
        mix(&mut self.pan[1], t.pan[1]);
    }

    fn distance_to(&self, t: &ViewTarget) -> f32 {
        [self.yaw - t.yaw, self.pitch - t.pitch, self.zoom - t.zoom, self.pan[0] - t.pan[0], self.pan[1] - t.pan[1]]
            .into_iter()
            .fold(0.0, |m, d| m.max(d.abs()))
    }

    fn max_abs(&self) -> f32 {
        self.distance_to(&ViewTarget::default())
    }
}

#[derive(Default, Debug)]
struct Shared {
    epoch: AtomicU64,
    target: Mutex<ViewTarget>,
    accepting: AtomicBool,
    moved_frames: AtomicU64,
}

/// The channel between the interface and the thread that draws. Cheap to clone.
///
/// A new handle ([`Default`]) ignores input until [`ViewHandle::begin`].
#[derive(Clone, Default, Debug)]
pub struct ViewHandle(Arc<Shared>);

impl ViewHandle {
    /// A handle that accepts input from the start (the idle preview's).
    #[must_use]
    pub fn open() -> Self {
        let h = Self::default();
        h.begin();
        h
    }

    /// Asks for `target`; ignored while the handle is not accepting input.
    pub fn set(&self, target: ViewTarget) {
        // `accepting` is only read and written under this lock, so no input crosses `begin` or `end`.
        let mut stored = self.0.target.lock();
        if !self.0.accepting.load(Ordering::SeqCst) {
            return;
        }
        let target = target.limited();
        if *stored != target {
            *stored = target;
            self.0.epoch.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Forgets all earlier input and starts accepting.
    pub fn begin(&self) {
        let mut stored = self.0.target.lock();
        *stored = ViewTarget::default();
        self.0.epoch.store(0, Ordering::SeqCst);
        self.0.moved_frames.store(0, Ordering::SeqCst);
        self.0.accepting.store(true, Ordering::SeqCst);
    }

    /// Stops accepting input. What was counted stays readable.
    pub fn end(&self) {
        let _stored = self.0.target.lock();
        self.0.accepting.store(false, Ordering::SeqCst);
    }

    /// Input is being accepted.
    #[must_use]
    pub fn accepting(&self) -> bool {
        self.0.accepting.load(Ordering::SeqCst)
    }

    /// Number of changes of the target since [`ViewHandle::begin`]; 0 means untouched.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.0.epoch.load(Ordering::SeqCst)
    }

    /// The target as last set.
    #[must_use]
    pub fn target(&self) -> ViewTarget {
        *self.0.target.lock()
    }

    /// At least one frame of the current or last run was drawn from a view the user moved.
    #[must_use]
    pub fn moved(&self) -> bool {
        self.moved_frames() > 0
    }

    /// Frames drawn from a moved view.
    #[must_use]
    pub fn moved_frames(&self) -> u64 {
        self.0.moved_frames.load(Ordering::SeqCst)
    }

    pub(crate) fn count_moved_frame(&self) {
        self.0.moved_frames.fetch_add(1, Ordering::SeqCst);
    }
}

/// Eases the drawn view towards the target, frame by frame.
#[derive(Debug, Clone, Default)]
pub struct ViewDriver {
    target: ViewTarget,
    seen: u64,
    cur: ViewOffset,
    /// Turntable rotation cancelled while the model was held (rad).
    frozen: f32,
    last: Option<f32>,
}

impl ViewDriver {
    /// The view of the next frame, whose turntable angle is `turntable` (rad), `dt` seconds after the previous
    /// one. `None` means the fixed benchmark view: nothing was touched, or a reset has arrived.
    pub fn step(&mut self, h: &ViewHandle, turntable: f32, dt: f32) -> Option<ViewOffset> {
        let e = h.epoch();
        if e == 0 {
            return None;
        }
        if e != self.seen {
            self.target = h.target();
            self.seen = e;
        }
        let da = wrap_pi(turntable - self.last.replace(turntable).unwrap_or(turntable));
        if self.target.held {
            self.frozen = wrap_pi(self.frozen - da); // the model stays under the hand
        }
        if self.target.home {
            self.cur.yaw = wrap_pi(self.cur.yaw + self.frozen); // the short way back
            self.frozen = 0.0;
        }
        let tau = if self.target.held {
            0.05
        } else if self.target.home {
            0.22
        } else {
            0.35
        };
        let k = 1.0 - (-finite(dt).clamp(0.0, 0.1) / tau).exp();
        self.cur.lerp_to(&self.target, k);
        if self.target.home && self.cur.max_abs() < SETTLED {
            self.cur = ViewOffset::ZERO;
            return None;
        }
        Some(ViewOffset { yaw: self.cur.yaw + self.frozen, ..self.cur })
    }

    /// No further frame is needed to finish the movement asked for.
    #[must_use]
    pub fn settled(&self, h: &ViewHandle) -> bool {
        let e = h.epoch();
        if e == 0 {
            return true;
        }
        // A reset has arrived once the offset has snapped to zero.
        let arrived =
            if self.target.home { self.cur == ViewOffset::ZERO } else { self.cur.distance_to(&self.target) < SETTLED };
        e == self.seen && !self.target.held && arrived
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moose::mesh::MeshQuality;
    use crate::moose::render::MooseAssets;
    use crate::moose::scene::{turntable_angle, view_camera};

    fn turned(yaw: f32) -> ViewTarget {
        ViewTarget { yaw, ..ViewTarget::default() }
    }

    fn home() -> ViewTarget {
        ViewTarget { home: true, ..ViewTarget::default() }
    }

    #[test]
    fn an_untouched_handle_gives_no_view() {
        let h = ViewHandle::open();
        let mut d = ViewDriver::default();
        for f in 0..10 {
            assert_eq!(d.step(&h, turntable_angle(f), 0.016), None);
        }
        h.set(ViewTarget::default()); // no change is not a touch
        assert_eq!(h.epoch(), 0);
        assert_eq!(d.step(&h, 0.0, 0.016), None);
        assert!(d.settled(&h));
    }

    #[test]
    fn input_outside_a_run_is_dropped() {
        let h = ViewHandle::default();
        h.set(turned(1.0));
        assert_eq!(h.epoch(), 0);
        h.begin();
        h.set(turned(1.0));
        assert_eq!(h.epoch(), 1);
        h.set(turned(1.0));
        assert_eq!(h.epoch(), 1, "the same target again is not a change");
        h.end();
        h.set(turned(2.0));
        assert_eq!((h.epoch(), h.target()), (1, turned(1.0)));
        h.begin();
        assert_eq!((h.epoch(), h.target()), (0, ViewTarget::default()));
        assert!(!h.moved());
    }

    #[test]
    fn holding_cancels_the_turntable_at_any_frame_rate() {
        for (frames, dt) in [(30, 1.0 / 30.0), (300, 1.0 / 300.0), (900, 1.0 / 900.0)] {
            let h = ViewHandle::open();
            let mut d = ViewDriver::default();
            h.set(ViewTarget { held: true, ..ViewTarget::default() });
            let start = turntable_angle(3000);
            for i in 0..frames {
                // passes through the turntable's wrap at frame 3600
                let angle = turntable_angle(3000 + i);
                let v = d.step(&h, angle, dt).expect("held");
                assert!(wrap_pi(angle + v.yaw - start).abs() < 1e-3, "frame {i} of {frames}: {}", angle + v.yaw);
            }
            // Released, the model turns with the turntable again from where it was let go.
            h.set(turned(0.0));
            let a = d.step(&h, turntable_angle(3000 + frames), dt).expect("view").yaw;
            let b = d.step(&h, turntable_angle(3001 + frames), dt).expect("view").yaw;
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn the_easing_does_not_depend_on_the_frame_rate() {
        let h = ViewHandle::open();
        h.set(ViewTarget { yaw: 1.0, pitch: 0.4, zoom: 0.8, pan: [0.5, -0.2], ..ViewTarget::default() });
        let (mut a, mut b) = (ViewDriver::default(), ViewDriver::default());
        let mut fine = ViewOffset::ZERO;
        for _ in 0..10 {
            fine = a.step(&h, 0.0, 0.001).expect("view");
        }
        let coarse = b.step(&h, 0.0, 0.01).expect("view");
        for (x, y) in [
            (fine.yaw, coarse.yaw),
            (fine.pitch, coarse.pitch),
            (fine.zoom, coarse.zoom),
            (fine.pan[0], coarse.pan[0]),
            (fine.pan[1], coarse.pan[1]),
        ] {
            assert!((x - y).abs() < 1e-3, "{fine:?} {coarse:?}");
        }
    }

    #[test]
    fn a_reset_returns_to_no_view() {
        let h = ViewHandle::open();
        let mut d = ViewDriver::default();
        h.set(ViewTarget { yaw: 9.0, pitch: 0.5, zoom: 1.0, held: true, ..ViewTarget::default() });
        for f in 0..200 {
            assert!(d.step(&h, turntable_angle(f), 0.016).is_some());
        }
        h.set(home());
        assert!(!d.settled(&h));
        let mut f = 200;
        while d.step(&h, turntable_angle(f), 0.016).is_some() {
            f += 1;
            assert!(f < 2000, "never arrived");
        }
        assert!(d.settled(&h));
        assert_eq!(d.step(&h, turntable_angle(f + 1), 0.016), None);
    }

    #[test]
    fn the_driver_settles_on_its_target() {
        let h = ViewHandle::open();
        let mut d = ViewDriver::default();
        h.set(turned(1.0));
        assert!(!d.settled(&h));
        for _ in 0..600 {
            d.step(&h, 0.0, 0.016);
        }
        assert!(d.settled(&h));
    }

    #[test]
    fn hostile_input_is_zeroed_or_clamped() {
        let h = ViewHandle::open();
        h.set(ViewTarget {
            yaw: f32::NAN,
            pitch: f32::INFINITY,
            zoom: f32::NEG_INFINITY,
            pan: [f32::NAN, f32::INFINITY],
            ..ViewTarget::default()
        });
        assert_eq!(h.target(), ViewTarget::default());
        h.set(ViewTarget { yaw: 1e30, pitch: 1e30, zoom: 1e30, pan: [1e30, 1e30], ..ViewTarget::default() });
        let t = h.target();
        assert_eq!((t.yaw, t.pitch, t.zoom, t.pan[0]), (YAW_BOUND, PITCH_LIMITS.1, ZOOM_LIMITS.1, PAN_X_LIMIT));
        let target_y = CAMERA_TARGET.y + t.pan[1] * (BASE_PITCH + t.pitch).cos();
        assert!((target_y - TARGET_Y_LIMITS.1).abs() < 1e-4, "{target_y}");
        assert_eq!(t.limited(), t, "limiting twice changes nothing");
        let v = ViewOffset { yaw: f32::NAN, pitch: -1e30, zoom: f32::NAN, pan: [-1e30, -1e30] }.limited();
        assert!(v.yaw == 0.0 && v.pitch.is_finite() && v.pan.iter().all(|p| p.is_finite()), "{v:?}");
    }

    /// Every corner and edge point of the box of inputs, including those that the limits fold back.
    fn limit_box() -> Vec<ViewOffset> {
        let steps = |lo: f32, hi: f32| (0..=8).map(move |i| lo + (hi - lo) * i as f32 / 8.0);
        let mut all = Vec::new();
        for pitch in steps(-0.5, 1.5) {
            for zoom in [-1.0, 0.0, 2.0] {
                for x in [-3.0, 0.0, 3.0] {
                    for y in steps(-5.0, 5.0) {
                        all.push(ViewOffset { yaw: 0.0, pitch, zoom, pan: [x, y] });
                    }
                }
            }
        }
        all
    }

    #[test]
    fn the_camera_stays_above_the_floor_everywhere() {
        for v in limit_box() {
            let (eye, target, fov) = view_camera(&v);
            assert!(eye.y >= EYE_Y_MIN, "{v:?}: eye {eye:?}");
            assert!((TARGET_Y_LIMITS.0 - 1e-4..=TARGET_Y_LIMITS.1 + 1e-4).contains(&target.y), "{v:?}: {target:?}");
            assert!(fov > 0.0 && fov < PI);
        }
    }

    #[test]
    fn the_model_never_reaches_the_near_plane() {
        let assets = MooseAssets::build(MeshQuality::Low, 1);
        // Named one by one, so that a new mesh part cannot be left out unnoticed.
        let crate::moose::mesh::MooseMeshes { body, antlers, hooves, eyes, lids } = &assets.meshes;
        let (mut radius, mut low, mut high) = (0.0f32, f32::MAX, f32::MIN);
        for v in [body, antlers, hooves, eyes, lids].into_iter().flat_map(|x| &x.vertices) {
            radius = radius.max(v.pos[0].hypot(v.pos[2]));
            low = low.min(v.pos[1]);
            high = high.max(v.pos[1]);
        }
        // Whatever the yaw, the model is inside this cylinder (plus a margin for the strands).
        let (radius, low, high) = (radius + 0.3, low - 0.3, high + 0.3);
        for v in limit_box() {
            let (eye, target, _) = view_camera(&v);
            let forward = (target - eye).normalize();
            for y in [low, high] {
                let nearest = -radius * forward.x.hypot(forward.z) + y * forward.y - eye.dot(forward);
                assert!(nearest > 1.0, "{v:?}: nearest depth {nearest}");
            }
        }
    }
}
