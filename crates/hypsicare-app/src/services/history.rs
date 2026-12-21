//! In-memory histories of live metrics, fed from sampler batches on the UI thread (no I/O).
//!
//! Every metric has a ring buffer of raw samples plus coarse one-minute buckets, so ranges up to 24 hours
//! stay cheap. Missing samples are stored as such (with their reason) and are never turned into numbers:
//! [`Histories::stats`] ignores them and reports how many there were.

use crate::widgets::graph::GraphPoint;
use hypsicare_collect::Batch;
use hypsicare_core::{MetricDesc, MetricId, Missing, Reading, Stats, StatsAccumulator, Unavailable, Unit};
use std::collections::{HashMap, HashSet, VecDeque};

/// Raw samples kept per metric.
pub const RAW_CAPACITY: usize = 3072;
/// Coarse buckets kept per metric (24 hours of one-minute buckets).
pub const COARSE_CAPACITY: usize = 1440;
/// Width of a coarse bucket in milliseconds.
pub const COARSE_MS: i64 = 60_000;
/// A reading older than this many sampling intervals is stale (see [`Histories::set_clock`]).
pub const STALE_INTERVALS: i64 = 3;
/// Staleness is never declared faster than this, whatever the interval.
pub const MIN_STALE_MS: i64 = 3000;
/// The coarse-bucket spacing the graphs must treat as normal when a window comes from the buckets.
pub const COARSE_GAP_MS: f64 = (COARSE_MS as f64) * 1.5;
/// Most metrics tracked at once; further new ids are ignored (and counted).
pub const MAX_SERIES: usize = 1024;

#[derive(Debug, Clone, Copy)]
struct Raw {
    t: i64,
    v: f64,
    /// `None` = a value; otherwise the reason it is missing.
    why: Option<Unavailable>,
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    start: i64,
    n: u32,
    missing: u32,
    min: f64,
    max: f64,
    sum: f64,
    last_why: Option<Unavailable>,
}

/// The history of one metric.
#[derive(Debug, Clone)]
pub struct Series {
    raw: VecDeque<Raw>,
    coarse: VecDeque<Bucket>,
    last_missing: Option<Missing>,
}

impl Series {
    fn new() -> Self {
        Self { raw: VecDeque::new(), coarse: VecDeque::new(), last_missing: None }
    }

    fn push(&mut self, t: i64, r: &Reading<f64>) {
        let (v, why) = match r {
            Reading::Value(v) if v.is_finite() => (*v, None),
            Reading::Value(_) => (f64::NAN, Some(Unavailable::Error)),
            Reading::Unavailable(m) => {
                self.last_missing = Some(m.clone());
                (f64::NAN, Some(m.kind))
            }
        };
        if why.is_none() {
            self.last_missing = None;
        }
        // Samples must be ascending; an out-of-order sample is dropped rather than corrupting the series.
        if self.raw.back().is_some_and(|b| t < b.t) {
            return;
        }
        if self.raw.len() == RAW_CAPACITY {
            self.raw.pop_front();
        }
        self.raw.push_back(Raw { t, v, why });
        let start = t.div_euclid(COARSE_MS) * COARSE_MS;
        if self.coarse.back().is_none_or(|b| b.start != start) {
            if self.coarse.len() == COARSE_CAPACITY {
                self.coarse.pop_front();
            }
            self.coarse.push_back(Bucket {
                start,
                n: 0,
                missing: 0,
                min: f64::INFINITY,
                max: f64::NEG_INFINITY,
                sum: 0.0,
                last_why: None,
            });
        }
        if let Some(b) = self.coarse.back_mut() {
            match why {
                None => {
                    b.n += 1;
                    b.min = b.min.min(v);
                    b.max = b.max.max(v);
                    b.sum += v;
                }
                Some(w) => {
                    b.missing += 1;
                    b.last_why = Some(w);
                }
            }
        }
    }

