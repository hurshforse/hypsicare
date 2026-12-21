//! Regression tests of the independent crash-truthfulness gate: a crash is claimed only with positive evidence that
//! later records do not contradict; routine reports do not drive a headline; candidate causes are never verified;
//! limits of the recording (wall-clock steps, a store that stopped saving, torn tails, unknown boot ids) are
//! listed instead of hidden.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::incident::{AssessmentState, IncidentRequest, build_incident};
use hypsicare_analyze::previous_run::{
    EndingClass, JournalBoot, NextBootSource, PreviousRunReport, PreviousRunRequest, RecordingEnd, StaticJournal,
    build_previous_run,
};
use hypsicare_analyze::query::Query;
use hypsicare_analyze::timeline::{TimelineRequest, build_timeline};
use hypsicare_core::{
    BootId, Confidence, EndReason, Event, EventOrigin, EventSource, EventTag, Novelty, Reading, Record, Severity,
    TestKind, Unit,
};

const END: i64 = T0 + 5 * MIN;

/// Boot `a` (session 1): samples every second until `END`, then `tail`, unterminated.
fn boot_a(e: &Env, tail: impl FnOnce(&mut Rec)) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, END, SEC, |i| vec![("cpu.total.util", 20.0 + (i % 5) as f64)]);
    tail(&mut r);
    r.abandon();
}

fn later_session(e: &Env, id: u32, start_ms: i64, boot_char: char) {
    let mut r = Rec::start(&e.store, id, start_ms, boot_char);
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(start_ms + 10 * SEC, &[("cpu.total.util", 1.0)]);
    r.finish_at(start_ms + 11 * SEC, EndReason::CleanStop);
}

fn run_report(e: &Env, journal: Option<&StaticJournal>) -> PreviousRunReport {
    let q = Query::new(&e.store, Scope::All);
    let req = PreviousRunRequest { session: Some(sid(1)), ..PreviousRunRequest::default() };
    build_previous_run(&q, &req, journal.map(|j| j as &dyn hypsicare_analyze::previous_run::JournalSource)).unwrap()
}

fn text_of(r: &PreviousRunReport) -> String {
    format!("{:?} {:?} {:?} {:?}", r.ending.summary, r.ending.reasons, r.ending.missing, r.missing).to_lowercase()
}

const STALL: &str = "rcu: INFO: rcu_preempt detected stalls on CPUs/tasks";

