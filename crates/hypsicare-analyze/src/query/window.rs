//! Single-pass accumulation of many metrics over a window (used by the incident, previous-run, compare and
//! timeline modules, which each need dozens of metrics and must not rescan the session once per metric).

use super::types::MetricEntry;
use hypsicare_core::{MetricId, Reading, StatsAccumulator, TimeRange, Unavailable};
use std::collections::BTreeMap;

/// Most buckets a window keeps per metric.
pub(crate) const MAX_WINDOW_BUCKETS: usize = 4096;

/// Aggregate of the samples of one metric that fell into one time bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WindowBucket {
    pub(crate) n: u64,
    pub(crate) sum: f64,
    pub(crate) min: f64,
    pub(crate) max: f64,
    pub(crate) missing: u64,
}

impl WindowBucket {
    const EMPTY: Self = Self { n: 0, sum: 0.0, min: f64::INFINITY, max: f64::NEG_INFINITY, missing: 0 };

    pub(crate) fn mean(&self) -> Option<f64> {
        (self.n > 0).then(|| self.sum / self.n as f64)
    }
}

/// Everything accumulated for one metric.
#[derive(Debug, Clone)]
pub(crate) struct MetricAcc {
    pub(crate) entry: MetricEntry,
    pub(crate) buckets: Vec<WindowBucket>,
    pub(crate) stats: StatsAccumulator,
    /// Count of unavailable samples per reason.
    pub(crate) unavailable: BTreeMap<Unavailable, u64>,
    pub(crate) first_value_ms: Option<i64>,
    pub(crate) last_value_ms: Option<i64>,
}

/// Metrics accumulated over one range.
#[derive(Debug, Clone)]
pub(crate) struct MetricWindow {
    pub(crate) range: TimeRange,
    pub(crate) bucket_ms: i64,
    pub(crate) metrics: BTreeMap<MetricId, MetricAcc>,
    pub(crate) skipped_frames: u64,
}

impl MetricWindow {
    pub(crate) fn new(range: TimeRange, target_buckets: usize, entries: Vec<MetricEntry>) -> Self {
        let want = i128::try_from(target_buckets.clamp(1, MAX_WINDOW_BUCKETS)).unwrap_or(1);
        let len = i128::from(range.len_ms().max(1));
        let bucket = ((len + want - 1) / want).max(1);
        let bucket_ms = i64::try_from(bucket).unwrap_or(i64::MAX);
        let count = usize::try_from((len + bucket - 1) / bucket).unwrap_or(1).max(1);
        let metrics = entries
            .into_iter()
            .map(|e| {
                (
                    e.id.clone(),
                    MetricAcc {
                        entry: e,
                        buckets: vec![WindowBucket::EMPTY; count],
                        stats: StatsAccumulator::new(),
                        unavailable: BTreeMap::new(),
                        first_value_ms: None,
                        last_value_ms: None,
                    },
                )
            })
            .collect();
        Self { range, bucket_ms, metrics, skipped_frames: 0 }
    }

    fn bucket_of(&self, ms: i64) -> Option<usize> {
        if !self.range.contains(ms) {
            return None;
        }
        usize::try_from((i128::from(ms) - i128::from(self.range.start_ms)) / i128::from(self.bucket_ms)).ok()
    }

    pub(crate) fn push(&mut self, id: &MetricId, ms: i64, value: &Reading<f64>) {
        let Some(b) = self.bucket_of(ms) else { return };
        let Some(acc) = self.metrics.get_mut(id) else { return };
        let Some(bucket) = acc.buckets.get_mut(b) else { return };
        match value {
            Reading::Value(v) if v.is_finite() => {
                bucket.n += 1;
                bucket.sum += v;
                bucket.min = bucket.min.min(*v);
                bucket.max = bucket.max.max(*v);
                acc.stats.push_value(*v);
                acc.first_value_ms.get_or_insert(ms);
                acc.last_value_ms = Some(ms);
            }
            Reading::Value(_) => {
                bucket.missing += 1;
                acc.stats.push_missing();
                *acc.unavailable.entry(Unavailable::Error).or_insert(0) += 1;
            }
            Reading::Unavailable(m) => {
                bucket.missing += 1;
                acc.stats.push_missing();
                *acc.unavailable.entry(m.kind).or_insert(0) += 1;
            }
        }
    }
}