    /// Timestamp (unix ms) of the oldest raw sample.
    #[must_use]
    pub fn raw_start(&self) -> Option<i64> {
        self.raw.front().map(|r| r.t)
    }

    /// Timestamp (unix ms) of the oldest thing this series still holds (a raw sample or a minute bucket).
    #[must_use]
    pub fn oldest_ms(&self) -> Option<i64> {
        match (self.raw.front().map(|r| r.t), self.coarse.front().map(|b| b.start)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Number of raw samples.
    #[must_use]
    pub fn raw_len(&self) -> usize {
        self.raw.len()
    }

    /// The latest reading (the reason is the last known one, with detail).
    #[must_use]
    pub fn latest(&self) -> Reading<f64> {
        match self.raw.back() {
            None => Reading::not_sampled(),
            Some(r) => match r.why {
                None => Reading::Value(r.v),
                Some(k) => Reading::Unavailable(
                    self.last_missing.clone().filter(|m| m.kind == k).unwrap_or_else(|| Missing::new(k)),
                ),
            },
        }
    }

    /// Timestamp (unix ms) of the newest raw sample.
    #[must_use]
    pub fn last_t(&self) -> Option<i64> {
        self.raw.back().map(|r| r.t)
    }

    /// `true` when the raw ring still reaches back to `from_ms` (or has never wrapped, so no older data exist).
    fn raw_covers(&self, from_ms: i64) -> bool {
        self.raw.len() < RAW_CAPACITY || self.raw.front().is_some_and(|f| f.t <= from_ms)
    }
}

/// All histories plus the metric descriptors learned from batches.
#[derive(Debug, Default)]
pub struct Histories {
    series: HashMap<MetricId, Series>,
    descs: HashMap<MetricId, MetricDesc>,
    batches: u64,
    ignored_series: u64,
    last_ts_ms: Option<i64>,
    /// Collectors that delivered at least one batch.
    seen: HashSet<&'static str>,
    /// How many collectors the sampler runs (0 = unknown).
    expected_collectors: usize,
    /// `(now, max_age)` in ms, set by the shell every frame; `None` disables the staleness check.
    clock: Option<(i64, i64)>,
}

/// How a window was produced, so graphs can pick the right gap threshold.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// The points.
    pub points: Vec<GraphPoint>,
    /// `true` when they are one-minute buckets rather than raw samples.
    pub coarse: bool,
}

impl Window {
    /// The distance between two valid points that still counts as continuous: `base_gap_ms` for raw
    /// samples, at least 1.5 buckets for one-minute buckets.
    #[must_use]
    pub fn gap_ms(&self, base_gap_ms: f64) -> f64 {
        if self.coarse { base_gap_ms.max(COARSE_GAP_MS) } else { base_gap_ms }
    }
}

impl Histories {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one sampler batch.
    pub fn ingest(&mut self, batch: &Batch) {
        self.batches += 1;
        self.seen.insert(batch.collector);
        for d in &batch.new_metrics {
            self.descs.insert(d.id.clone(), d.clone());
        }
        for s in &batch.samples {
            let t = s.ts.wall_ms;
            if !self.series.contains_key(&s.metric) {
                if self.series.len() >= MAX_SERIES {
                    self.ignored_series += 1;
                    continue;
                }
                self.series.insert(s.metric.clone(), Series::new());
            }
            if let Some(se) = self.series.get_mut(&s.metric) {
                se.push(t, &s.value);
            }
            self.last_ts_ms = Some(self.last_ts_ms.map_or(t, |l| l.max(t)));
        }
    }

    /// Tells the store how many collectors feed it. Until each of them has delivered a batch, a metric that
    /// has not appeared is "waiting", not "not present". 0 means unknown: absence is then never claimed.
    pub fn expect_collectors(&mut self, n: usize) {
        self.expected_collectors = n;
    }

