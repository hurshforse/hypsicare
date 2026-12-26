//! Repaint policy (UI_DESIGN principle 4): the UI stays calm under load.
//!
//! A frame costs CPU time, so the window is drawn only when there is something new. Three rates:
//!
//! - **the cap** ([`RepaintPolicy::rate_hz`]) while the user interacts: 30 Hz by default, 10 Hz when the
//!   window is not focused, and 4 Hz while a CPU or RAM test runs unless the user is interacting;
//! - **the wake delay** ([`RepaintPolicy::wake_delay`]) after which a finished background job is shown: one
//!   frame at the cap, so an answer is never late;
//! - **the heartbeat** ([`RepaintPolicy::heartbeat_hz`]) when nothing happens: 2 Hz, 4 Hz for fast sampling
//!   or while a test runs, 1 Hz unfocused. Frames drain the sampler's queue and move the clocks; a hidden
//!   window has none, and [`crate::app::HypsicareApp::while_hidden`] drains the queue instead.
//!
//! Input events always repaint immediately (egui does that by itself). A view that animates or waits for
//! something without a wake of its own asks for its next frame with `request_repaint_after`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// How background threads wake the UI **without breaking the repaint cap**.
///
/// A job that finishes or a recorder poll that changes the status calls [`RepaintGate::wake`] instead of
/// `ctx.request_repaint()`. `wake` asks for a repaint *after* the policy's wake delay, never at once, so a
/// burst of completions cannot push the UI past 30 Hz (10 Hz unfocused, 4 Hz during a CPU/RAM test). The
/// shell sets the delay every frame from [`RepaintPolicy::wake_delay`], which is not the slow heartbeat.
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
    /// Heartbeat of a focused window in which nothing happens.
    pub idle_hz: u32,
    /// Heartbeat while a test runs (its progress has no other wake) or the sampling is faster than
    /// [`FAST_SAMPLING`].
    pub idle_fast_hz: u32,
    /// Heartbeat while the window is not focused.
    pub idle_unfocused_hz: u32,
}

impl Default for RepaintPolicy {
    fn default() -> Self {
        Self { cap_hz: 30, unfocused_hz: 10, heavy_test_hz: 4, idle_hz: 2, idle_fast_hz: 4, idle_unfocused_hz: 1 }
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
    /// Any test is running or starting.
    pub test_active: bool,
    /// The time between two samples.
    pub sampling: Duration,
}

/// How long after the last input the user still counts as interacting.
pub const INTERACTION_GRACE: Duration = Duration::from_millis(1500);

/// Samples that come faster than this get the faster heartbeat.
pub const FAST_SAMPLING: Duration = Duration::from_millis(500);

impl RepaintPolicy {
    /// A policy with a user-chosen cap (clamped to 5..=60 Hz); the other rates never exceed it.
    #[must_use]
    pub fn with_cap(cap_hz: u32) -> Self {
        let cap = cap_hz.clamp(5, 60);
        let d = Self::default();
        Self { cap_hz: cap, unfocused_hz: d.unfocused_hz.min(cap), heavy_test_hz: d.heavy_test_hz.min(cap), ..d }
    }

    /// The most frames per second in the given situation.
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

    /// The frames per second while nothing happens; never above [`RepaintPolicy::rate_hz`].
    #[must_use]
    pub fn heartbeat_hz(&self, i: RepaintInputs) -> u32 {
        let hz = if i.test_active || i.cpu_ram_test_running {
            self.idle_fast_hz
        } else if !i.focused {
            self.idle_unfocused_hz
        } else if i.sampling < FAST_SAMPLING {
            self.idle_fast_hz
        } else {
            self.idle_hz
        };
        hz.min(self.rate_hz(i)).max(1)
    }

    /// How soon a finished background job may wake the window.
    #[must_use]
    pub fn wake_delay(&self, i: RepaintInputs) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.rate_hz(i)))
    }

    /// The delay before the next frame when nothing asks for one sooner.
    #[must_use]
    pub fn next_frame(&self, i: RepaintInputs) -> Duration {
        let hz = if i.interacting { self.rate_hz(i) } else { self.heartbeat_hz(i) };
        Duration::from_secs_f64(1.0 / f64::from(hz))
    }
}

