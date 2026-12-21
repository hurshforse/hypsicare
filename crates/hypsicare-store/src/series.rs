//! Metric series with min/max/avg downsampling and explicit missing buckets.

use hypsicare_core::{MetricId, Reading, StatsAccumulator, TimeRange, Unavailable, Unit};
use serde::{Deserialize, Serialize};

/// Largest number of buckets a series may have.
pub const MAX_BUCKETS: usize = 100_000;

/// Numbers of a bucket that holds at least one value. Only present values are aggregated.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BucketStats {
    /// Smallest value.
    pub min: f64,
    /// Largest value.
    pub max: f64,
    /// Mean of the values.
    pub avg: f64,
    /// Number of values.
    pub n: u64,
}

/// Why a bucket has no numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BucketStatus {
    /// The bucket holds values.
    Data,
    /// Samples exist but every one was unavailable (see [`Bucket::unavailable`]).
    Unavailable,
    /// No samples, and the bucket overlaps a recorded `Gap`.
    Gap,
    /// No samples and no recorded gap: the metric was not in any batch in this window.
    NoSamples,
}

/// One bucket of a [`Series`]: `[start_ms, end_ms)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    /// Start (unix ms, inclusive).
    pub start_ms: i64,
    /// End (unix ms, exclusive; the last bucket is clipped to the range).
    pub end_ms: i64,
    /// Aggregated values; `None` means the bucket is missing, never "zero".
    pub stats: Option<BucketStats>,
    /// Samples in the bucket that were unavailable.
    pub missing: u64,
    /// The reason of the first unavailable sample, if any.
    pub unavailable: Option<Unavailable>,
    /// The bucket overlaps a recorded `Gap`.
    pub in_gap: bool,
}

impl Bucket {
    /// Why the bucket does or does not have numbers.
    #[must_use]
    pub fn status(&self) -> BucketStatus {
        if self.stats.is_some() {
            BucketStatus::Data
        } else if self.missing > 0 {
            BucketStatus::Unavailable
        } else if self.in_gap {
            BucketStatus::Gap
        } else {
            BucketStatus::NoSamples
        }
    }
}

/// A downsampled metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Series {
    /// The metric.
    pub metric: MetricId,
    /// Its unit.
    pub unit: Unit,
    /// Requested range.
    pub range: TimeRange,
    /// Width of each bucket (the last may be shorter).
    pub bucket_ms: i64,
    /// Buckets in time order, covering the whole range with no holes.
    pub buckets: Vec<Bucket>,
    /// Samples (value or unavailable) that fell in the range.
    pub samples: u64,
    /// Frames that could not be read while building the series: damaged or undecodable sample frames
    /// plus [`Self::gap_frames_skipped`].
    pub skipped_frames: u64,
    /// Damaged `Gap` frames met while looking for recorded gaps. When this is not zero, a bucket
    /// reported as [`BucketStatus::NoSamples`] may really sit inside a gap whose record was lost.
    pub gap_frames_skipped: u64,
}

pub(crate) struct SeriesBuilder {
    range: TimeRange,
    bucket_ms: i64,
    accs: Vec<StatsAccumulator>,
    first_missing: Vec<Option<Unavailable>>,
    in_gap: Vec<bool>,
    samples: u64,
}

impl SeriesBuilder {
    /// Plans `buckets` buckets over `range`; an empty range gives no buckets. Arithmetic is done in
    /// `i128`, so even a hostile range such as `i64::MIN..i64::MAX` cannot overflow.
    pub(crate) fn new(range: TimeRange, buckets: usize) -> Self {
        let len = (i128::from(range.end_ms) - i128::from(range.start_ms)).max(0);
        let want = i128::try_from(buckets.clamp(1, MAX_BUCKETS)).unwrap_or(1);
        let bucket = if len == 0 { 1 } else { (len + want - 1) / want };
        let count = if len == 0 { 0 } else { usize::try_from((len + bucket - 1) / bucket).unwrap_or(0) };
        Self {
            range,
            bucket_ms: i64::try_from(bucket).unwrap_or(i64::MAX),
            accs: vec![StatsAccumulator::new(); count],
            first_missing: vec![None; count],
            in_gap: vec![false; count],
            samples: 0,
        }
    }

    fn index(&self, ms: i64) -> Option<usize> {
        if !self.range.contains(ms) {
            return None;
        }
        let off = (i128::from(ms) - i128::from(self.range.start_ms)) / i128::from(self.bucket_ms);
        usize::try_from(off).ok().filter(|i| *i < self.accs.len())
    }

    pub(crate) fn push(&mut self, wall_ms: i64, value: &Reading<f64>) {
        let Some(i) = self.index(wall_ms) else { return };
        self.samples += 1;
        self.accs[i].push(value);
        if self.first_missing[i].is_none() {
            // Non-finite values were counted as missing by the accumulator but carry no reason.
            self.first_missing[i] = match value {
                Reading::Unavailable(m) => Some(m.kind),
                Reading::Value(v) if !v.is_finite() => Some(Unavailable::Error),
                Reading::Value(_) => None,
            };
        }
    }

