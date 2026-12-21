//! Clocks and the suspend/stall detector.
//!
//! `CLOCK_BOOTTIME` and the wall clock both keep running while the machine sleeps, so neither alone shows
//! a suspend. `CLOCK_MONOTONIC` stops during suspend: `boottime delta - monotonic delta` is the time the
//! machine spent asleep. A large delta on *all* clocks means the recorder itself did not run (overload,
//! `SIGSTOP`, scheduling starvation). A wall delta that disagrees with the boot delta means the wall clock
//! was stepped (NTP, manual change); that is not a hole in the data but it is worth an event, because
//! wall-time alignment with the journal depends on it.

use hypsicare_core::Timestamp;
use parking_lot::Mutex;
use std::fmt::Debug;
use std::time::Duration;

/// One reading of the three clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockReading {
    /// Wall and boot clock, as stored in records.
    pub ts: Timestamp,
    /// `CLOCK_MONOTONIC` in nanoseconds (does not advance while the system is suspended).
    pub monotonic_ns: u64,
}

/// Source of [`ClockReading`]s; replaceable so tests can simulate suspend and clock steps.
pub trait Clock: Send + Sync + Debug {
    /// Reads all clocks now.
    fn read(&self) -> ClockReading;
}

/// The real system clocks.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn read(&self) -> ClockReading {
        let ts = Timestamp::now();
        let m = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let monotonic_ns = u64::try_from(m.tv_sec)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(m.tv_nsec).unwrap_or(0));
        ClockReading { ts, monotonic_ns }
    }
}

/// The real clocks plus adjustable offsets, for tests: [`ManualClock::suspend`] makes wall and boot time
/// jump without the monotonic clock moving (what a real suspend does), [`ManualClock::step_wall`] moves
/// only the wall clock.
#[derive(Debug, Default)]
pub struct ManualClock {
    skew: Mutex<(i64, u64, u64)>,
}

impl ManualClock {
    /// A clock that starts equal to the system clock.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Simulates a suspend of `d`: wall and boot clock advance, the monotonic clock does not.
    pub fn suspend(&self, d: Duration) {
        let mut s = self.skew.lock();
        s.0 = s.0.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        s.1 = s.1.saturating_add(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    }

    /// Simulates the recorder not running for `d` (overload, `SIGSTOP`): every clock advances, the monotonic
    /// one included, so the jump is not a suspend.
    pub fn stall(&self, d: Duration) {
        let mut s = self.skew.lock();
        s.0 = s.0.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        s.1 = s.1.saturating_add(ns);
        s.2 = s.2.saturating_add(ns);
    }

    /// Steps only the wall clock by `ms` milliseconds (positive or negative).
    pub fn step_wall(&self, ms: i64) {
        let mut s = self.skew.lock();
        s.0 = s.0.saturating_add(ms);
    }
}

impl Clock for ManualClock {
    fn read(&self) -> ClockReading {
        let mut r = SystemClock.read();
        let s = *self.skew.lock();
        r.ts.wall_ms = r.ts.wall_ms.saturating_add(s.0);
        r.ts.boot_ns = r.ts.boot_ns.saturating_add(s.1);
        r.monotonic_ns = r.monotonic_ns.saturating_add(s.2);
        r
    }
}

/// What the detector found between two observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapKind {
    /// The machine slept for about this long (boot clock advanced, monotonic clock did not).
    Suspend {
        /// Estimated time asleep.
        asleep: Duration,
    },
    /// The recorder did not run for this long without a suspend: overload or scheduling delay.
    Stall {
        /// Monotonic time between the two observations.
        elapsed: Duration,
    },
}

/// A hole in the recording found by [`GapDetector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedGap {
    /// Last observation before the hole.
    pub from: Timestamp,
    /// First observation after it.
    pub to: Timestamp,
    /// What caused it.
    pub kind: GapKind,
}

impl DetectedGap {
    /// Text stored in `Record::Gap.reason`.
    #[must_use]
    pub fn reason(&self) -> String {
        match self.kind {
            GapKind::Suspend { asleep } => format!(
                "system suspended (about {:.1} s asleep; boot clock advanced, monotonic clock did not): sampling resumed after wake-up",
                asleep.as_secs_f64()
            ),
            GapKind::Stall { elapsed } => format!(
                "recorder did not run for {:.1} s (overload or scheduling stall, not a suspend): samples in this interval were not taken",
                elapsed.as_secs_f64()
            ),
        }
    }
}

/// A wall-clock step found by [`GapDetector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WallStep {
    /// When it was noticed.
    pub at: Timestamp,
    /// Size of the step in milliseconds (positive: clock jumped forward).
    pub step_ms: i64,
}

/// Findings of one observation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observation {
    /// Holes in the recording.
    pub gaps: Vec<DetectedGap>,
    /// Wall-clock steps.
    pub wall_step: Option<WallStep>,
}

/// Thresholds of the detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GapConfig {
    /// Smallest time asleep that counts as a suspend.
    pub suspend_threshold: Duration,
    /// Smallest monotonic delay between two observations that counts as a stall.
    pub stall_threshold: Duration,
    /// Smallest disagreement between wall and boot clock that counts as a wall-clock step.
    pub wall_step_threshold: Duration,
}