#[test]
fn a_lockup_with_the_same_boot_logging_on_for_minutes_is_not_a_crash() {
    let e = env();
    boot_a(&e, |r| {
        r.kernel(END - 30 * SEC, Severity::Error, STALL, &[EventTag::Lockup]);
    });
    later_session(&e, 2, END + 3 * HOUR_MS, 'b');
    // The system journal of boot a: the stall, and ordinary lines for another 40 minutes (no shutdown lines).
    let a = boot('a');
    let j = StaticJournal::absent().with_boot(
        a.clone(),
        vec![
            journal_event(&a, END - 30 * SEC, Severity::Error, EventSource::Kernel, STALL, &[EventTag::Lockup]),
            journal_event(&a, END + 40 * MIN, Severity::Info, EventSource::Journal, "an ordinary line", &[]),
        ],
    );
    let r = run_report(&e, Some(&j));
    assert!(!matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
    assert_eq!(r.ending.class, EndingClass::RecorderStoppedOnly, "{:?}", r.ending);
    assert_eq!(r.ending.confidence, Confidence::Verified);
    assert!(text_of(&r).contains("kept running"), "{}", text_of(&r));
}

const HOUR_MS: i64 = 3_600_000;

#[test]
fn a_lockup_nothing_follows_is_suspected_never_verified_but_a_panic_still_is() {
    let e = env();
    boot_a(&e, |r| {
        r.kernel(END + 2 * SEC, Severity::Error, STALL, &[EventTag::Lockup]);
    });
    later_session(&e, 2, END + 90 * SEC, 'b');
    let r = run_report(&e, None);
    let EndingClass::EvidenceOfCrash { kinds } = &r.ending.class else { panic!("{:?}", r.ending) };
    assert_eq!(kinds, &[hypsicare_analyze::previous_run::CrashEvidenceKind::Lockup]);
    assert_eq!(r.ending.confidence, Confidence::Suspected, "{:?}", r.ending);
    assert!(!r.ending.summary.contains("Positive evidence"), "{}", r.ending.summary);

    // Same fixture with a plain oops: also only suspected.
    let e = env();
    boot_a(&e, |r| {
        r.kernel(END + 2 * SEC, Severity::Error, "Oops: 0002 [#1] PREEMPT SMP", &[]);
    });
    later_session(&e, 2, END + 90 * SEC, 'b');
    assert_eq!(run_report(&e, None).ending.confidence, Confidence::Suspected);

    // A panic after the lockup lifts the claim to verified.
    let e = env();
    boot_a(&e, |r| {
        r.kernel(END + 2 * SEC, Severity::Error, STALL, &[EventTag::Lockup]);
        r.kernel(END + 3 * SEC, Severity::Emergency, "Kernel panic - not syncing: hung", &[EventTag::Panic]);
    });
    later_session(&e, 2, END + 90 * SEC, 'b');
    assert_eq!(run_report(&e, None).ending.confidence, Confidence::Verified);
}

#[test]
fn a_kernel_report_long_after_the_recording_is_not_what_stopped_it() {
    let e = env();
    boot_a(&e, |_| {});
    later_session(&e, 2, END + 3 * HOUR_MS, 'b');
    let a = boot('a');
    let j = StaticJournal::absent().with_boot(
        a.clone(),
        vec![
            journal_event(
                &a,
                END + 2 * HOUR_MS,
                Severity::Emergency,
                EventSource::Kernel,
                "Kernel panic - not syncing: later",
                &[EventTag::Panic],
            ),
            // The boot logs on for ten minutes after the report: it was not the end of the boot.
            journal_event(&a, END + 2 * HOUR_MS + 10 * MIN, Severity::Info, EventSource::Journal, "still here", &[]),
        ],
    );
    let r = run_report(&e, Some(&j));
    assert!(!matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
    assert!(text_of(&r).contains("too long after"), "{}", text_of(&r));
}

const OOPS: &str = "Oops: 0002 [#1] PREEMPT SMP NOPTI";
const GPF: &str = "general protection fault, probably for non-canonical address 0xdead000000000100: 0000 [#1] SMP";

#[test]
fn an_oops_tagged_panic_by_the_collectors_is_suspected_never_verified() {
    for msg in [OOPS, GPF] {
        let e = env();
        boot_a(&e, |r| {
            r.kernel(END + 2 * SEC, Severity::Critical, msg, &[EventTag::Panic]);
        });
        later_session(&e, 2, END + 90 * SEC, 'b');
        let r = run_report(&e, None);
        assert!(matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
        assert_eq!(r.ending.confidence, Confidence::Suspected, "{msg}: {:?}", r.ending);
        assert!(!r.ending.summary.contains("Positive evidence"), "{}", r.ending.summary);
    }
}

#[test]
fn a_survived_tagged_oops_followed_by_an_orderly_shutdown_is_a_clean_shutdown() {
    for msg in [OOPS, GPF] {
        let e = env();
        boot_a(&e, |r| {
            r.kernel(END + 2 * SEC, Severity::Critical, msg, &[EventTag::Panic]);
        });
        later_session(&e, 2, END + HOUR_MS, 'b');
        let a = boot('a');
        let j = StaticJournal::absent().with_boot(
            a.clone(),
            vec![
                journal_event(&a, END + 2 * SEC, Severity::Critical, EventSource::Kernel, msg, &[EventTag::Panic]),
                journal_event(&a, END + 270 * SEC, Severity::Info, EventSource::Journal, "an ordinary line", &[]),
                journal_event(
                    &a,
                    END + 280 * SEC,
                    Severity::Info,
                    EventSource::Service,
                    "Reached target System Shutdown.",
                    &[],
                ),
            ],
        );
        let r = run_report(&e, Some(&j));
        assert_eq!(r.ending.class, EndingClass::CleanShutdownSeen, "{msg}: {:?}", r.ending);
        assert_eq!(r.ending.confidence, Confidence::Verified);
    }
    // An orderly shutdown straight after an oops (inside the survival margin) outranks it as well.
    let e = env();
    boot_a(&e, |r| {
        r.kernel(END + 2 * SEC, Severity::Critical, OOPS, &[EventTag::Panic]);
    });
    later_session(&e, 2, END + HOUR_MS, 'b');
    let a = boot('a');
    let j = StaticJournal::absent().with_boot(
        a.clone(),
        vec![
            journal_event(&a, END + 2 * SEC, Severity::Critical, EventSource::Kernel, OOPS, &[EventTag::Panic]),
            journal_event(
                &a,
                END + 4 * SEC,
                Severity::Info,
                EventSource::Service,
                "Reached target System Shutdown.",
                &[],
            ),
        ],
    );
    let r = run_report(&e, Some(&j));
    assert_eq!(r.ending.class, EndingClass::CleanShutdownSeen, "{:?}", r.ending);
}

#[test]
fn a_panic_that_is_the_last_entry_of_the_boot_long_after_the_recorder_stopped_is_a_verified_crash() {
    for after in [61 * SEC, 190 * SEC] {
        let e = env();
        boot_a(&e, |r| {
            r.kernel(END - 30 * SEC, Severity::Error, STALL, &[EventTag::Lockup]);
        });
        later_session(&e, 2, END + HOUR_MS, 'b');
        let a = boot('a');
        let j = StaticJournal::absent().with_boot(
            a.clone(),
            vec![
                journal_event(&a, END - 30 * SEC, Severity::Error, EventSource::Kernel, STALL, &[EventTag::Lockup]),
                journal_event(&a, END + 20 * SEC, Severity::Error, EventSource::Journal, "INFO: task x:1 blocked", &[]),
                journal_event(
                    &a,
                    END + after,
                    Severity::Emergency,
                    EventSource::Kernel,
                    "Kernel panic - not syncing: hung_task: blocked tasks",
                    &[EventTag::Panic],
                ),
            ],
        );
        let r = run_report(&e, Some(&j));
        assert!(matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{after}: {:?}", r.ending);
        assert_eq!(r.ending.confidence, Confidence::Verified, "{:?}", r.ending);
        assert!(text_of(&r).contains("recorder had stopped"), "{}", text_of(&r));
    }
}

#[test]
fn a_torn_tail_never_says_the_machine_stopped_and_stays_consistent_with_a_kept_running_boot() {
    let e = env();
    boot_a(&e, |_| {});
    tear_tail(&e.store, &sid(1), 3);
    // The same boot is recorded again: the system demonstrably kept running.
    later_session(&e, 2, END + 90 * SEC, 'a');
    let r = run_report(&e, None);
    assert_eq!(r.ending.class, EndingClass::RecorderStoppedOnly, "{:?}", r.ending);
    let said = text_of(&r);
    assert!(!said.contains("the machine stopped while it was being written"), "{said}");
    assert!(said.contains("incomplete") && said.contains("killed recorder"), "{said}");
    assert!(r.missing_samples.torn_tail_bytes > 0);
}

#[test]
fn torn_bytes_of_the_newest_segment_are_not_summed_across_segments() {
    // One segment: the figures agree. (The newest-segment figure itself is tested in the store.)
    let e = env();
    boot_a(&e, |_| {});
    tear_tail(&e.store, &sid(1), 3);
    let q = Query::new(&e.store, Scope::All);
    let sum = q.session(&sid(1)).unwrap().summary();
    let rec = sum.recovery.unwrap();
    assert_eq!(rec.newest_segment_torn_bytes, rec.torn_bytes);
    assert!(rec.newest_segment_torn_bytes > 0);
}

#[test]
fn an_all_zero_boot_id_never_proves_that_the_same_boot_kept_running() {
    let e = env();
    // The recorder stores 32 zeros when /proc/sys/kernel/random/boot_id cannot be read.
    let mut r = Rec::start(&e.store, 1, T0, '0');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, END, SEC, |_| vec![("cpu.total.util", 10.0)]);
    r.abandon();
    later_session(&e, 2, END + 3 * HOUR_MS, '0');
    let r = run_report(&e, None);
    assert_ne!(r.ending.class, EndingClass::RecorderStoppedOnly, "{:?}", r.ending);
    assert!(text_of(&r).contains("boot id"), "{}", text_of(&r));
    assert!(r.next_boot.as_ref().is_some_and(|n| n.boot_id.is_none()), "{:?}", r.next_boot);
}

#[test]
fn the_last_saved_sample_of_an_earlier_boot_is_the_last_write_not_the_largest_wall_time() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 60 * SEC, SEC, |_| vec![("cpu.total.util", 10.0)]);
    // The wall clock is stepped back by 30 s: the last write has a smaller wall time than an earlier one.
    r.sample(T0 + 30 * SEC, &[("cpu.total.util", 11.0)]);
    r.new_boot(T0 + 10 * MIN, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(T0 + 10 * MIN + SEC, &[("cpu.total.util", 1.0)]);
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let req = PreviousRunRequest { session: Some(sid(1)), boot: Some(boot('a')), ..PreviousRunRequest::default() };
    let rep = build_previous_run(&q, &req, None).unwrap();
    assert_eq!(rep.last_sample.unwrap().wall_ms, T0 + 30 * SEC, "write order decides, not the largest wall time");
}

fn clock_step(boot_id: &BootId, ms: i64) -> Event {
    let mut e = Event::new(
        ts(ms),
        Severity::Notice,
        EventSource::Recorder,
        "the wall clock was stepped backward by 120.0 s (not a gap in the data)",
        EventOrigin::new("recorder", "clock-step"),
    );
    e.boot_id = Some(boot_id.clone());
    e
}

#[test]
fn a_wall_clock_step_is_listed_in_previous_run_incident_and_timeline() {
    let e = env();
    boot_a(&e, |r| {
        let step = clock_step(&r.boot, END - 2 * MIN);
        r.w.append(&Record::Event(step)).unwrap();
    });
    let r = run_report(&e, None);
    assert!(r.missing.iter().any(|m| m.contains("wall clock was stepped")), "{:?}", r.missing);
    let q = Query::new(&e.store, Scope::All);
    let inc = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    assert!(inc.missing.iter().any(|m| m.contains("wall clock was stepped")), "{:?}", inc.missing);
    let tl = build_timeline(&q, &TimelineRequest::new(sid(1))).unwrap();
    assert!(tl.missing.iter().any(|m| m.contains("wall clock was stepped")), "{:?}", tl.missing);
}

#[test]
fn a_next_boot_dated_before_the_last_sample_is_found_and_its_gap_is_unknown_not_zero() {
    let e = env();
    boot_a(&e, |_| {});
    let b = boot('b');
    let j = StaticJournal::absent()
        .with_boots(Reading::Value(vec![
            JournalBoot { boot_id: boot('a'), first_ms: T0, last_ms: END },
            JournalBoot { boot_id: b.clone(), first_ms: END - 2 * MIN, last_ms: END + MIN },
        ]))
        .with_read_result(boot('a'), Reading::Value(hypsicare_analyze::previous_run::JournalBatch::default()));
    let r = run_report(&e, Some(&j));
    let n = r.next_boot.as_ref().expect("the next boot is found although its clock is behind");
    assert_eq!(n.source, NextBootSource::JournalBootList);
    assert_eq!(n.boot_id.as_ref(), Some(&b));
    assert_eq!(r.gap_ms, None, "a negative gap is unknown, not zero");
    assert!(r.missing.iter().any(|m| m.contains("before the last saved sample")), "{:?}", r.missing);
}

#[test]
fn the_power_loss_caveat_names_the_configured_checkpoint_interval() {
    let e = env();
    boot_a(&e, |_| {});
    let r = run_report(&e, None);
    assert_eq!(r.recording_end, RecordingEnd::NoEndRecord);
    // RecorderConfig::default() checkpoints every 5 s.
    assert!(r.missing.iter().any(|m| m.contains("every 5 s") && m.contains("power cut")), "{:?}", r.missing);
}

fn store_note(boot_id: &BootId, ms: i64) -> Event {
    let mut e = Event::new(
        ts(ms),
        Severity::Warning,
        EventSource::Recorder,
        "recorder store stopped saving records: LowDisk; no further records are being saved until the condition clears",
        EventOrigin::new("recorder", "store"),
    );
    e.boot_id = Some(boot_id.clone());
    e
}

#[test]
fn a_store_that_stopped_saving_is_listed_as_missing() {
    let e = env();
    boot_a(&e, |r| {
        let n = store_note(&r.boot, END - 4 * MIN);
        r.w.append(&Record::Event(n)).unwrap();
    });
    let r = run_report(&e, None);
    assert!(r.missing.iter().any(|m| m.contains("store reported") && m.contains("LowDisk")), "{:?}", r.missing);
    let q = Query::new(&e.store, Scope::All);
    let inc = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    assert!(inc.missing.iter().any(|m| m.contains("store reported") && m.contains("LowDisk")), "{:?}", inc.missing);
}

/// Four earlier boots log the same optical-drive I/O error every ten minutes; the last boot does too.
fn routine_io_error_boots(e: &Env) {
    let msg = "blk_update_request: I/O error, dev sr0, sector 0 op 0x0:(READ)";
    for n in 1..=4_u32 {
        let start = T0 + i64::from(n) * 4 * HOUR_MS;
        let mut r = Rec::start(&e.store, n, start, char::from(b'a' + n as u8));
        r.declare(&[("cpu.total.util", Unit::Percent)]);
        r.run(start, start + HOUR_MS, 10 * SEC, |_| vec![("cpu.total.util", 10.0)]);
        for i in 0..6 {
            r.kernel(start + 5 * MIN + i * 10 * MIN, Severity::Error, msg, &[EventTag::StorageTimeout]);
        }
        if n < 4 {
            r.finish(EndReason::CleanStop);
        } else {
            r.abandon();
        }
    }
}

#[test]
fn a_verified_report_seen_in_every_boot_does_not_drive_the_headline_and_a_hypothesis_is_never_verified() {
    let e = env();
    routine_io_error_boots(&e);
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(4))).unwrap();
    let f = rep.findings.iter().find(|f| f.id.starts_with("storage-io-error")).expect("the report is still listed");
    assert_eq!(f.confidence, Confidence::Verified, "the report itself is real");
    assert_eq!(f.novelty, Novelty::Routine);
    assert_ne!(rep.assessment.state, AssessmentState::VerifiedFaultReport, "{:?}", rep.assessment);
    assert!(rep.assessment.headline.contains("routine"), "{}", rep.assessment.headline);
    for h in &rep.hypotheses {
        assert_ne!(h.confidence, Confidence::Verified, "{h:?}");
    }
    let h = rep.hypotheses.iter().find(|h| h.title.contains("Storage")).unwrap();
    assert!(h.against.iter().any(|a| a.contains("routine")), "{h:?}");
}

