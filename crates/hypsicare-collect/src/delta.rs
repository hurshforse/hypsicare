//! Counter to rate conversion.
//!
//! Kernel counters are monotonic until they are not: a first sample has no predecessor, a counter can reset
//! (module reload, device re-plug) or wrap (32-bit and `max_energy_range_uj` style counters), and the device
//! can disappear altogether. [`DeltaTracker`] centralises that logic so each collector only decides what the
//! deltas mean. Intervals are measured on the boot clock carried in [`Timestamp`], never on wall time.

#[cfg(test)]
use hypsicare_core::Missing;
use hypsicare_core::{Reading, Timestamp, Unavailable};

/// How a counter behaves when it decreases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterWidth {
    /// A decrease is always a reset; the interval is discarded.
    Reset,
    /// A decrease close to the top of the range is a wrap at the given maximum (inclusive); the delta is
    /// computed modulo `max + 1`. A decrease from a small value is still a reset.
    WrapAt(u64),
}

/// The change of a set of counters over one interval.
#[derive(Debug, Clone, PartialEq)]
pub struct Delta<const N: usize> {
    /// Per-counter increase over the interval.
    pub delta: [u64; N],
    /// Interval length in seconds (boot clock), always `> 0`.
    pub secs: f64,
}

impl<const N: usize> Delta<N> {
    /// Per-second rate of counter `i`.
    #[must_use]
    pub fn rate(&self, i: usize) -> f64 {
        self.delta[i] as f64 / self.secs
    }
}

/// Smallest interval that is turned into a rate; shorter ones are too noisy to divide by.
const MIN_INTERVAL_SECS: f64 = 0.001;

/// Remembers the previous values of `N` counters read together.
#[derive(Debug, Clone)]
pub struct DeltaTracker<const N: usize> {
    prev: Option<(Timestamp, [u64; N])>,
    width: [CounterWidth; N],
}

impl<const N: usize> Default for DeltaTracker<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> DeltaTracker<N> {
    /// A tracker where every counter treats a decrease as a reset.
    #[must_use]
    pub fn new() -> Self {
        Self { prev: None, width: [CounterWidth::Reset; N] }
    }

    /// A tracker with explicit wrap behaviour per counter.
    #[must_use]
    pub fn with_widths(width: [CounterWidth; N]) -> Self {
        Self { prev: None, width }
    }

    /// Forgets the previous values: the next successful update is a "first sample" again.
    pub fn clear(&mut self) {
        self.prev = None;
    }

    /// Feeds the counters read at `ts`. A failed read clears the history (so a device that comes back is
    /// treated as a fresh start) and is passed through unchanged, which is how hot-unplug surfaces as
    /// `NotPresent`.
    pub fn update_reading(&mut self, ts: Timestamp, counters: Reading<[u64; N]>) -> Reading<Delta<N>> {
        match counters {
            Reading::Value(v) => self.update(ts, v),
            Reading::Unavailable(m) => {
                self.prev = None;
                Reading::Unavailable(m)
            }
        }
    }

    /// Feeds the counters read at `ts` and returns the delta against the previous call.
    ///
    /// * first call: `Unavailable(NotSampled)`;
    /// * counter decreased: wrap (if configured and plausible) or reset: `Unavailable(NotSampled)` with a
    ///   detail, and the new value becomes the baseline;
    /// * boot clock did not advance: `Unavailable(NotSampled)` and the baseline is kept.
    pub fn update(&mut self, ts: Timestamp, now: [u64; N]) -> Reading<Delta<N>> {
        let Some((prev_ts, prev)) = self.prev else {
            self.prev = Some((ts, now));
            return Reading::not_sampled();
        };
        let secs = ts.boot_ns.saturating_sub(prev_ts.boot_ns) as f64 / 1e9;
        if secs < MIN_INTERVAL_SECS {
            return Reading::missing_with(Unavailable::NotSampled, "sampling interval too short for a rate");
        }
        let mut delta = [0u64; N];
        for i in 0..N {
            if now[i] >= prev[i] {
                delta[i] = now[i] - prev[i];
                continue;
            }
            match self.width[i] {
                CounterWidth::WrapAt(max) if prev[i] > max / 2 && now[i] <= max / 2 && prev[i] <= max => {
                    delta[i] = (max - prev[i]).saturating_add(now[i]).saturating_add(1);
                }
                _ => {
                    self.prev = Some((ts, now));
                    return Reading::missing_with(Unavailable::NotSampled, "counter reset; rate resumes next sample");
                }
            }
        }
        self.prev = Some((ts, now));
        Reading::Value(Delta { delta, secs })
    }
}

