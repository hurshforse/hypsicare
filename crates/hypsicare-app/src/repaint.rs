//! Repaint policy (UI_DESIGN principle 4): the UI stays calm under load.
//!
//! Live data arrives continuously, so the window must repaint on a timer. The timer rate is a cap: 30 Hz
//! by default, 10 Hz when the window is not focused, and 4 Hz while a CPU or RAM test runs unless the user
//! is interacting. Input events always repaint immediately (egui does that by itself); this policy only
//! decides how soon the *next idle* frame is requested with `request_repaint_after`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How background threads wake the UI **without breaking the repaint cap**.
///
/// A job that finishes or a recorder poll that changes the status calls [`RepaintGate::wake`] instead of
/// `ctx.request_repaint()`. `wake` asks for a repaint *after* the policy's current interval, never at
/// once, so a burst of completions cannot push the UI past 30 Hz (10 Hz unfocused, 4 Hz during a CPU/RAM
/// test). The shell sets the interval every frame from [`RepaintPolicy::interval`]. Input events still
/// repaint immediately: egui does that by itself.
#[derive(Clone)]
pub struct RepaintGate {
    wake: Arc<dyn Fn(Duration) + Send + Sync>,
    min_interval_ms: Arc<AtomicU64>,
}

impl std::fmt::Debug for RepaintGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepaintGate").field("min_interval", &self.min_interval()).finish()
    }
}

impl RepaintGate {
    /// A gate that wakes `ctx`.
    #[must_use]
    pub fn new(ctx: egui::Context) -> Self {
        Self::from_fn(move |d| ctx.request_repaint_after(d))
    }

    /// A gate that calls `wake(delay)` (tests observe the delay).
    #[must_use]
    pub fn from_fn(wake: impl Fn(Duration) + Send + Sync + 'static) -> Self {
        Self { wake: Arc::new(wake), min_interval_ms: Arc::new(AtomicU64::new(33)) }
    }

    /// Sets the shortest time between two repaints the background threads may cause.
    pub fn set_min_interval(&self, d: Duration) {
        self.min_interval_ms.store(u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1), Ordering::Relaxed);
    }

    /// The current shortest interval.
    #[must_use]
    pub fn min_interval(&self) -> Duration {
        Duration::from_millis(self.min_interval_ms.load(Ordering::Relaxed))
    }

    /// Asks for a repaint after [`RepaintGate::min_interval`].
    pub fn wake(&self) {
        (self.wake)(self.min_interval());
    }
}

/// The configurable rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepaintPolicy {
    /// Normal cap in frames per second.
    pub cap_hz: u32,
    /// Cap while the window is not focused.
    pub unfocused_hz: u32,
    /// Cap while a CPU or RAM test runs and the user is idle.
    pub heavy_test_hz: u32,
}

impl Default for RepaintPolicy {
    fn default() -> Self {
        Self { cap_hz: 30, unfocused_hz: 10, heavy_test_hz: 4 }
    }
}

/// What the policy needs to know about the current moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepaintInputs {
    /// The window has keyboard focus.
    pub focused: bool,
    /// The user did something (pointer, key, scroll) in the last moments.
    pub interacting: bool,
    /// A CPU or RAM test is running.
    pub cpu_ram_test_running: bool,
}

/// How long after the last input the user still counts as interacting.
pub const INTERACTION_GRACE: Duration = Duration::from_millis(1500);

impl RepaintPolicy {
    /// A policy with a user-chosen cap (clamped to 5..=60 Hz); the other rates never exceed it.
    #[must_use]
    pub fn with_cap(cap_hz: u32) -> Self {
        let cap = cap_hz.clamp(5, 60);
        let d = Self::default();
        Self { cap_hz: cap, unfocused_hz: d.unfocused_hz.min(cap), heavy_test_hz: d.heavy_test_hz.min(cap) }
    }

    /// The frame rate to aim for in the given situation.
    #[must_use]
    pub fn rate_hz(&self, i: RepaintInputs) -> u32 {
        let mut hz = self.cap_hz;
        if !i.focused {
            hz = hz.min(self.unfocused_hz);
        }
        if i.cpu_ram_test_running && !i.interacting {
            hz = hz.min(self.heavy_test_hz);
        }
        hz.max(1)
    }