impl Default for GapConfig {
    fn default() -> Self {
        Self {
            suspend_threshold: Duration::from_secs(1),
            stall_threshold: Duration::from_secs(3),
            wall_step_threshold: Duration::from_secs(1),
        }
    }
}

/// Compares consecutive clock readings (call it from a loop that normally runs every few hundred
/// milliseconds).
#[derive(Debug)]
pub struct GapDetector {
    cfg: GapConfig,
    last: Option<ClockReading>,
}

impl GapDetector {
    /// A detector without a previous observation.
    #[must_use]
    pub fn new(cfg: GapConfig) -> Self {
        Self { cfg, last: None }
    }

    /// Forgets the previous observation (use when the loop was deliberately paused).
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Records an observation and reports what happened since the previous one.
    pub fn observe(&mut self, now: ClockReading) -> Observation {
        let mut out = Observation::default();
        let Some(prev) = self.last.replace(now) else { return out };
        let d_boot = now.ts.boot_ns.saturating_sub(prev.ts.boot_ns);
        let d_mono = now.monotonic_ns.saturating_sub(prev.monotonic_ns);
        let asleep = Duration::from_nanos(d_boot.saturating_sub(d_mono));
        if asleep >= self.cfg.suspend_threshold {
            out.gaps.push(DetectedGap { from: prev.ts, to: now.ts, kind: GapKind::Suspend { asleep } });
        }
        let awake = Duration::from_nanos(d_mono);
        if awake >= self.cfg.stall_threshold {
            out.gaps.push(DetectedGap { from: prev.ts, to: now.ts, kind: GapKind::Stall { elapsed: awake } });
        }
        let d_wall_ms = now.ts.wall_ms.saturating_sub(prev.ts.wall_ms);
        let d_boot_ms = i64::try_from(d_boot / 1_000_000).unwrap_or(i64::MAX);
        let step_ms = d_wall_ms.saturating_sub(d_boot_ms);
        if step_ms.unsigned_abs() >= u64::try_from(self.cfg.wall_step_threshold.as_millis()).unwrap_or(u64::MAX) {
            out.wall_step = Some(WallStep { at: now.ts, step_ms });
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(wall_ms: i64, boot_s: u64, mono_s: u64) -> ClockReading {
        ClockReading { ts: Timestamp::new(wall_ms, boot_s * 1_000_000_000), monotonic_ns: mono_s * 1_000_000_000 }
    }

    #[test]
    fn steady_clocks_report_nothing() {
        let mut d = GapDetector::new(GapConfig::default());
        assert_eq!(d.observe(r(1_000_000, 100, 100)), Observation::default());
        assert_eq!(d.observe(r(1_000_000 + 250, 100, 100)), Observation::default());
    }

    #[test]
    fn suspend_is_boot_ahead_of_monotonic() {
        let mut d = GapDetector::new(GapConfig::default());
        d.observe(r(1_000_000, 100, 100));
        let o = d.observe(r(1_000_000 + 600_000, 700, 100));
        assert_eq!(o.gaps.len(), 1);
        assert_eq!(o.gaps[0].kind, GapKind::Suspend { asleep: Duration::from_secs(600) });
        assert!(o.gaps[0].reason().contains("suspended"));
        assert!(o.wall_step.is_none(), "wall and boot agree, so no step");
    }

    #[test]
    fn a_stall_moves_every_clock() {
        let mut d = GapDetector::new(GapConfig::default());
        d.observe(r(1_000_000, 100, 100));
        let o = d.observe(r(1_000_000 + 7_000, 107, 107));
        assert_eq!(o.gaps.len(), 1);
        assert_eq!(o.gaps[0].kind, GapKind::Stall { elapsed: Duration::from_secs(7) });
    }

    #[test]
    fn wall_step_is_not_a_gap() {
        let mut d = GapDetector::new(GapConfig::default());
        d.observe(r(1_000_000, 100, 100));
        let o = d.observe(r(1_000_000 - 3_600_000, 100, 100));
        assert!(o.gaps.is_empty());
        assert_eq!(o.wall_step.map(|w| w.step_ms), Some(-3_600_000));
    }

    #[test]
    fn manual_clock_models_a_stall_as_every_clock_moving() {
        let c = ManualClock::new();
        let a = c.read();
        c.stall(Duration::from_secs(8));
        let b = c.read();
        let mut d = GapDetector::new(GapConfig::default());
        d.observe(a);
        let o = d.observe(b);
        assert_eq!(o.gaps.len(), 1, "{o:?}");
        assert!(matches!(o.gaps[0].kind, GapKind::Stall { elapsed } if elapsed >= Duration::from_secs(8)));
        assert!(o.wall_step.is_none());
    }

    #[test]
    fn manual_clock_models_suspend() {
        let c = ManualClock::new();
        let a = c.read();
        c.suspend(Duration::from_secs(30));
        let b = c.read();
        let mut d = GapDetector::new(GapConfig::default());
        d.observe(a);
        let o = d.observe(b);
        assert_eq!(o.gaps.len(), 1);
        assert!(matches!(o.gaps[0].kind, GapKind::Suspend { asleep } if asleep >= Duration::from_secs(29)));
    }
}
