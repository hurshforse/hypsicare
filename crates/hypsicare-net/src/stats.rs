//! Latency, loss, jitter and outage mathematics over probe sequences.
//!
//! * **Loss** = `(sent - received) / sent`. Probes still in flight when a run ends must not be passed in.
//! * **Percentiles** use the nearest-rank method (the value at rank `ceil(p/100 * n)`), so they are always an
//!   observed round-trip time, never an interpolation.
//! * **Jitter** is the RFC 3550 section 6.4.1 interarrival jitter estimator, `J += (|D| - J) / 16`, where `D` is the
//!   difference between the round-trip times of two consecutively *received* probes.
//! * An **outage** is a run of at least `min_consecutive` lost probes; it starts at the send time of the first lost
//!   probe and ends at the send time of the next answered probe (or is `ongoing` at the end of the run).

use hypsicare_core::{Missing, Reading, Unavailable};
use serde::{Deserialize, Serialize};

/// One probe: when it was sent (milliseconds since the run started) and its round trip, `None` if it was lost.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ProbeSample {
    /// Send time, milliseconds since the start of the run.
    pub at_ms: u64,
    /// Round-trip time in milliseconds; `None` means no answer within the timeout.
    #[serde(with = "crate::util::opt_f64")]
    pub rtt_ms: Option<f64>,
}

/// Summary statistics of a probe sequence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LatencySummary {
    /// Probes sent.
    pub sent: u64,
    /// Probes answered.
    pub received: u64,
    /// Loss in percent (`Unavailable` when nothing was sent).
    pub loss_pct: Reading<f64>,
    /// Fastest round trip.
    pub min_ms: Reading<f64>,
    /// Mean round trip.
    pub avg_ms: Reading<f64>,
    /// Slowest round trip.
    pub max_ms: Reading<f64>,
    /// Median round trip.
    pub p50_ms: Reading<f64>,
    /// 95th percentile.
    pub p95_ms: Reading<f64>,
    /// 99th percentile.
    pub p99_ms: Reading<f64>,
    /// RFC 3550 jitter (needs at least two answered probes).
    pub jitter_ms: Reading<f64>,
}

fn none(detail: &str) -> Missing {
    Missing::with_detail(Unavailable::NotSampled, detail)
}

/// Nearest-rank percentile of an ascending-sorted, non-empty slice. `p` is clamped to `0..=100`.
#[must_use]
pub fn percentile_nearest_rank(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let p = if p.is_nan() { 0.0 } else { p.clamp(0.0, 100.0) };
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    Some(sorted[rank.clamp(1, sorted.len()) - 1])
}

/// RFC 3550 interarrival jitter over the answered probes of `samples`, in milliseconds.
#[must_use]
pub fn rfc3550_jitter(samples: &[ProbeSample]) -> Option<f64> {
    let mut prev: Option<f64> = None;
    let mut j = 0.0_f64;
    let mut pairs = 0_u64;
    for r in samples.iter().filter_map(|s| s.rtt_ms).filter(|r| r.is_finite()) {
        if let Some(p) = prev {
            j += ((r - p).abs() - j) / 16.0;
            pairs += 1;
        }
        prev = Some(r);
    }
    (pairs > 0).then_some(j)
}

/// Summarises a probe sequence. Non-finite or negative round trips are treated as lost (they are measurement
/// errors, not latency).
#[must_use]
pub fn summarize(samples: &[ProbeSample]) -> LatencySummary {
    let sent = samples.len() as u64;
    let mut rtts: Vec<f64> = samples.iter().filter_map(|s| s.rtt_ms).filter(|r| r.is_finite() && *r >= 0.0).collect();
    let received = rtts.len() as u64;
    let clean: Vec<ProbeSample> = samples
        .iter()
        .map(|s| ProbeSample { at_ms: s.at_ms, rtt_ms: s.rtt_ms.filter(|r| r.is_finite() && *r >= 0.0) })
        .collect();
    rtts.sort_by(f64::total_cmp);
    let no_replies = "no probe was answered";
    let pick = |p: f64| {
        percentile_nearest_rank(&rtts, p).map_or_else(|| Reading::Unavailable(none(no_replies)), Reading::Value)
    };
    LatencySummary {
        sent,
        received,
        loss_pct: if sent == 0 {
            Reading::Unavailable(none("no probes were sent"))
        } else {
            Reading::Value((sent - received) as f64 / sent as f64 * 100.0)
        },
        min_ms: pick(0.0),
        avg_ms: if rtts.is_empty() {
            Reading::Unavailable(none(no_replies))
        } else {
            Reading::Value(rtts.iter().sum::<f64>() / rtts.len() as f64)
        },
        max_ms: pick(100.0),
        p50_ms: pick(50.0),
        p95_ms: pick(95.0),
        p99_ms: pick(99.0),
        jitter_ms: rfc3550_jitter(&clean)
            .map_or_else(|| Reading::Unavailable(none("jitter needs at least two answered probes")), Reading::Value),
    }
}