#[test]
fn a_new_machine_check_stays_a_verified_fault_report_but_its_hypothesis_is_only_suspected() {
    let e = env();
    boot_a(&e, |r| {
        r.event(
            END - 20 * SEC,
            Severity::Critical,
            EventSource::Hardware,
            "mce: [Hardware Error]: Fatal machine check on CPU 3",
            &[EventTag::Mce],
        );
    });
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    assert_eq!(rep.assessment.state, AssessmentState::VerifiedFaultReport);
    assert!(rep.findings.iter().any(|f| f.id == "machine-check" && f.confidence == Confidence::Verified));
    let h = rep.hypotheses.iter().find(|h| h.supported_by.iter().any(|s| s == "machine-check")).unwrap();
    assert_eq!(h.confidence, Confidence::Suspected, "{h:?}");
}

#[test]
fn the_default_incident_point_is_the_last_saved_data_and_says_when_metrics_stopped_early() {
    let e = env();
    boot_a(&e, |r| {
        for i in 1..=30 {
            r.event(END + i * MIN, Severity::Info, EventSource::Journal, "ordinary", &[]);
        }
        r.event(
            END + 30 * MIN - 20 * SEC,
            Severity::Emergency,
            EventSource::Kernel,
            "Kernel panic - not syncing: Fatal",
            &[EventTag::Panic],
        );
    });
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    assert!(rep.findings.iter().any(|f| f.id == "kernel-panic"), "{:?}", rep.findings);
    assert_eq!(rep.assessment.state, AssessmentState::VerifiedFaultReport);
    assert!(rep.windows.incident_point_ms.unwrap() >= END + 29 * MIN, "{:?}", rep.windows);
    assert!(
        rep.missing.iter().any(|m| m.contains("metric samples stopped") && m.contains("29 min")),
        "{:?}",
        rep.missing
    );
}