/// A pause between two frames from which on the window counts as idle: just under the fastest heartbeat.
const IDLE_GAP: f64 = 0.22;

/// Measures frames per second over one-second windows of steady drawing.
#[derive(Debug, Clone, Default)]
pub struct FpsMeter {
    last: Option<f64>,
    window_start: f64,
    frames: u32,
    fps: Option<f32>,
}

impl FpsMeter {
    /// Records a frame at `now` (seconds).
    pub fn frame(&mut self, now: f64) {
        let gap = self.last.replace(now).map_or(f64::INFINITY, |l| now - l);
        if gap >= IDLE_GAP {
            // frames before the pause say nothing about what follows it
            (self.window_start, self.frames, self.fps) = (now, 0, None);
            return;
        }
        self.frames += 1;
        let dt = now - self.window_start;
        if dt >= 1.0 {
            self.fps = Some(self.frames as f32 / dt as f32);
            (self.window_start, self.frames) = (now, 0);
        }
    }

    /// The last measured rate; `None` while the window is only refreshed now and then (idle).
    #[must_use]
    pub fn fps(&self) -> Option<f32> {
        self.fps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn inp(focused: bool, interacting: bool, test: bool) -> RepaintInputs {
        RepaintInputs { focused, interacting, cpu_ram_test_running: test, test_active: test, sampling: SECOND }
    }

    #[test]
    fn a_finished_job_is_shown_within_a_frame_of_the_cap_however_slow_the_heartbeat_is() {
        use std::sync::Mutex;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = Arc::clone(&seen);
        let gate = RepaintGate::from_fn(move |d| s2.lock().expect("lock").push(d));
        let p = RepaintPolicy::default();
        for i in [inp(true, false, false), inp(true, false, true), inp(false, false, false)] {
            assert!(p.next_frame(i) >= Duration::from_millis(250), "nothing happens: the heartbeat");
            gate.set_min_interval(p.wake_delay(i));
            gate.wake();
        }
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
    fn an_idle_window_only_has_its_heartbeat() {
        let p = RepaintPolicy::default();
        assert_eq!(p.next_frame(inp(true, false, false)), Duration::from_millis(500));
        assert_eq!(p.next_frame(inp(false, false, false)), SECOND);
        let fast = RepaintInputs { sampling: Duration::from_millis(250), ..inp(true, false, false) };
        assert_eq!(p.next_frame(fast), Duration::from_millis(250));
        assert_eq!(p.next_frame(RepaintInputs { focused: false, ..fast }), SECOND);
        // the progress of a test is drained by the frames, focused or not
        let gpu = RepaintInputs { test_active: true, ..inp(false, false, false) };
        assert_eq!(p.next_frame(gpu), Duration::from_millis(250));
        assert_eq!(p.next_frame(inp(true, false, true)), Duration::from_millis(250));
    }

    #[test]
    fn interacting_draws_at_the_cap() {
        let p = RepaintPolicy::default();
        let d = p.next_frame(inp(true, true, false));
        assert!((d.as_secs_f64() - 1.0 / 30.0).abs() < 1e-9);
        assert_eq!(p.next_frame(inp(false, true, false)), Duration::from_millis(100));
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
                    let i = inp(f, i, t);
                    assert!((1..=6).contains(&p.rate_hz(i)));
                    assert!((1..=p.rate_hz(i)).contains(&p.heartbeat_hz(i)));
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

    #[test]
    fn fps_meter_calls_the_heartbeat_idle_at_once_and_a_job_wake_changes_nothing() {
        let mut m = FpsMeter::default();
        for k in 0..=60 {
            m.frame(f64::from(k) / 30.0);
        }
        m.frame(2.5);
        assert_eq!(m.fps(), None, "no rate in between on the way down");
        // two jobs a second, each shown 33 ms after a beat
        for k in 0..20 {
            let t = 3.0 + f64::from(k) * 0.5;
            m.frame(t);
            m.frame(t + 0.033);
            assert_eq!(m.fps(), None);
        }
    }
}
