//! Property tests: arbitrary record sequences survive the writer and the reader, even across tiny
//! segments, reopening and truncated tails; arbitrary damage never panics the reader.
#![allow(clippy::unwrap_used)] // test helpers outside `#[test]` fns unwrap freely

mod common;

use common::*;
use hypsicare_core::{
    CancelToken, EndReason, Event, EventOrigin, EventSource, EventTag, Opaque, Reading, Record, Severity, TestKind,
    TestMismatch, TestProgress, TestResult, TestRunId, TestSpec, Timestamp, Unavailable, Verdict,
};
use hypsicare_store::{KindSet, RecordKind, SessionReader, SessionWriter, WriterConfig};
use proptest::prelude::*;

fn arb_ts() -> impl Strategy<Value = Timestamp> {
    (0_i64..4_000_000_000, 0_u64..u64::MAX / 4).prop_map(|(ms, ns)| Timestamp::new(T0 + ms, ns))
}

fn arb_text() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<String>(),
        "[ -~]{0,30}",
        Just(String::new()),
        Just("nul\0 and \u{1f980} \"q\" \\ \n".to_string())
    ]
}

fn arb_reading() -> impl Strategy<Value = Reading<f64>> {
    prop_oneof![
        (-1.0e12_f64..1.0e12).prop_map(Reading::Value),
        Just(Reading::Value(0.0)),
        Just(Reading::missing(Unavailable::NotPresent)),
        Just(Reading::missing(Unavailable::PermissionDenied)),
        Just(Reading::missing_with(Unavailable::Error, "boom")),
    ]
}

fn arb_event() -> impl Strategy<Value = Record> {
    (
        arb_ts(),
        0_u8..8,
        prop::sample::select(vec![EventSource::Kernel, EventSource::Journal, EventSource::Hardware, EventSource::Test]),
        arb_text(),
        arb_text(),
        prop::collection::vec(prop::sample::select(vec![EventTag::Oom, EventTag::Thermal, EventTag::Mce]), 0..3),
        prop::option::of(0_u32..100_000),
    )
        .prop_map(|(t, sev, src, msg, loc, tags, pid)| {
            let mut e = Event::new(t, Severity::from_syslog(sev).unwrap(), src, msg, EventOrigin::new("journal", loc));
            e.tags = tags;
            e.pid = pid;
            Record::Event(e)
        })
}

fn arb_record() -> impl Strategy<Value = Record> {
    prop_oneof![
        4 => arb_event(),
        4 => (arb_ts(), prop::collection::vec((0_u32..4, arb_reading()), 0..6))
            .prop_map(|(ts, values)| Record::Metrics { ts, values }),
        1 => (arb_text(), any::<bool>()).prop_map(|(n, b)| Record::Inventory(Opaque::new(
            "hypsicare.inventory/1",
            serde_json::json!({"name": n, "flag": b, "nested": {"list": [1, 2.5, null]}})
        ))),
        1 => (arb_ts(), arb_text(), arb_text(), arb_text())
            .prop_map(|(ts, unit, from, to)| Record::ServiceChange { ts, unit, from, to }),
        1 => (arb_ts(), arb_ts(), arb_text()).prop_map(|(from, to, reason)| Record::Gap { from, to, reason }),
        1 => (arb_text(), arb_ts()).prop_map(|(n, ts)| Record::TestStarted {
            run: TestRunId("run-1".into()),
            spec: TestSpec::new(TestKind::CpuStress, n),
            ts
        }),
        1 => (arb_ts(), prop::option::of(0.0_f32..1.0), arb_text(), 0_u64..1000, -1.0e6_f64..1.0e6).prop_map(
            |(ts, fraction, phase, errors, m)| Record::TestProgress(TestProgress {
                run: TestRunId("run-1".into()),
                ts,
                fraction,
                phase,
                errors,
                metrics: vec![("rate".into(), m)]
            })
        ),
        1 => (arb_ts(), arb_text(), arb_text()).prop_map(|(ts, a, b)| Record::TestMismatch {
            run: TestRunId("run-1".into()),
            m: TestMismatch { ts, worker: 1, location: "0x1".into(), expected: a, actual: b, detail: String::new() }
        }),
        1 => (arb_ts(), arb_ts(), arb_text()).prop_map(|(s, e, reason)| Record::TestFinished(TestResult::with_verdict(
            TestRunId("run-1".into()),
            TestSpec::new(TestKind::Ram, "r"),
            s,
            e,
            Verdict::Interrupted { reason }
        ))),
    ]
}