#[test]
fn an_interrupted_test_reports_the_engines_running_total_not_only_the_itemised_mismatches() {
    let e = env();
    boot_a(&e, |r| {
        let run = r.next_run();
        r.test_started(&run, TestKind::Ram, "ram pass", END + 10 * SEC);
        for i in 0..3 {
            r.test_mismatch(&run, END + 20 * SEC + i * SEC, &format!("0x{i}"));
        }
        // The engines itemise at most a capped number; the progress record carries the true total.
        r.test_progress(&run, END + 40 * SEC, 50_000);
    });
    let q = Query::new(&e.store, Scope::All);
    let tests = q.session(&sid(1)).unwrap().tests().unwrap();
    let t = &tests.tests[0];
    assert_eq!(t.error_count, 50_000);
    assert_eq!(t.mismatches.len(), 3);
    let rep = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    let f = rep.findings.iter().find(|f| f.id.starts_with("test-verified-errors.")).expect("verified errors");
    assert!(f.summary.contains("50000") && f.summary.contains("Only 3"), "{}", f.summary);
}

#[test]
fn a_test_with_progress_errors_but_no_itemised_mismatch_is_not_shown_as_outcome_unknown() {
    let e = env();
    boot_a(&e, |r| {
        let run = r.next_run();
        r.test_started(&run, TestKind::Ram, "ram pass", END + 10 * SEC);
        r.test_progress(&run, END + 40 * SEC, 12);
    });
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    assert!(
        rep.findings.iter().any(|f| f.id.starts_with("test-verified-errors.") && f.confidence == Confidence::Verified)
    );
}