/// Maps a [`Delta`] to a per-second rate of counter 0, scaled by `scale`.
#[must_use]
pub(crate) fn rate0(d: &Reading<Delta<1>>, scale: f64) -> Reading<f64> {
    match d {
        Reading::Value(d) => Reading::finite(d.rate(0) * scale),
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: u64) -> Timestamp {
        Timestamp::new(1_700_000_000_000 + ms as i64, ms * 1_000_000)
    }

    #[test]
    fn first_sample_is_not_sampled() {
        let mut t = DeltaTracker::<1>::new();
        assert_eq!(t.update(ts(0), [10]).missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        let d = t.update(ts(1000), [110]);
        let d = d.value().expect("delta");
        assert_eq!(d.delta, [100]);
        assert!((d.rate(0) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn reset_discards_interval_and_rebaselines() {
        let mut t = DeltaTracker::<1>::new();
        let _ = t.update(ts(0), [1000]);
        assert!(t.update(ts(1000), [5]).is_unavailable());
        let d = t.update(ts(2000), [25]);
        assert_eq!(d.value().map(|d| d.delta), Some([20]));
    }

    #[test]
    fn wrap_is_computed_modulo_range() {
        let mut t = DeltaTracker::with_widths([CounterWidth::WrapAt(1000)]);
        let _ = t.update(ts(0), [990]);
        let d = t.update(ts(1000), [9]);
        assert_eq!(d.value().map(|d| d.delta), Some([20]));
        // a drop from a small value is a reset, not a wrap
        let _ = t.update(ts(2000), [500]);
        assert!(t.update(ts(3000), [3]).is_unavailable());
    }

    #[test]
    fn failed_read_clears_history() {
        let mut t = DeltaTracker::<1>::new();
        let _ = t.update(ts(0), [1]);
        let gone = t.update_reading(ts(1000), Reading::Unavailable(Missing::not_present("x")));
        assert_eq!(gone.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        // replug: first sample again
        assert_eq!(
            t.update_reading(ts(2000), Reading::Value([50])).missing_reason().map(|m| m.kind),
            Some(Unavailable::NotSampled)
        );
    }

    #[test]
    fn zero_interval_keeps_baseline() {
        let mut t = DeltaTracker::<1>::new();
        let _ = t.update(ts(0), [1]);
        assert!(t.update(ts(0), [2]).is_unavailable());
        assert_eq!(t.update(ts(1000), [11]).value().map(|d| d.delta), Some([10]));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Whatever the counter does, a produced delta is never larger than the counter's range and the
        /// interval is positive; a decrease never yields a value.
        #[test]
        fn deltas_are_sane(values in proptest::collection::vec(0u64..1_000_000, 2..40), wrap in proptest::option::of(1000u64..1_000_000)) {
            let mut t = DeltaTracker::with_widths([wrap.map_or(CounterWidth::Reset, CounterWidth::WrapAt)]);
            let mut prev: Option<u64> = None;
            for (i, v) in values.iter().enumerate() {
                let ts = Timestamp::new(0, (i as u64 + 1) * 1_000_000_000);
                let r = t.update(ts, [*v]);
                match (prev, r) {
                    (None, r) => prop_assert!(r.is_unavailable()),
                    (Some(p), Reading::Value(d)) => {
                        prop_assert!(d.secs > 0.0);
                        if *v >= p {
                            prop_assert_eq!(d.delta[0], v - p);
                        } else {
                            prop_assert!(wrap.is_some_and(|m| p > m / 2));
                        }
                    }
                    (Some(p), Reading::Unavailable(_)) => prop_assert!(*v < p),
                }
                prev = Some(*v);
            }
        }
    }
}