    /// Sets "now" and the sampling interval so [`Histories::latest`] can tell a live reading from a stale one.
    /// A reading older than `max(3 * interval, 3 s)` is reported as waiting, never as a current value.
    pub fn set_clock(&mut self, now_ms: i64, interval_ms: i64) {
        let max_age = (interval_ms.max(0).saturating_mul(STALE_INTERVALS)).max(MIN_STALE_MS);
        self.clock = Some((now_ms, max_age));
    }

    /// Milliseconds since the newest sample of any metric, when the clock is set and a sample exists.
    #[must_use]
    pub fn age_ms(&self) -> Option<i64> {
        let (now, _) = self.clock?;
        Some((now - self.last_ts_ms?).max(0))
    }

    /// The staleness limit in ms, once the clock is set.
    #[must_use]
    pub fn max_age_ms(&self) -> Option<i64> {
        self.clock.map(|(_, m)| m)
    }

    /// Batches ingested so far.
    #[must_use]
    pub fn batches_seen(&self) -> u64 {
        self.batches
    }

    /// New metric ids ignored because [`MAX_SERIES`] was reached.
    #[must_use]
    pub fn ignored_series(&self) -> u64 {
        self.ignored_series
    }

    /// The time (unix ms) of the newest sample of any metric.
    #[must_use]
    pub fn last_ts_ms(&self) -> Option<i64> {
        self.last_ts_ms
    }

    /// Number of tracked series.
    #[must_use]
    pub fn len(&self) -> usize {
        self.series.len()
    }

    /// `true` before the first sample.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.series.is_empty()
    }

    /// The descriptor of a metric, if a batch announced it.
    #[must_use]
    pub fn desc(&self, id: &str) -> Option<&MetricDesc> {
        self.descs.get(&MetricId::new(id))
    }

    /// `true` if the metric is tracked.
    #[must_use]
    pub fn has(&self, id: &str) -> bool {
        self.series.contains_key(&MetricId::new(id))
    }

    /// The series of a metric.
    #[must_use]
    pub fn series(&self, id: &str) -> Option<&Series> {
        self.series.get(&MetricId::new(id))
    }

    /// All metric ids that start with `prefix` and end with `suffix`, sorted naturally (`core.2` before `core.10`).
    #[must_use]
    pub fn ids_matching(&self, prefix: &str, suffix: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .series
            .keys()
            .filter(|k| k.0.starts_with(prefix) && k.0.ends_with(suffix))
            .map(|k| k.0.clone())
            .collect();
        v.sort_by(|a, b| natural_cmp(a, b));
        v
    }

    /// The latest reading of a metric.
    ///
    /// * A sample older than the staleness limit (see [`Histories::set_clock`]) is not shown as current: the
    ///   answer is `NotSampled` ("waiting") with the age as detail.
    /// * A metric no batch ever mentioned is `NotSampled` until every collector has delivered a batch, and
    ///   `NotPresent` only afterwards (then the collectors really do not know such a device).
    #[must_use]
    pub fn latest(&self, id: &str) -> Reading<f64> {
        match self.series.get(&MetricId::new(id)) {
            Some(s) => {
                if let (Some((now, max_age)), Some(t)) = (self.clock, s.last_t())
                    && now - t > max_age
                {
                    return Reading::Unavailable(Missing::with_detail(
                        Unavailable::NotSampled,
                        format!("no new sample for {} s; the sampler may have stalled", (now - t) / 1000),
                    ));
                }
                s.latest()
            }
            None if self.every_collector_reported() => Reading::Unavailable(Missing::new(Unavailable::NotPresent)),
            None => Reading::not_sampled(),
        }
    }

    fn every_collector_reported(&self) -> bool {
        self.expected_collectors > 0 && self.seen.len() >= self.expected_collectors
    }