/// A period without answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outage {
    /// Send time of the first lost probe (ms since run start).
    pub start_ms: u64,
    /// Send time of the first answered probe afterwards, or of the last lost probe if still ongoing.
    pub end_ms: u64,
    /// `end_ms - start_ms`.
    pub duration_ms: u64,
    /// Consecutive lost probes in the outage.
    pub lost_probes: u64,
    /// `true` when the run ended before the target answered again.
    pub ongoing: bool,
}

/// Finds outages: runs of at least `min_consecutive` (minimum 1) lost probes.
#[must_use]
pub fn find_outages(samples: &[ProbeSample], min_consecutive: u64) -> Vec<Outage> {
    let min = min_consecutive.max(1);
    let mut out = Vec::new();
    let mut run: Option<(u64, u64, u64)> = None; // (start, last_lost_at, count)
    let mut close = |run: &mut Option<(u64, u64, u64)>, end: Option<u64>| {
        if let Some((start, last, count)) = run.take()
            && count >= min
        {
            let (end_ms, ongoing) = end.map_or((last, true), |e| (e, false));
            out.push(Outage {
                start_ms: start,
                end_ms,
                duration_ms: end_ms.saturating_sub(start),
                lost_probes: count,
                ongoing,
            });
        }
    };
    for s in samples {
        let lost = s.rtt_ms.is_none_or(|r| !r.is_finite() || r < 0.0);
        if lost {
            match &mut run {
                Some((_, last, count)) => {
                    *last = s.at_ms;
                    *count += 1;
                }
                None => run = Some((s.at_ms, s.at_ms, 1)),
            }
        } else {
            close(&mut run, Some(s.at_ms));
        }
    }
    close(&mut run, None);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn seq(rtts: &[Option<f64>]) -> Vec<ProbeSample> {
        rtts.iter().enumerate().map(|(i, r)| ProbeSample { at_ms: i as u64 * 100, rtt_ms: *r }).collect()
    }

    #[test]
    fn empty_and_all_lost_are_unavailable_not_zero() {
        let s = summarize(&[]);
        assert!(s.loss_pct.is_unavailable() && s.avg_ms.is_unavailable());
        let s = summarize(&seq(&[None, None, None]));
        assert_eq!(s.loss_pct.value(), Some(&100.0));
        assert!(s.min_ms.is_unavailable() && s.p50_ms.is_unavailable() && s.jitter_ms.is_unavailable());
        assert_eq!((s.sent, s.received), (3, 0));
    }

    #[test]
    fn known_distribution() {
        let samples = seq(&(1..=100).map(|i| Some(f64::from(i))).collect::<Vec<_>>());
        let s = summarize(&samples);
        assert_eq!(s.min_ms.value(), Some(&1.0));
        assert_eq!(s.max_ms.value(), Some(&100.0));
        assert_eq!(s.p50_ms.value(), Some(&50.0));
        assert_eq!(s.p95_ms.value(), Some(&95.0));
        assert_eq!(s.p99_ms.value(), Some(&99.0));
        assert!((s.avg_ms.value().unwrap() - 50.5).abs() < 1e-9);
        assert_eq!(s.loss_pct.value(), Some(&0.0));
    }

    #[test]
    fn loss_percentage() {
        let mut v: Vec<Option<f64>> = vec![Some(5.0); 100];
        for i in [3, 17, 18, 40, 99] {
            v[i] = None;
        }
        let s = summarize(&seq(&v));
        assert_eq!(s.loss_pct.value(), Some(&5.0));
        assert_eq!((s.sent, s.received), (100, 95));
    }

    #[test]
    fn rfc3550_jitter_matches_hand_computation() {
        // Constant RTT: zero jitter.
        assert_eq!(rfc3550_jitter(&seq(&[Some(10.0); 20])), Some(0.0));
        // Alternating 10/20 ms: |D| = 10 each time. J_n = J_{n-1} + (10 - J_{n-1})/16.
        let samples = seq(&[Some(10.0), Some(20.0), Some(10.0), Some(20.0)]);
        let mut j = 0.0;
        for _ in 0..3 {
            j += (10.0 - j) / 16.0;
        }
        assert!((rfc3550_jitter(&samples).unwrap() - j).abs() < 1e-12);
        assert!((j - 1.760_253_906_25).abs() < 1e-6, "{j}");
        // Lost probes are skipped, not treated as zero RTT.
        let with_loss = seq(&[Some(10.0), None, Some(20.0)]);
        assert!((rfc3550_jitter(&with_loss).unwrap() - 10.0 / 16.0).abs() < 1e-12);
        // A single answer gives no jitter.
        assert_eq!(rfc3550_jitter(&seq(&[Some(10.0), None])), None);
    }

    #[test]
    fn bad_rtts_count_as_lost() {
        let s = summarize(&seq(&[Some(f64::NAN), Some(-1.0), Some(f64::INFINITY), Some(4.0)]));
        assert_eq!((s.sent, s.received), (4, 1));
        assert_eq!(s.loss_pct.value(), Some(&75.0));
    }

    #[test]
    fn outage_detection() {
        // answered, 4 lost (outage), answered, 1 lost (too short for min 3), answered, 3 lost to the end (ongoing)
        let v = [Some(5.0), None, None, None, None, Some(5.0), None, Some(5.0), None, None, None];
        let o = find_outages(&seq(&v), 3);
        assert_eq!(o.len(), 2);
        assert_eq!(o[0], Outage { start_ms: 100, end_ms: 500, duration_ms: 400, lost_probes: 4, ongoing: false });
        assert_eq!(o[1], Outage { start_ms: 800, end_ms: 1000, duration_ms: 200, lost_probes: 3, ongoing: true });
        assert_eq!(find_outages(&seq(&v), 1).len(), 3);
        assert!(find_outages(&seq(&[Some(1.0); 10]), 3).is_empty());
        assert!(find_outages(&[], 3).is_empty());
        // min_consecutive 0 behaves as 1.
        assert_eq!(find_outages(&seq(&[None]), 0).len(), 1);
    }

    #[test]
    fn percentile_edges() {
        assert_eq!(percentile_nearest_rank(&[], 50.0), None);
        assert_eq!(percentile_nearest_rank(&[7.0], 99.0), Some(7.0));
        assert_eq!(percentile_nearest_rank(&[1.0, 2.0], f64::NAN), Some(1.0));
        assert_eq!(percentile_nearest_rank(&[1.0, 2.0, 3.0], 1000.0), Some(3.0));
    }

    proptest! {
        #[test]
        fn summary_invariants(rtts in proptest::collection::vec(proptest::option::of(0.0f64..5000.0), 0..200)) {
            let s = summarize(&seq(&rtts));
            prop_assert_eq!(s.sent as usize, rtts.len());
            let received = rtts.iter().flatten().count();
            prop_assert_eq!(s.received as usize, received);
            if let Some(l) = s.loss_pct.value() { prop_assert!((0.0..=100.0).contains(l)); }
            if received > 0 {
                let (mn, p50, p95, p99, mx, avg) = (
                    *s.min_ms.value().unwrap(), *s.p50_ms.value().unwrap(), *s.p95_ms.value().unwrap(),
                    *s.p99_ms.value().unwrap(), *s.max_ms.value().unwrap(), *s.avg_ms.value().unwrap());
                prop_assert!(mn <= p50 && p50 <= p95 && p95 <= p99 && p99 <= mx);
                prop_assert!(mn <= avg + 1e-9 && avg <= mx + 1e-9);
            } else {
                prop_assert!(s.avg_ms.is_unavailable());
            }
            if let Some(j) = s.jitter_ms.value() { prop_assert!(*j >= 0.0); }
        }

        #[test]
        fn outages_are_disjoint_and_cover_only_lost_probes(rtts in proptest::collection::vec(proptest::option::of(0.0f64..50.0), 0..200), min in 1u64..6) {
            let samples = seq(&rtts);
            let outs = find_outages(&samples, min);
            let mut last_end = 0;
            for o in &outs {
                prop_assert!(o.lost_probes >= min);
                prop_assert!(o.start_ms >= last_end || last_end == 0);
                prop_assert!(o.end_ms >= o.start_ms);
                last_end = o.end_ms;
            }
            let total: u64 = outs.iter().map(|o| o.lost_probes).sum();
            prop_assert!(total as usize <= rtts.iter().filter(|r| r.is_none()).count());
        }
    }
}