    /// Marks buckets overlapping `[from, to]` (a zero-length gap marks the bucket holding `from`).
    pub(crate) fn mark_gap(&mut self, from: i64, to: i64) {
        let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
        if self.accs.is_empty() || hi < self.range.start_ms || lo >= self.range.end_ms {
            return;
        }
        let first = self.index(lo.max(self.range.start_ms)).unwrap_or(0);
        let last = self.index(hi.min(self.range.end_ms - 1)).unwrap_or(self.accs.len().saturating_sub(1));
        for g in self.in_gap.iter_mut().take(last + 1).skip(first) {
            *g = true;
        }
    }

    pub(crate) fn finish(self, metric: MetricId, unit: Unit, skipped_frames: u64, gap_frames_skipped: u64) -> Series {
        let mut buckets = Vec::with_capacity(self.accs.len());
        for (i, acc) in self.accs.iter().enumerate() {
            let start = i128::from(self.range.start_ms) + i as i128 * i128::from(self.bucket_ms);
            let start_ms = i64::try_from(start).unwrap_or(i64::MAX);
            let end_ms = i64::try_from(start + i128::from(self.bucket_ms)).unwrap_or(i64::MAX).min(self.range.end_ms);
            buckets.push(Bucket {
                start_ms,
                end_ms,
                stats: acc.finish().map(|s| BucketStats { min: s.min, max: s.max, avg: s.avg, n: s.n }),
                missing: acc.missing(),
                unavailable: self.first_missing[i],
                in_gap: self.in_gap[i],
            });
        }
        Series {
            metric,
            unit,
            range: self.range,
            bucket_ms: self.bucket_ms,
            buckets,
            samples: self.samples,
            skipped_frames: skipped_frames + gap_frames_skipped,
            gap_frames_skipped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_buckets_over_range() {
        let b = SeriesBuilder::new(TimeRange::new(0, 1000), 10);
        assert_eq!((b.bucket_ms, b.accs.len()), (100, 10));
        let b = SeriesBuilder::new(TimeRange::new(0, 1005), 10);
        assert_eq!((b.bucket_ms, b.accs.len()), (101, 10));
        let b = SeriesBuilder::new(TimeRange::new(5, 5), 10);
        assert_eq!(b.accs.len(), 0);
        let b = SeriesBuilder::new(TimeRange::new(0, 3), 100);
        assert_eq!((b.bucket_ms, b.accs.len()), (1, 3));
    }

    #[test]
    fn aggregates_and_labels_missing_buckets() {
        let mut b = SeriesBuilder::new(TimeRange::new(0, 400), 4);
        b.push(10, &Reading::Value(2.0));
        b.push(20, &Reading::Value(4.0));
        b.push(150, &Reading::missing(Unavailable::PermissionDenied));
        b.push(500, &Reading::Value(99.0));
        b.mark_gap(250, 260);
        let s = b.finish(MetricId::new("x"), Unit::None, 0, 0);
        assert_eq!(s.samples, 3);
        let st: Vec<_> = s.buckets.iter().map(Bucket::status).collect();
        assert_eq!(st, vec![BucketStatus::Data, BucketStatus::Unavailable, BucketStatus::Gap, BucketStatus::NoSamples]);
        let s0 = s.buckets[0].stats.unwrap();
        assert_eq!((s0.min, s0.max, s0.avg, s0.n), (2.0, 4.0, 3.0, 2));
        assert_eq!(s.buckets[1].unavailable, Some(Unavailable::PermissionDenied));
        assert!(s.buckets[3].stats.is_none());
        assert_eq!(s.buckets[3].end_ms, 400);
    }

    #[test]
    fn hostile_ranges_cannot_overflow() {
        let mut b = SeriesBuilder::new(TimeRange::new(i64::MIN, i64::MAX), 7);
        assert_eq!(b.accs.len(), 7);
        b.push(0, &Reading::Value(1.0));
        b.push(i64::MIN, &Reading::Value(2.0));
        b.push(i64::MAX - 1, &Reading::Value(3.0));
        b.mark_gap(i64::MIN, i64::MAX);
        let s = b.finish(MetricId::new("x"), Unit::None, 0, 0);
        assert_eq!(s.samples, 3);
        assert!(s.buckets.iter().all(|b| b.in_gap && b.start_ms <= b.end_ms));
        let e = SeriesBuilder::new(TimeRange::new(i64::MAX, i64::MIN), 7);
        assert!(e.accs.is_empty());
    }

    #[test]
    fn gap_marking_is_clipped_and_ordered() {
        let mut b = SeriesBuilder::new(TimeRange::new(100, 200), 2);
        b.mark_gap(0, 10);
        b.mark_gap(300, 400);
        assert!(b.in_gap.iter().all(|g| !g));
        b.mark_gap(0, 130);
        assert_eq!(b.in_gap, vec![true, false]);
        b.mark_gap(190, 5000);
        assert_eq!(b.in_gap, vec![true, true]);
    }
}
