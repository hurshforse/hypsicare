//! Bucketed series against a naive reference: coverage invariants and aggregates inside the exact bucket
//! boundaries the store returns.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::query::Query;
use hypsicare_core::{MetricId, TimeRange, Unavailable, Unit};
use hypsicare_store::BucketStatus;
use proptest::prelude::*;

#[derive(Debug, Clone)]
struct Raw {
    at_ms: i64,
    value: Option<f64>,
}

fn samples() -> impl Strategy<Value = Vec<Raw>> {
    prop::collection::vec((0_i64..600, prop::option::weighted(0.7, -1000.0_f64..1000.0)), 1..120).prop_map(|v| {
        let mut out: Vec<Raw> = v.into_iter().map(|(s, value)| Raw { at_ms: T0 + s * 1000, value }).collect();
        out.sort_by_key(|r| r.at_ms);
        out.dedup_by_key(|r| r.at_ms);
        out
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn series_matches_a_naive_reference(raw in samples(), buckets in 1_usize..64, lo in 0_i64..300, len in 1_i64..400) {
        let e = env();
        let mut r = Rec::start(&e.store, 1, T0 - 1000, 'a');
        r.declare(&[("m", Unit::Count)]);
        for s in &raw {
            match s.value {
                Some(v) => r.sample(s.at_ms, &[("m", v)]),
                None => r.sample_missing(s.at_ms, &[("m", Unavailable::Error)]),
            }
        }
        r.abandon();
        let q = Query::new(&e.store, Scope::All);
        let sq = q.session(&sid(1)).unwrap();
        let range = TimeRange::new(T0 + lo * 1000, T0 + (lo + len) * 1000);
        let res = sq.series(&MetricId::new("m"), Some(range), buckets).unwrap();
        let s = &res.series;

        // Coverage: contiguous, no holes, inside the requested range, at most the requested count.
        prop_assert!(s.buckets.len() <= buckets);
        prop_assert!(!s.buckets.is_empty());
        prop_assert_eq!(s.buckets.first().unwrap().start_ms, res.range.start_ms);
        prop_assert_eq!(s.buckets.last().unwrap().end_ms, res.range.end_ms);
        for w in s.buckets.windows(2) {
            prop_assert_eq!(w[0].end_ms, w[1].start_ms);
        }

        // Aggregates inside the returned boundaries.
        let mut present_total = 0_u64;
        let mut missing_buckets = 0_u64;
        for b in &s.buckets {
            let inside: Vec<&Raw> = raw.iter().filter(|x| x.at_ms >= b.start_ms && x.at_ms < b.end_ms).collect();
            let vals: Vec<f64> = inside.iter().filter_map(|x| x.value).collect();
            let unavailable = inside.iter().filter(|x| x.value.is_none()).count() as u64;
            match &b.stats {
                Some(st) => {
                    prop_assert_eq!(st.n, vals.len() as u64);
                    let min = vals.iter().copied().fold(f64::INFINITY, f64::min);
                    let max = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                    let avg = vals.iter().sum::<f64>() / vals.len() as f64;
                    prop_assert_eq!(st.min, min);
                    prop_assert_eq!(st.max, max);
                    prop_assert!((st.avg - avg).abs() <= 1e-9 * avg.abs().max(1.0));
                    present_total += st.n;
                    prop_assert_eq!(b.status(), BucketStatus::Data);
                }
                None => {
                    prop_assert!(vals.is_empty(), "a bucket with values must not be reported missing");
                    missing_buckets += 1;
                    prop_assert_eq!(b.missing, unavailable);
                    if unavailable > 0 {
                        prop_assert_eq!(b.status(), BucketStatus::Unavailable);
                    }
                }
            }
        }
        prop_assert_eq!(res.missing_buckets, missing_buckets);
        let expect_present = raw.iter().filter(|x| range.contains(x.at_ms) && x.value.is_some()).count() as u64;
        prop_assert_eq!(present_total, expect_present);
        match &res.stats {
            Some(st) => prop_assert_eq!(st.n, expect_present),
            None => prop_assert_eq!(expect_present, 0),
        }
    }
}