/// Records the writer itself adds; everything else must come back exactly as appended.
fn is_writer_owned(r: &Record) -> bool {
    matches!(
        RecordKind::of(r),
        RecordKind::SessionStart | RecordKind::MetricTable | RecordKind::Checkpoint | RecordKind::SessionEnd
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_sequences_round_trip_through_tiny_segments(
        recs in prop::collection::vec(arb_record(), 1..60),
        reopen_at in prop::option::of(0_usize..60),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_in(tmp.path());
        let c = WriterConfig { segment_bytes: 1500, index_block_bytes: 1024, ..cfg() };
        let mut w = SessionWriter::create(&store, new_session(1), c.clone()).unwrap();
        for i in 0..4 {
            w.append(&table(i, &format!("metric.{i}"))).unwrap();
        }
        let mut expected_gaps = 0;
        for (i, r) in recs.iter().enumerate() {
            if reopen_at == Some(i) {
                drop(w); // crash
                w = SessionWriter::open_append(&store, &sid(1), boot('a'), c.clone()).unwrap();
                expected_gaps += 1;
            }
            w.append(r).unwrap();
            if i % 7 == 6 {
                w.checkpoint().unwrap();
            }
        }
        w.finish(EndReason::CleanStop).unwrap();

        let mut r = SessionReader::open_dir(sid(1), &store.session_dir(&sid(1))).unwrap();
        let got: Vec<Record> = r.records(None, KindSet::ALL).map(|x| x.unwrap().record).filter(|x| !is_writer_owned(x)).collect();
        // Reopening adds exactly one recorder gap per crash; strip those, then compare exactly.
        let got_wo_reopen_gaps: Vec<&Record> = {
            let mut skip = expected_gaps;
            got.iter().filter(|x| {
                let is_reopen = matches!(x, Record::Gap { reason, .. } if reason.starts_with("writer reopened"));
                if is_reopen && skip > 0 { skip -= 1; false } else { true }
            }).collect()
        };
        prop_assert_eq!(got_wo_reopen_gaps.len(), recs.len());
        for (a, b) in got_wo_reopen_gaps.iter().zip(&recs) {
            prop_assert_eq!(*a, b);
        }
        prop_assert_eq!(r.metric_table().len(), 4);
        prop_assert!(r.verify_full(&CancelToken::new()).unwrap().is_clean());
        // A refreshed reader agrees with a fresh one.
        r.refresh().unwrap();
        let again: Vec<Record> = r.records(None, KindSet::ALL).map(|x| x.unwrap().record).collect();
        let fresh: Vec<Record> = SessionReader::open_dir(sid(1), &store.session_dir(&sid(1))).unwrap()
            .records(None, KindSet::ALL).map(|x| x.unwrap().record).collect();
        prop_assert_eq!(again, fresh);
    }

    #[test]
    fn arbitrary_damage_never_panics_and_never_invents_records(
        recs in prop::collection::vec(arb_record(), 1..30),
        edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..12),
        cut in prop::option::of(any::<prop::sample::Index>()),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let store = store_in(tmp.path());
        let mut w = SessionWriter::create(&store, new_session(1), cfg()).unwrap();
        for r in &recs {
            w.append(r).unwrap();
        }
        drop(w);
        let dir = store.session_dir(&sid(1));
        let seg = dir.join("seg-000001.hyc");
        let original = frames_of(&seg);
        let mut data = std::fs::read(&seg).unwrap();
        for (at, val) in &edits {
            let i = at.index(data.len());
            data[i] = *val;
        }
        if let Some(c) = cut {
            let n = c.index(data.len() + 1);
            data.truncate(n);
        }
        std::fs::write(&seg, &data).unwrap();
        let r = SessionReader::open_dir(sid(1), &dir).unwrap();
        let got: Vec<Record> = r.records(None, KindSet::ALL).map(|x| x.unwrap().record).collect();
        // Every record read back is one that was written (CRC32C makes anything else astronomically unlikely).
        for g in &got {
            prop_assert!(original.iter().any(|o| &o.record == g));
        }
        let _ = r.info();
        // The full scan is the ground truth. Whatever it finds damaged, a reader that has read everything
        // (even through a valid sidecar) must also report as damaged: no hint file may hide damage.
        let full = r.verify_full(&CancelToken::new()).unwrap();
        if !full.is_clean() {
            let seen = r.recovery();
            prop_assert!(!seen.is_clean(), "full scan: {:?}, reader: {:?}", full, seen);
        }
    }
}