    /// The delay before the next idle repaint.
    #[must_use]
    pub fn interval(&self, i: RepaintInputs) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.rate_hz(i)))
    }
}

/// Measures frames per second over one-second windows.
#[derive(Debug, Clone, Default)]
pub struct FpsMeter {
    window_start: Option<f64>,
    frames: u32,
    fps: f32,
}

impl FpsMeter {
    /// Records a frame at `now` (seconds).
    pub fn frame(&mut self, now: f64) {
        let start = *self.window_start.get_or_insert(now);
        self.frames += 1;
        let dt = now - start;
        if dt >= 1.0 {
            self.fps = self.frames as f32 / dt as f32;
            self.frames = 0;
            self.window_start = Some(now);
        }
    }

    /// The last measured rate, or `None` before the first full second.
    #[must_use]
    pub fn fps(&self) -> Option<f32> {
        (self.fps > 0.0).then_some(self.fps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inp(focused: bool, interacting: bool, test: bool) -> RepaintInputs {
        RepaintInputs { focused, interacting, cpu_ram_test_running: test }
    }

    #[test]
    fn background_wakeups_respect_the_policy_interval_instead_of_repainting_at_once() {
        use std::sync::Mutex;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = Arc::clone(&seen);
        let gate = RepaintGate::from_fn(move |d| s2.lock().expect("lock").push(d));
        let p = RepaintPolicy::default();
        gate.set_min_interval(p.interval(inp(true, false, false)));
        gate.wake();
        gate.set_min_interval(p.interval(inp(true, false, true)));
        gate.wake();
        gate.set_min_interval(p.interval(inp(false, false, false)));
        gate.wake();
        let v = seen.lock().expect("lock").clone();
        assert_eq!(v, [Duration::from_millis(33), Duration::from_millis(250), Duration::from_millis(100)]);
        assert!(v.iter().all(|d| !d.is_zero()), "never an immediate repaint request");
    }

    #[test]
    fn defaults_follow_the_design() {
        let p = RepaintPolicy::default();
        assert_eq!(p.rate_hz(inp(true, false, false)), 30);
        assert_eq!(p.rate_hz(inp(false, false, false)), 10);
        assert_eq!(p.rate_hz(inp(true, false, true)), 4);
        assert_eq!(p.rate_hz(inp(true, true, true)), 30, "interacting lifts the 4 Hz limit");
        assert_eq!(p.rate_hz(inp(false, false, true)), 4);
        assert_eq!(p.rate_hz(inp(false, true, true)), 10);
    }

    #[test]
    fn interval_is_the_inverse_of_the_rate() {
        let p = RepaintPolicy::default();
        assert_eq!(p.interval(inp(true, false, true)), Duration::from_millis(250));
        let d = p.interval(inp(true, false, false));
        assert!((d.as_secs_f64() - 1.0 / 30.0).abs() < 1e-9);
    }

    #[test]
    fn a_user_cap_bounds_everything_and_is_clamped() {
        let p = RepaintPolicy::with_cap(2);
        assert_eq!(p.cap_hz, 5);
        let p = RepaintPolicy::with_cap(1000);
        assert_eq!(p.cap_hz, 60);
        let p = RepaintPolicy::with_cap(6);
        assert!(p.unfocused_hz <= 6 && p.heavy_test_hz <= 6);
        for f in [false, true] {
            for i in [false, true] {
                for t in [false, true] {
                    let r = p.rate_hz(inp(f, i, t));
                    assert!((1..=6).contains(&r));
                }
            }
        }
    }

    #[test]
    fn fps_meter_measures_whole_seconds() {
        let mut m = FpsMeter::default();
        for k in 0..=60 {
            m.frame(f64::from(k) / 30.0);
        }
        let f = m.fps().expect("one second passed");
        assert!((f - 30.0).abs() < 1.5, "{f}");
        assert!(FpsMeter::default().fps().is_none());
    }
}
