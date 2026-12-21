//! Small helpers shared by the collectors (crate-private).

use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, Timestamp, Unavailable, Unit};

/// Accumulates the samples of one `sample()` call under a single timestamp.
pub(crate) struct Out {
    pub(crate) ts: Timestamp,
    pub(crate) samples: Vec<Sample>,
}

impl Out {
    /// Starts a batch stamped now.
    pub(crate) fn new() -> Self {
        Self { ts: Timestamp::now(), samples: Vec::new() }
    }

    /// Adds one reading.
    pub(crate) fn put(&mut self, id: &MetricId, value: Reading<f64>) {
        self.samples.push(Sample { ts: self.ts, metric: id.clone(), value });
    }

    /// Adds a finite value (non-finite becomes `Unavailable(Error)`).
    pub(crate) fn put_num(&mut self, id: &MetricId, value: f64) {
        self.put(id, Reading::finite(value));
    }
}

/// The timestamp to attach to a counter *immediately before it is read*. Rates divide by the time between two
/// reads of the same counter, so each counter gets its own stamp instead of sharing the start of the batch.
/// Unit tests can install a scripted clock ([`test_clock`]).
pub(crate) fn now() -> Timestamp {
    #[cfg(test)]
    if let Some(t) = test_clock::tick() {
        return t;
    }
    Timestamp::now()
}

/// A scripted clock for tests: every call of [`now`] on this thread advances it by a fixed step.
#[cfg(test)]
pub(crate) mod test_clock {
    use hypsicare_core::Timestamp;
    use std::cell::Cell;

    thread_local! {
        static CLOCK: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
    }

    /// Starts a clock at 1000 s that advances `step_ms` per [`now`](super::now) call; returns a guard that
    /// removes it again.
    pub(crate) fn install(step_ms: u64) -> impl Drop {
        CLOCK.with(|c| c.set(Some((step_ms * 1_000_000, 1_000_000_000_000))));
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CLOCK.with(|c| c.set(None));
            }
        }
        Reset
    }

    pub(crate) fn tick() -> Option<Timestamp> {
        CLOCK.with(|c| {
            let (step, cur) = c.get()?;
            c.set(Some((step, cur + step)));
            Some(Timestamp::new(1_700_000_000_000 + (cur / 1_000_000) as i64, cur))
        })
    }
}

/// Builds a [`MetricDesc`].
pub(crate) fn desc(
    id: &MetricId,
    unit: Unit,
    label: impl Into<String>,
    source: impl Into<String>,
    confidence: Confidence,
) -> MetricDesc {
    MetricDesc { id: id.clone(), unit, label: label.into(), source: source.into(), mapping_confidence: confidence }
}

/// `prefix.seg1.seg2...` with every segment sanitised.
pub(crate) fn id_of(parts: &[&str]) -> MetricId {
    let cleaned: Vec<String> = parts.iter().map(|p| MetricId::sanitize_segment(p)).collect();
    MetricId(cleaned.join("."))
}

/// `Reading<u64>` to `Reading<f64>` (lossy above 2^53, which no counter here reaches in practice).
pub(crate) fn to_f64(r: Reading<u64>) -> Reading<f64> {
    r.map(|v| v as f64)
}

/// Replaces a `NotPresent` reason by `to` (used when absence of a file means "kernel has no such feature").
pub(crate) fn not_present_as<T>(r: Reading<T>, to: Unavailable, detail: &str) -> Reading<T> {
    match r {
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
            Reading::Unavailable(Missing::with_detail(to, detail))
        }
        other => other,
    }
}

/// Parses an unsigned integer token.
pub(crate) fn parse_u64(s: &str) -> Option<u64> {
    s.trim().parse().ok()
}

/// Applies a decimal scale to an integer reading. Scales below one are applied as a division by the (rounded)
/// reciprocal so that `41850 * 1e-3` is exactly `41.85` instead of `41.850000000000005`.
pub(crate) fn scale_int(v: i64, scale: f64) -> Reading<f64> {
    if scale > 0.0 && scale < 1.0 {
        Reading::finite(v as f64 / (1.0 / scale).round())
    } else {
        Reading::finite(v as f64 * scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_segments_are_sanitised() {
        assert_eq!(id_of(&["net", "enp5s0", "rx_bps"]).0, "net.enp5s0.rx_bps");
        assert_eq!(id_of(&["hwmon", "Package id 0", "x.y"]).0, "hwmon.package_id_0.x_y");
        assert!(id_of(&["a", "", "!"]).is_well_formed());
    }

    #[test]
    fn decimal_scaling_is_exact() {
        assert_eq!(scale_int(41850, 1e-3), Reading::Value(41.85));
        assert_eq!(scale_int(950, 1e-3), Reading::Value(0.95));
        assert_eq!(scale_int(5_000_000, 1e-6), Reading::Value(5.0));
        assert_eq!(scale_int(350, 1e6), Reading::Value(350e6));
    }
}