/// A pstore `Oops#` dump is stored for every oops, including the ones the kernel survives: it is a report like any
/// other oops (Suspected), and an orderly shutdown of the same boot outranks it. A `Panic#` dump stays fatal.
#[test]
fn a_pstore_oops_record_is_not_a_verified_crash_but_a_pstore_panic_record_is() {
    let pstore = |msg: &str| {
        let mut e = Event::new(
            ts(END + 92 * SEC),
            Severity::Alert,
            EventSource::Kernel,
            msg,
            EventOrigin::new("pstore", "dmesg-efi-1:0"),
        );
        e.boot_id = Some(boot('b'));
        e.tags = vec![EventTag::Panic];
        e
    };
    let next_boot = |e: &Env, dump: Event, end: EndReason| {
        let mut r = Rec::start(&e.store, 2, END + 90 * SEC, 'b');
        r.declare(&[("cpu.total.util", Unit::Percent)]);
        r.w.append(&Record::Event(dump)).unwrap();
        r.sample(END + 100 * SEC, &[("cpu.total.util", 1.0)]);
        r.finish_at(END + 101 * SEC, end);
    };
    let oops = "pstore record dmesg-efi-1: previous boot saved a kernel dump (Oops#1 part 1)";
    let panic = "pstore record dmesg-efi-1: previous boot saved a kernel dump (Panic#1 part 1)";

    // The oops dump alone: suspected.
    let e = env();
    boot_a(&e, |_| {});
    next_boot(&e, pstore(oops), EndReason::CleanStop);
    let r = run_report(&e, None);
    assert!(matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
    assert_eq!(r.ending.confidence, Confidence::Suspected, "{:?}", r.ending);

    // The same dump, and the boot ended with an orderly shutdown record: not a crash.
    let e = env();
    boot_a(&e, |r| {
        r.w.append(&Record::SessionEnd { ts: ts(END + 3 * SEC), reason: EndReason::Shutdown }).unwrap();
    });
    next_boot(&e, pstore(oops), EndReason::CleanStop);
    let r = run_report(&e, None);
    assert_eq!(r.ending.class, EndingClass::CleanShutdownSeen, "{:?}", r.ending);

    // A panic dump is positive evidence.
    let e = env();
    boot_a(&e, |_| {});
    next_boot(&e, pstore(panic), EndReason::CleanStop);
    let r = run_report(&e, None);
    assert_eq!(r.ending.confidence, Confidence::Verified, "{:?}", r.ending);
}

/// A `Panic#` record that nothing cleared stays in pstore: boot b's own recording shows it, and so does boot c's.
/// It describes the crash of an earlier boot, so it says nothing about how boot b ended, orderly or not.
#[test]
fn a_stale_pstore_panic_record_seen_in_the_boots_own_recording_is_not_evidence_about_that_boot() {
    let panic = "pstore record dmesg-efi-1: previous boot saved a kernel dump (Panic#1 part 1)";
    // A pstore event is stamped with the record file's modification time: the same record has the same stamp in
    // every boot that sees it, here the moment boot a crashed.
    let stale_mtime = END + 30 * SEC;
    let record = |_seen_at: i64| {
        let mut e = Event::new(
            ts(stale_mtime),
            Severity::Alert,
            EventSource::Kernel,
            panic,
            EventOrigin::new("pstore", "dmesg-efi-1:0"),
        );
        e.boot_id = None;
        e.tags = vec![EventTag::Panic];
        e
    };
    // boot a ends unterminated at END; boot b (session 2) starts 90 s later and records the stale dump at its
    // start, runs 5 minutes, then ends as `end`; boot c (session 3) records the identical dump at its start.
    let build = |orderly: bool, with_c: bool| {
        let e = env();
        boot_a(&e, |_| {});
        let b0 = END + 90 * SEC;
        let mut r = Rec::start(&e.store, 2, b0, 'b');
        r.declare(&[("cpu.total.util", Unit::Percent)]);
        r.w.append(&Record::Event(record(b0 + 2 * SEC))).unwrap();
        r.run(b0 + 3 * SEC, b0 + 5 * MIN, SEC, |_| vec![("cpu.total.util", 3.0)]);
        if orderly {
            r.finish_at(b0 + 5 * MIN + SEC, EndReason::Shutdown);
        } else {
            r.abandon();
        }
        if with_c {
            let c0 = b0 + 10 * MIN;
            let mut r = Rec::start(&e.store, 3, c0, 'c');
            r.declare(&[("cpu.total.util", Unit::Percent)]);
            r.w.append(&Record::Event(record(c0 + 2 * SEC))).unwrap();
            r.sample(c0 + 10 * SEC, &[("cpu.total.util", 1.0)]);
            r.finish_at(c0 + 11 * SEC, EndReason::CleanStop);
        }
        e
    };
    let report_for_b = |e: &Env| {
        let q = Query::new(&e.store, Scope::All);
        let req = PreviousRunRequest { session: Some(sid(2)), ..PreviousRunRequest::default() };
        build_previous_run(&q, &req, None).unwrap()
    };

    // Orderly shutdown of boot b: not a crash, whatever pstore still holds.
    let r = report_for_b(&build(true, true));
    assert_eq!(r.ending.class, EndingClass::CleanShutdownSeen, "{:?}", r.ending);
    // Boot b just stops: its ending is unknown (the stale record is not evidence), never a Verified crash.
    let r = report_for_b(&build(false, true));
    assert!(!matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
    // The crash of boot a is still verified from the first sighting of the record, in boot b's window.
    let e = build(true, true);
    let r = run_report(&e, None);
    assert_eq!(r.ending.confidence, Confidence::Verified, "boot a really crashed: {:?}", r.ending);
    assert!(matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
}

/// ramoops reuses its slot names (`dmesg-ramoops-0`) in every boot, and the header line reads the same
/// (`Panic#1 part 1`). Only the record's time tells a new dump from the stale one: a genuine new panic of the
/// analysed boot, written into the same slot, is still evidence.
#[test]
fn a_new_ramoops_panic_in_a_reused_slot_is_not_taken_for_the_stale_record() {
    let panic = "pstore record dmesg-ramoops-0: previous boot saved a kernel dump (Panic#1 part 1)";
    let record = |mtime: i64| {
        let mut e = Event::new(
            ts(mtime),
            Severity::Alert,
            EventSource::Kernel,
            panic,
            EventOrigin::new("pstore", "dmesg-ramoops-0:0"),
        );
        e.boot_id = None;
        e.tags = vec![EventTag::Panic];
        e
    };
    let stale_mtime = END + 30 * SEC;
    let e = env();
    boot_a(&e, |_| {});
    let b0 = END + 90 * SEC;
    let mut r = Rec::start(&e.store, 2, b0, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.w.append(&Record::Event(record(stale_mtime))).unwrap();
    r.run(b0 + 3 * SEC, b0 + 5 * MIN, SEC, |_| vec![("cpu.total.util", 3.0)]);
    r.abandon();
    // boot b really panicked at its end; boot c finds the new record in the same slot
    let c0 = b0 + 10 * MIN;
    let mut r = Rec::start(&e.store, 3, c0, 'c');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.w.append(&Record::Event(record(b0 + 5 * MIN + 2 * SEC))).unwrap();
    r.sample(c0 + 10 * SEC, &[("cpu.total.util", 1.0)]);
    r.finish_at(c0 + 11 * SEC, EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let req = PreviousRunRequest { session: Some(sid(2)), ..PreviousRunRequest::default() };
    let r = build_previous_run(&q, &req, None).unwrap();
    assert!(matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", r.ending);
    assert_eq!(r.ending.confidence, Confidence::Verified, "{:?}", r.ending);
}

/// Boot b recorded no pstore record at all; boot c shows a Panic record stamped before boot b even began (an older
/// crash that nothing cleared). Reading the next session's pstore records whatever their stamp must not turn
/// that record into evidence about boot b.
#[test]
fn a_pstore_record_older_than_the_analysed_boot_is_never_evidence_about_it() {
    let e = env();
    boot_a(&e, |_| {});
    let b0 = END + 90 * SEC;
    let mut r = Rec::start(&e.store, 2, b0, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(b0 + 3 * SEC, b0 + 5 * MIN, SEC, |_| vec![("cpu.total.util", 3.0)]);
    r.abandon();
    let c0 = b0 + 10 * MIN;
    let mut r = Rec::start(&e.store, 3, c0, 'c');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    let mut old = Event::new(
        ts(b0 - 3600 * SEC),
        Severity::Alert,
        EventSource::Kernel,
        "pstore record dmesg-efi-9: previous boot saved a kernel dump (Panic#1 part 1)",
        EventOrigin::new("pstore", "dmesg-efi-9:0"),
    );
    old.boot_id = None;
    old.tags = vec![EventTag::Panic];
    r.w.append(&Record::Event(old)).unwrap();
    r.sample(c0 + 10 * SEC, &[("cpu.total.util", 1.0)]);
    r.finish_at(c0 + 11 * SEC, EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let req = PreviousRunRequest { session: Some(sid(2)), ..PreviousRunRequest::default() };
    let rep = build_previous_run(&q, &req, None).unwrap();
    assert!(!matches!(rep.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", rep.ending);
}

#[test]
fn a_burst_of_identical_reports_is_summarised_and_a_terminal_panic_reads_coherently() {
    let e = env();
    boot_a(&e, |r| {
        for i in 0..400 {
            r.kernel(END - 30 * SEC + i * 20, Severity::Error, STALL, &[EventTag::Lockup]);
        }
    });
    later_session(&e, 2, END + HOUR_MS, 'b');
    let a = boot('a');
    let mut lines: Vec<_> = (0..400)
        .map(|i| {
            journal_event(&a, END - 30 * SEC + i * 20, Severity::Error, EventSource::Kernel, STALL, &[EventTag::Lockup])
        })
        .collect();
    lines.push(journal_event(&a, END + 45 * SEC, Severity::Error, EventSource::Kernel, OOPS, &[EventTag::Panic]));
    lines.push(journal_event(
        &a,
        END + 190 * SEC,
        Severity::Emergency,
        EventSource::Kernel,
        "Kernel panic - not syncing: hung_task: blocked tasks",
        &[EventTag::Panic],
    ));
    lines.push(journal_event(
        &a,
        END + 190 * SEC + 100,
        Severity::Emergency,
        EventSource::Kernel,
        "---[ end Kernel panic - not syncing: hung_task: blocked tasks ]---",
        &[EventTag::Panic],
    ));
    let j = StaticJournal::absent().with_boot(a.clone(), lines);
    let r = run_report(&e, Some(&j));
    assert_eq!(r.ending.confidence, Confidence::Verified, "{:?}", r.ending);
    assert!(r.ending.evidence.len() < 40, "{} evidence items", r.ending.evidence.len());
    let said = r.ending.reasons.join(" | ");
    assert!(said.contains("not itemised"), "{said}");
    assert!(!said.contains("the kernel logged the kernel logged"), "{said}");
    assert!(!said.contains("so it is not counted"), "{said}");
    assert_eq!(said.matches("nothing of this boot follows it").count(), 1, "{said}");
}