    /// Power of the whole CPU package in watts: the sum over the package-level RAPL domains
    /// (`cpu.rapl.package_<N>.power`). A sub-domain (`core`, `uncore`, `dram`) is never used in its place: it is a
    /// part of the package, and on AMD the `core` domain is one core's counter. When any package domain has no
    /// value the reading is the most informative reason (for example `PermissionDenied`), not a partial sum.
    #[must_use]
    pub fn cpu_package_power(&self) -> Reading<f64> {
        let mut ids = self.ids_matching("cpu.rapl.package", ".power");
        if ids.is_empty() {
            ids.push("cpu.rapl.package_0.power".to_string());
        }
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let readings: Vec<Reading<f64>> = refs.iter().map(|i| self.latest(i)).collect();
        if readings.iter().all(Reading::is_value) {
            return Reading::finite(readings.iter().filter_map(|r| r.clone().into_value()).sum());
        }
        // Not all present: report why, from a domain that has no value.
        let missing: Vec<&str> = refs.iter().zip(&readings).filter(|(_, r)| !r.is_value()).map(|(i, _)| *i).collect();
        self.first_value_of(&missing)
    }

    /// The first of `ids` that has a value now; otherwise the most informative reason among them
    /// (permission before unsupported before not present).
    #[must_use]
    pub fn first_value_of(&self, ids: &[&str]) -> Reading<f64> {
        let readings: Vec<Reading<f64>> = ids.iter().map(|i| self.latest(i)).collect();
        if let Some(v) = readings.iter().find(|r| r.is_value()) {
            return v.clone();
        }
        fn rank(k: Unavailable) -> u8 {
            match k {
                Unavailable::Error => 0,
                Unavailable::PermissionDenied => 1,
                Unavailable::ServiceAbsent => 2,
                Unavailable::Asleep => 3,
                Unavailable::NotSampled => 4,
                Unavailable::Unsupported => 5,
                Unavailable::Unknown => 6,
                Unavailable::NotPresent => 7,
            }
        }
        readings
            .into_iter()
            .min_by_key(|r| r.missing_reason().map_or(u8::MAX, |m| rank(m.kind)))
            .unwrap_or_else(Reading::not_sampled)
    }

    /// The first GPU's fan speed and the unit it is in: revolutions per minute where the GPU reports them (hwmon),
    /// otherwise the duty in percent (NVML reports nothing else). When neither has a value the reading carries the
    /// most informative reason and the unit is rpm.
    #[must_use]
    pub fn gpu_fan(&self) -> (Reading<f64>, Unit) {
        let rpm = self.latest("gpu.0.fan_rpm");
        if rpm.is_value() {
            return (rpm, Unit::Rpm);
        }
        let pct = self.latest("gpu.0.fan_pct");
        if pct.is_value() {
            return (pct, Unit::Percent);
        }
        (self.first_value_of(&["gpu.0.fan_rpm", "gpu.0.fan_pct"]), Unit::Rpm)
    }

    /// The mean of the latest values of all metrics `prefix*suffix` that have one (for example the average
    /// core frequency). If none has a value, the most informative reason; if none exists, `NotPresent`.
    #[must_use]
    pub fn mean_of_latest(&self, prefix: &str, suffix: &str) -> Reading<f64> {
        let ids = self.ids_matching(prefix, suffix);
        if ids.is_empty() {
            return self.latest(&format!("{prefix}0{suffix}"));
        }
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let vals: Vec<f64> = refs.iter().filter_map(|i| self.latest(i).into_value()).collect();
        if vals.is_empty() {
            self.first_value_of(&refs)
        } else {
            Reading::Value(vals.iter().sum::<f64>() / vals.len() as f64)
        }
    }

    /// The oldest timestamp any series still holds: where the in-memory history begins. `None` while
    /// nothing was sampled.
    #[must_use]
    pub fn earliest_ms(&self) -> Option<i64> {
        self.series.values().filter_map(Series::oldest_ms).min()
    }