impl MetricAcc {
    /// Means of the non-empty buckets within `range`, as `(bucket start ms, mean)`.
    pub(crate) fn means_in(&self, window: &MetricWindow, range: &TimeRange) -> Vec<(i64, f64)> {
        self.buckets
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let start =
                    window.range.start_ms.saturating_add(i64::try_from(i).ok()?.saturating_mul(window.bucket_ms));
                let mid = start.saturating_add(window.bucket_ms / 2);
                (range.contains(mid)).then(|| b.mean().map(|m| (start, m)))?
            })
            .collect()
    }

    /// Largest and smallest value seen in buckets within `range`.
    pub(crate) fn extremes_in(&self, window: &MetricWindow, range: &TimeRange) -> Option<(f64, f64)> {
        let mut out: Option<(f64, f64)> = None;
        for (i, b) in self.buckets.iter().enumerate() {
            if b.n == 0 {
                continue;
            }
            let start =
                window.range.start_ms.saturating_add(i64::try_from(i).unwrap_or(0).saturating_mul(window.bucket_ms));
            if !range.contains(start.saturating_add(window.bucket_ms / 2)) {
                continue;
            }
            out = Some(match out {
                None => (b.min, b.max),
                Some((lo, hi)) => (lo.min(b.min), hi.max(b.max)),
            });
        }
        out
    }

    /// Count of unavailable samples (all reasons).
    pub(crate) fn unavailable_total(&self) -> u64 {
        self.unavailable.values().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{Confidence, Unit};

    fn entry(id: &str) -> MetricEntry {
        MetricEntry {
            id: MetricId::new(id),
            unit: Unit::Celsius,
            label: id.into(),
            source: "t".into(),
            mapping_confidence: Confidence::Verified,
            provenance: super::super::types::Provenance::store(
                &hypsicare_core::SessionId::new(1_700_000_000_000, 1),
                "t",
            ),
        }
    }

    #[test]
    fn accumulates_values_and_missing_separately() {
        let mut w = MetricWindow::new(TimeRange::new(0, 1000), 10, vec![entry("t")]);
        assert_eq!(w.bucket_ms, 100);
        let id = MetricId::new("t");
        w.push(&id, 5, &Reading::Value(10.0));
        w.push(&id, 6, &Reading::Value(20.0));
        w.push(&id, 150, &Reading::missing(Unavailable::Asleep));
        w.push(&id, 5000, &Reading::Value(99.0));
        w.push(&id, 120, &Reading::Value(f64::NAN));
        let m = &w.metrics[&id];
        assert_eq!(m.buckets[0].mean(), Some(15.0));
        assert_eq!(m.buckets[1].n, 0);
        assert_eq!(m.buckets[1].missing, 2);
        assert_eq!(m.unavailable[&Unavailable::Asleep], 1);
        assert_eq!(m.unavailable[&Unavailable::Error], 1);
        let s = m.stats.finish().unwrap();
        assert_eq!((s.n, s.missing), (2, 2));
        assert_eq!(m.means_in(&w, &TimeRange::new(0, 1000)), vec![(0, 15.0)]);
        assert_eq!(m.extremes_in(&w, &TimeRange::new(0, 1000)), Some((10.0, 20.0)));
    }

    #[test]
    fn degenerate_ranges_do_not_panic() {
        let w = MetricWindow::new(TimeRange::new(5, 5), 0, vec![entry("t")]);
        assert_eq!(w.metrics[&MetricId::new("t")].buckets.len(), 1);
        let w = MetricWindow::new(TimeRange::new(i64::MIN, i64::MAX), 3, vec![entry("t")]);
        assert!(w.bucket_ms >= 1);
    }
}