    /// The graph points of `id` for the window `[from_ms, to_ms]`. Uses raw samples when they cover the
    /// window and one-minute averages otherwise. Missing samples become `v: None` points.
    #[must_use]
    pub fn window(&self, id: &str, from_ms: i64, to_ms: i64) -> Vec<GraphPoint> {
        self.window_info(id, from_ms, to_ms).points
    }

    /// [`Histories::window`] plus whether the points are coarse buckets, so the caller can derive the gap
    /// threshold ([`Window::gap_ms`]) and not draw every pair of one-minute points as a "gap".
    #[must_use]
    pub fn window_info(&self, id: &str, from_ms: i64, to_ms: i64) -> Window {
        let Some(s) = self.series.get(&MetricId::new(id)) else { return Window { points: Vec::new(), coarse: false } };
        if s.raw_covers(from_ms) {
            let start = s.raw.partition_point(|r| r.t < from_ms);
            let points = s
                .raw
                .iter()
                .skip(start)
                .take_while(|r| r.t <= to_ms)
                .map(|r| match r.why {
                    None => GraphPoint::value(r.t as f64, r.v),
                    Some(w) => GraphPoint::missing(r.t as f64, w),
                })
                .collect();
            Window { points, coarse: false }
        } else {
            let points = s
                .coarse
                .iter()
                .filter(|b| b.start + COARSE_MS >= from_ms && b.start <= to_ms)
                .map(|b| {
                    let t = (b.start + COARSE_MS / 2) as f64;
                    if b.n > 0 {
                        GraphPoint::value(t, b.sum / f64::from(b.n))
                    } else {
                        GraphPoint::missing(t, b.last_why.unwrap_or(Unavailable::NotSampled))
                    }
                })
                .collect();
            Window { points, coarse: true }
        }
    }

    /// Statistics of `id` over `[from_ms, to_ms]`, ignoring missing samples; `None` when the window has no
    /// value at all. `n` counts samples with a value and `missing` those without.
    #[must_use]
    pub fn stats(&self, id: &str, from_ms: i64, to_ms: i64) -> Option<Stats> {
        let s = self.series.get(&MetricId::new(id))?;
        if s.raw_covers(from_ms) {
            let mut acc = StatsAccumulator::new();
            for r in s.raw.iter().filter(|r| r.t >= from_ms && r.t <= to_ms) {
                match r.why {
                    None => acc.push_value(r.v),
                    Some(_) => acc.push_missing(),
                }
            }
            acc.finish()
        } else {
            let (mut n, mut missing, mut sum) = (0u64, 0u64, 0.0f64);
            let (mut min, mut max) = (f64::INFINITY, f64::NEG_INFINITY);
            let mut current = None;
            for b in s.coarse.iter().filter(|b| b.start + COARSE_MS >= from_ms && b.start <= to_ms) {
                n += u64::from(b.n);
                missing += u64::from(b.missing);
                if b.n > 0 {
                    sum += b.sum;
                    min = min.min(b.min);
                    max = max.max(b.max);
                    current = Some(b.sum / f64::from(b.n));
                }
            }
            let _ = current;
            if n == 0 {
                return None;
            }
            let cur = s.raw.iter().rev().find(|r| r.why.is_none()).map_or(sum / n as f64, |r| r.v);
            Some(Stats { current: cur, min, max, avg: sum / n as f64, n, missing })
        }
    }
}

fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut ia, mut ib) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na = String::new();
                let mut nb = String::new();
                while let Some(c) = ia.peek().copied().filter(char::is_ascii_digit) {
                    na.push(c);
                    ia.next();
                }
                while let Some(c) = ib.peek().copied().filter(char::is_ascii_digit) {
                    nb.push(c);
                    ib.next();
                }
                let (na, nb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                ia.next();
                ib.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{Sample, Timestamp};

    fn batch(t: i64, vals: &[(&str, Reading<f64>)]) -> Batch {
        Batch {
            collector: "test",
            seq: 0,
            ts: Timestamp::new(t, 0),
            samples: vals.iter().map(|(m, v)| Sample::new(Timestamp::new(t, 0), *m, v.clone())).collect(),
            new_metrics: Vec::new(),
        }
    }

    /// A desktop Ryzen's Overview read 3.9 W at 17 % load: RAPL's `core` sub-domain (one core's counter on AMD)
    /// was taken for the CPU's power because it sorts before `package`.
    #[test]
    fn cpu_package_power_is_the_package_domain_never_a_sub_domain() {
        let mut h = Histories::new();
        h.ingest(&batch(
            1000,
            &[
                ("cpu.rapl.core_0.power", Reading::Value(3.9)),
                ("cpu.rapl.package_0.power", Reading::Value(68.5)),
                ("cpu.rapl.dram_0.power", Reading::Value(2.0)),
            ],
        ));
        assert_eq!(h.cpu_package_power().into_value(), Some(68.5));
        // Two sockets add up.
        h.ingest(&batch(2000, &[("cpu.rapl.package_1.power", Reading::Value(30.0))]));
        assert_eq!(h.cpu_package_power().into_value(), Some(98.5));
        // The package counter unreadable: say why, never fall back to the core domain.
        let mut h = Histories::new();
        h.ingest(&batch(
            1000,
            &[
                ("cpu.rapl.core_0.power", Reading::Value(3.9)),
                ("cpu.rapl.package_0.power", Reading::missing(Unavailable::PermissionDenied)),
            ],
        ));
        let r = h.cpu_package_power();
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(Unavailable::PermissionDenied), "{r:?}");
        // Only sub-domains exist: not a value either.
        let mut h = Histories::new();
        h.ingest(&batch(1000, &[("cpu.rapl.core_0.power", Reading::Value(3.9))]));
        assert!(!h.cpu_package_power().is_value());
    }

    #[test]
    fn stats_ignore_missing_and_count_them() {
        let mut h = Histories::new();
        h.ingest(&batch(1000, &[("m", Reading::Value(10.0))]));
        h.ingest(&batch(2000, &[("m", Reading::missing(Unavailable::NotSampled))]));
        h.ingest(&batch(3000, &[("m", Reading::Value(30.0))]));
        let s = h.stats("m", 0, 10_000).expect("stats");
        assert_eq!((s.min, s.max, s.avg, s.n, s.missing), (10.0, 30.0, 20.0, 2, 1));
        assert!(h.stats("m", 5000, 10_000).is_none(), "an empty window has no stats, not zeros");
    }

    #[test]
    fn latest_keeps_the_reason_and_its_detail() {
        let mut h = Histories::new();
        assert_eq!(h.latest("x").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        h.ingest(&batch(1000, &[("p", Reading::Unavailable(Missing::permission_denied("powercap is root-only")))]));
        let r = h.latest("p");
        let m = r.missing_reason().expect("missing");
        assert_eq!(m.kind, Unavailable::PermissionDenied);
        assert_eq!(m.detail, "powercap is root-only");
        assert_eq!(
            h.latest("nope").missing_reason().map(|m| m.kind),
            Some(Unavailable::NotSampled),
            "absence is not claimed while the number of collectors is unknown"
        );
        h.expect_collectors(1);
        assert_eq!(h.latest("nope").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    fn batch_from(collector: &'static str, t: i64, vals: &[(&str, Reading<f64>)]) -> Batch {
        Batch { collector, ..batch(t, vals) }
    }

    #[test]
    fn an_unseen_metric_is_waiting_until_every_collector_reported() {
        let mut h = Histories::new();
        h.expect_collectors(2);
        h.ingest(&batch_from("cpu", 1000, &[("cpu.total.util", Reading::Value(5.0))]));
        // the gpu collector is slow: its first batch has not landed, so "no GPU" must not be claimed
        let r = h.latest("gpu.0.util");
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        h.ingest(&batch_from("cpu", 2000, &[("cpu.total.util", Reading::Value(6.0))]));
        assert_eq!(h.latest("gpu.0.util").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        h.ingest(&batch_from("gpu", 2100, &[("gpu.0.temp", Reading::Value(40.0))]));
        assert_eq!(h.latest("gpu.0.util").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn a_sample_older_than_three_intervals_is_not_shown_as_current() {
        let mut h = Histories::new();
        h.ingest(&batch(10_000, &[("m", Reading::Value(42.0))]));
        h.set_clock(10_500, 1000);
        assert_eq!(h.latest("m"), Reading::Value(42.0));
        h.set_clock(13_000, 1000);
        assert_eq!(h.latest("m"), Reading::Value(42.0), "exactly at the limit is still fresh");
        h.set_clock(70_000, 1000);
        let r = h.latest("m");
        let m = r.missing_reason().expect("stale readings are not values");
        assert_eq!(m.kind, Unavailable::NotSampled);
        assert!(m.detail.contains("60 s"), "{}", m.detail);
        assert_eq!(h.age_ms(), Some(60_000));
        // a slow interval widens the limit
        h.set_clock(40_000, 10_000);
        assert_eq!(h.latest("m"), Reading::Value(42.0));
    }

    #[test]
    fn minute_buckets_are_continuous_not_isolated_dots() {
        let mut h = Histories::new();
        for i in 0..7200i64 {
            h.ingest(&batch(1_000_000 + i * 1000, &[("m", Reading::Value(1.0))]));
        }
        let w = h.window_info("m", 1_000_000, 1_000_000 + 7_200_000);
        assert!(w.coarse);
        let gap = w.gap_ms(3000.0);
        let seg = crate::widgets::graph::segment(&w.points, gap);
        assert_eq!(seg.runs.len(), 1, "one continuous run");
        assert!(seg.gaps.is_empty(), "{:?}", seg.gaps);
        // with the raw threshold the same points would have been 120 gaps (the bug)
        assert!(crate::widgets::graph::segment(&w.points, 3000.0).gaps.len() > 100);
        let recent = h.window_info("m", 1_000_000 + 7_100_000, 1_000_000 + 7_200_000);
        assert!(!recent.coarse);
        assert_eq!(recent.gap_ms(3000.0), 3000.0);
    }

    #[test]
    fn window_returns_missing_points_not_zeros() {
        let mut h = Histories::new();
        h.ingest(&batch(1000, &[("m", Reading::Value(5.0))]));
        h.ingest(&batch(2000, &[("m", Reading::missing(Unavailable::Asleep))]));
        let w = h.window("m", 0, 5000);
        assert_eq!(w.len(), 2);
        assert_eq!(w[1].v, None);
        assert_eq!(w[1].why, Some(Unavailable::Asleep));
    }

    #[test]
    fn long_ranges_fall_back_to_minute_buckets() {
        let mut h = Histories::new();
        // 2 hours at 1 sample/s overflows the raw ring, so the old part only exists as buckets
        for i in 0..7200i64 {
            h.ingest(&batch(1_000_000 + i * 1000, &[("m", Reading::Value((i % 100) as f64))]));
        }
        let s = h.series("m").expect("series");
        assert_eq!(s.raw_len(), RAW_CAPACITY);
        let long = h.window("m", 1_000_000, 1_000_000 + 7_200_000);
        assert!(long.len() <= 125 && long.len() > 100, "{} coarse points", long.len());
        let st = h.stats("m", 1_000_000, 1_000_000 + 7_200_000).expect("stats");
        assert!(st.n > 7000);
        assert!((st.avg - 49.5).abs() < 1.0);
        let short = h.window("m", 1_000_000 + 7_100_000, 1_000_000 + 7_200_000);
        assert!(short.len() >= 99);
    }

    #[test]
    fn out_of_order_and_nan_samples_are_handled() {
        let mut h = Histories::new();
        h.ingest(&batch(5000, &[("m", Reading::Value(1.0))]));
        h.ingest(&batch(4000, &[("m", Reading::Value(2.0))]));
        h.ingest(&batch(6000, &[("m", Reading::Value(f64::NAN))]));
        let w = h.window("m", 0, 10_000);
        assert_eq!(w.len(), 2);
        assert_eq!(w[1].v, None);
    }

    #[test]
    fn first_value_prefers_a_value_then_the_most_informative_reason() {
        let mut h = Histories::new();
        h.ingest(&batch(
            1000,
            &[
                ("a", Reading::missing(Unavailable::NotPresent)),
                ("b", Reading::missing(Unavailable::PermissionDenied)),
                ("c", Reading::Value(3.0)),
            ],
        ));
        assert_eq!(h.first_value_of(&["a", "b", "c"]), Reading::Value(3.0));
        assert_eq!(h.first_value_of(&["a", "b"]).missing_reason().map(|m| m.kind), Some(Unavailable::PermissionDenied));
    }

    #[test]
    fn the_gpu_fan_is_rpm_when_reported_else_percent_else_a_reason() {
        let mut h = Histories::new();
        // NVML reports a duty only
        h.ingest(&batch(
            1000,
            &[("gpu.0.fan_rpm", Reading::missing(Unavailable::NotPresent)), ("gpu.0.fan_pct", Reading::Value(48.0))],
        ));
        assert_eq!(h.gpu_fan(), (Reading::Value(48.0), Unit::Percent));
        h.ingest(&batch(2000, &[("gpu.0.fan_rpm", Reading::Value(1200.0)), ("gpu.0.fan_pct", Reading::Value(48.0))]));
        assert_eq!(h.gpu_fan(), (Reading::Value(1200.0), Unit::Rpm));
        let mut none = Histories::new();
        none.ingest(&batch(
            1000,
            &[
                ("gpu.0.fan_rpm", Reading::missing(Unavailable::NotPresent)),
                ("gpu.0.fan_pct", Reading::missing(Unavailable::PermissionDenied)),
            ],
        ));
        let (r, u) = none.gpu_fan();
        assert_eq!((r.missing_reason().map(|m| m.kind), u), (Some(Unavailable::PermissionDenied), Unit::Rpm));
    }

    #[test]
    fn mean_of_latest_and_natural_ordering() {
        let mut h = Histories::new();
        let v: Vec<(String, Reading<f64>)> =
            (0..12).map(|i| (format!("cpu.core.{i}.freq"), Reading::Value(1000.0 + f64::from(i)))).collect();
        let refs: Vec<(&str, Reading<f64>)> = v.iter().map(|(k, r)| (k.as_str(), r.clone())).collect();
        h.ingest(&batch(1000, &refs));
        h.expect_collectors(1);
        let ids = h.ids_matching("cpu.core.", ".freq");
        assert_eq!(ids[2], "cpu.core.2.freq");
        assert_eq!(ids[10], "cpu.core.10.freq");
        assert_eq!(h.mean_of_latest("cpu.core.", ".freq"), Reading::Value(1005.5));
        assert_eq!(
            h.mean_of_latest("gpu.", ".nothing").missing_reason().map(|m| m.kind),
            Some(Unavailable::NotPresent)
        );
    }

    #[test]
    fn series_count_is_bounded() {
        let mut h = Histories::new();
        let names: Vec<String> = (0..MAX_SERIES + 10).map(|i| format!("m{i}")).collect();
        let vals: Vec<(&str, Reading<f64>)> = names.iter().map(|n| (n.as_str(), Reading::Value(1.0))).collect();
        h.ingest(&batch(1000, &vals));
        assert_eq!(h.len(), MAX_SERIES);
        assert_eq!(h.ignored_series(), 10);
    }
}
