//! Previous-run reconstruction on synthetic sessions: honest classification of how a recording ended.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::error::AnalyzeError;
use hypsicare_analyze::previous_run::{
    CAVEAT_POWER_LOSS, CAVEAT_RECORDING_INTERRUPTION, CrashEvidenceKind, EndingClass, JournalBoot, LogsUnavailable,
    NextBootSource, PreviousBootLogs, PreviousRunReport, PreviousRunRequest, RecordingEnd, StaticJournal,
    build_previous_run,
};
use hypsicare_analyze::query::{Query, TestState};
use hypsicare_core::{
    Confidence, EndReason, EventSource, EventTag, Missing, Reading, Severity, TestKind, Unavailable, Unit,
};

const END: i64 = T0 + 5 * MIN;

fn first_boot(e: &Env, tail: impl FnOnce(&mut Rec)) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("cpu.temp", Unit::Celsius)]);
    r.run(T0, END, SEC, |i| vec![("cpu.total.util", 20.0 + (i % 5) as f64), ("cpu.temp", 50.0)]);
    tail(&mut r);
    r.abandon();
}

fn second_boot(e: &Env, msgs: &[&str]) {
    let mut r = Rec::start(&e.store, 2, END + 90 * SEC, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    for (i, m) in msgs.iter().enumerate() {
        r.event(END + 91 * SEC + i as i64 * SEC, Severity::Info, EventSource::Kernel, m, &[]);
    }
    r.sample(END + 100 * SEC, &[("cpu.total.util", 1.0)]);
    r.finish_at(END + 101 * SEC, EndReason::CleanStop);
}

fn report(e: &Env, journal: Option<&StaticJournal>) -> PreviousRunReport {
    let q = Query::new(&e.store, Scope::All);
    let req = PreviousRunRequest { session: Some(sid(1)), ..PreviousRunRequest::default() };
    build_previous_run(&q, &req, journal.map(|j| j as &dyn hypsicare_analyze::previous_run::JournalSource)).unwrap()
}

#[test]
fn oom_storm_then_new_boot_is_suspected_power_loss_not_crash() {
    let e = env();
    first_boot(&e, |r| {
        for i in 0..20 {
            r.kernel(
                END - 60 * SEC + i * SEC,
                Severity::Error,
                "Out of memory: Killed process 4242 (stress)",
                &[EventTag::Oom],
            );
        }
        let run = r.next_run();
        r.test_started(&run, TestKind::Ram, "ram", END - 90 * SEC);
        r.test_progress(&run, END - 5 * SEC, 0);
    });
    second_boot(&e, &["Linux version 6.8"]);
    let rep = report(&e, None);
    assert_eq!(rep.recording_end, RecordingEnd::NoEndRecord);
    assert_eq!(rep.ending.class, EndingClass::PowerLossOrHardResetSuspected);
    assert_eq!(rep.ending.confidence, Confidence::Uncertain, "journal unavailable lowers confidence");
    let nb = rep.next_boot.as_ref().unwrap();
    assert_eq!(nb.source, NextBootSource::LaterSession);
    assert_eq!(rep.gap_ms, Some(nb.first_seen_ms - rep.last_sample.unwrap().wall_ms));
    assert_eq!(rep.unfinished_tests.len(), 1);
    assert!(matches!(rep.unfinished_tests[0].state, TestState::Unfinished));
    assert!(rep.caveats.contains(&CAVEAT_RECORDING_INTERRUPTION.to_string()));
    assert!(rep.caveats.contains(&CAVEAT_POWER_LOSS.to_string()));
    assert!(matches!(
        rep.previous_boot_logs,
        PreviousBootLogs::Unavailable { reason: LogsUnavailable::NotQueried, .. }
    ));
    assert!(!rep.recorded_events.is_empty());
}

#[test]
fn kernel_panic_is_verified_crash_evidence() {
    let e = env();
    first_boot(&e, |r| {
        r.kernel(END - 3 * SEC, Severity::Critical, "Kernel panic - not syncing: Fatal exception", &[EventTag::Panic]);
    });
    second_boot(&e, &[]);
    let rep = report(&e, None);
    match &rep.ending.class {
        EndingClass::EvidenceOfCrash { kinds } => assert_eq!(kinds, &vec![CrashEvidenceKind::KernelPanicOrOops]),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(rep.ending.confidence, Confidence::Verified);
    assert!(!rep.ending.evidence.is_empty());
}

#[test]
fn unclean_filesystem_recovery_next_boot_is_only_suspected() {
    let e = env();
    first_boot(&e, |_| {});
    second_boot(&e, &["EXT4-fs (sda2): recovering journal"]);
    let rep = report(&e, None);
    match &rep.ending.class {
        EndingClass::EvidenceOfCrash { kinds } => {
            assert_eq!(kinds, &vec![CrashEvidenceKind::UncleanFilesystemRecovery])
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(rep.ending.confidence, Confidence::Suspected);
    assert!(rep.ending.summary.contains("not established") || rep.ending.summary.contains("not orderly"));
}

#[test]
fn clean_shutdown_seen_in_injected_journal() {
    let e = env();
    first_boot(&e, |_| {});
    second_boot(&e, &[]);
    let j = StaticJournal::absent().with_boot(
        boot('a'),
        vec![
            journal_event(&boot('a'), END - 10 * SEC, Severity::Info, EventSource::Service, "Started foo.", &[]),
            journal_event(
                &boot('a'),
                END + 4 * SEC,
                Severity::Info,
                EventSource::Service,
                "Reached target Shutdown.",
                &[],
            ),
        ],
    );
    let rep = report(&e, Some(&j));
    assert_eq!(rep.ending.class, EndingClass::CleanShutdownSeen);
    match &rep.previous_boot_logs {
        PreviousBootLogs::Available { events, .. } => assert_eq!(events.len(), 2),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn shutdown_text_from_an_untrusted_source_is_not_believed() {
    let e = env();
    first_boot(&e, |_| {});
    second_boot(&e, &[]);
    let j = StaticJournal::absent().with_boot(
        boot('a'),
        vec![journal_event(
            &boot('a'),
            END + SEC,
            Severity::Info,
            EventSource::Journal,
            "Reached target Shutdown.",
            &[],
        )],
    );
    let rep = report(&e, Some(&j));
    assert_eq!(rep.ending.class, EndingClass::PowerLossOrHardResetSuspected);
    assert_eq!(rep.ending.confidence, Confidence::Suspected);
}

#[test]
fn quiet_unterminated_session_without_evidence_is_inconclusive() {
    let e = env();
    first_boot(&e, |_| {});
    let q = Query::new(&e.store, Scope::All);
    let rep = build_previous_run(&q, &PreviousRunRequest::default(), None).unwrap();
    assert_eq!(rep.ending.class, EndingClass::Unknown);
    assert_eq!(rep.ending.confidence, Confidence::Uncertain);
    assert!(rep.next_boot.is_none());
    assert!(rep.gap_ms.is_none());
    assert!(rep.ending.summary.to_lowercase().contains("inconclusive"));
    assert!(rep.ending.missing.iter().any(|m| m.contains("no evidence of a later boot")));
}

#[test]
fn torn_tail_is_reported_not_hidden() {
    let e = env();
    first_boot(&e, |_| {});
    let id = sid(1);
    tear_tail(&e.store, &id, 7);
    let q = Query::new(&e.store, Scope::All);
    let rep = build_previous_run(&q, &PreviousRunRequest::default(), None).unwrap();
    assert!(rep.missing_samples.torn_tail_bytes > 0, "{:?}", rep.missing_samples);
    assert!(rep.last_sample.is_some(), "the samples before the torn frame survive");
    assert!(rep.missing.iter().any(|m| m.contains("last write of the recording is incomplete")), "{:?}", rep.missing);
    assert!(rep.ending.reasons.iter().any(|m| m.contains("incomplete")));
    assert_eq!(rep.ending.class, EndingClass::Unknown, "a torn tail alone is not a crash claim");
    // Regression (crash-truth gate): a torn tail never says the machine stopped; it names the possible causes.
    let text = format!("{:?} {:?}", rep.missing, rep.ending.reasons).to_lowercase();
    assert!(!text.contains("the machine stopped while it was being written"), "{text}");
    assert!(text.contains("killed") && text.contains("full disk"), "{text}");
}

#[test]
fn journal_failures_are_explained() {
    let e = env();
    first_boot(&e, |_| {});
    second_boot(&e, &[]);
    let cases: Vec<(StaticJournal, LogsUnavailable)> = vec![
        (StaticJournal::absent(), LogsUnavailable::JournalAbsent),
        (
            StaticJournal::absent().with_boots(Reading::Unavailable(Missing::new(Unavailable::PermissionDenied))),
            LogsUnavailable::PermissionDenied,
        ),
        (
            StaticJournal::absent().with_boots(Reading::Value(vec![JournalBoot {
                boot_id: boot('z'),
                first_ms: T0 + 1_000_000,
                last_ms: T0 + 2_000_000,
            }])),
            LogsUnavailable::BootNotRetained,
        ),
    ];
    for (j, want) in cases {
        let rep = report(&e, Some(&j));
        match &rep.previous_boot_logs {
            PreviousBootLogs::Unavailable { reason, .. } => assert_eq!(*reason, want),
            other => panic!("unexpected {other:?}"),
        }
        assert!(rep.missing.iter().any(|m| m.contains("previous-boot logs unavailable")));
    }
}

#[test]
fn two_boots_in_one_session_report_the_chosen_boot() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 60 * SEC, SEC, |_| vec![("cpu.total.util", 10.0)]);
    r.new_boot(T0 + 120 * SEC, 'b');
    r.run(T0 + 121 * SEC, T0 + 180 * SEC, SEC, |_| vec![("cpu.total.util", 11.0)]);
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let req = PreviousRunRequest { session: Some(sid(1)), boot: Some(boot('a')), ..PreviousRunRequest::default() };
    let rep = build_previous_run(&q, &req, None).unwrap();
    assert_eq!(rep.boot_id, Some(boot('a')));
    let nb = rep.next_boot.unwrap();
    assert_eq!(nb.source, NextBootSource::SameSession);
    assert_eq!(nb.boot_id, Some(boot('b')));
    assert!(rep.last_sample.unwrap().wall_ms <= T0 + 60 * SEC);
    assert_eq!(rep.recording_end, RecordingEnd::NoEndRecord);
}

#[test]
fn same_boot_recorded_again_means_only_the_recorder_stopped() {
    let e = env();
    first_boot(&e, |_| {});
    let mut r = Rec::start(&e.store, 2, END + 30 * SEC, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(END + 31 * SEC, &[("cpu.total.util", 1.0)]);
    r.finish_at(END + 32 * SEC, EndReason::CleanStop);
    let rep = report(&e, None);
    assert_eq!(rep.ending.class, EndingClass::RecorderStoppedOnly);
    assert_eq!(rep.ending.confidence, Confidence::Verified);
}

#[test]
fn missing_sensor_is_listed_not_zeroed() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("gpu.0.temp", Unit::Celsius)]);
    for i in 0..120 {
        r.sample_mixed(T0 + i * SEC, &[("cpu.total.util", 5.0)], &[("gpu.0.temp", Unavailable::Asleep)]);
    }
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let rep = build_previous_run(&q, &PreviousRunRequest::default(), None).unwrap();
    let m = rep.missing_samples.unavailable_metrics.iter().find(|m| m.metric.as_str() == "gpu.0.temp").unwrap();
    assert!(m.never_had_a_value);
    assert!(m.reasons.iter().any(|(k, n)| *k == Unavailable::Asleep && *n > 0));
}

#[test]
fn finished_and_active_sessions_are_not_applicable() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 1.0)]);
    r.finish(EndReason::CleanStop);
    let q = Query::new(&e.store, Scope::All);
    let err = build_previous_run(&q, &PreviousRunRequest::default(), None).unwrap_err();
    assert!(matches!(err, AnalyzeError::NotApplicable(_)));
    let rep =
        build_previous_run(&q, &PreviousRunRequest { session: Some(sid(1)), ..Default::default() }, None).unwrap();
    assert_eq!(rep.recording_end, RecordingEnd::CleanStop);
}

#[test]
fn report_is_deterministic() {
    let e = env();
    first_boot(&e, |r| {
        r.kernel(END - 3 * SEC, Severity::Error, "Out of memory", &[EventTag::Oom]);
    });
    second_boot(&e, &[]);
    let a = serde_json::to_string(&report(&e, None)).unwrap();
    let b = serde_json::to_string(&report(&e, None)).unwrap();
    assert_eq!(a, b);
}

// ---- Review regressions: untrusted text, non-fatal warnings, same-boot proof, StoreJournal ----

fn only_crash_kinds(rep: &PreviousRunReport) -> Option<&Vec<CrashEvidenceKind>> {
    match &rep.ending.class {
        EndingClass::EvidenceOfCrash { kinds } => Some(kinds),
        _ => None,
    }
}

fn pstore_event(boot_char: char, ms: i64, msg: &str) -> hypsicare_core::Event {
    let mut e = hypsicare_core::Event::new(
        ts(ms),
        Severity::Alert,
        EventSource::Kernel,
        msg,
        hypsicare_core::EventOrigin::new("pstore", "dmesg-efi-1:0"),
    );
    e.boot_id = Some(boot(boot_char));
    e.tags = vec![EventTag::Panic];
    e
}

#[test]
fn user_program_text_is_not_a_kernel_panic() {
    let e = env();
    first_boot(&e, |r| {
        r.event(END - 30 * SEC, Severity::Info, EventSource::Journal, "firefox[42]: search: kernel panic fix", &[]);
        r.event(
            END - 20 * SEC,
            Severity::Info,
            EventSource::Journal,
            "x: Kernel panic - not syncing",
            &[EventTag::Panic],
        );
        r.annotation(END - 10 * SEC, "note: Kernel panic - not syncing: test");
    });
    second_boot(&e, &[]);
    let rep = report(&e, None);
    assert!(only_crash_kinds(&rep).is_none(), "{:?}", rep.ending);
    assert_eq!(rep.ending.class, EndingClass::PowerLossOrHardResetSuspected);
}

#[test]
fn non_fatal_warnings_are_not_crash_evidence() {
    let cases: [(EventSource, Severity, &str, EventTag); 4] = [
        (EventSource::Service, Severity::Error, "foo.service: Watchdog timeout (limit 3min)!", EventTag::Watchdog),
        (
            EventSource::Kernel,
            Severity::Critical,
            "INFO: task foo:12 blocked for more than 120 seconds.",
            EventTag::Lockup,
        ),
        (
            EventSource::Kernel,
            Severity::Warning,
            "clocksource: timekeeping watchdog on CPU2: Marking clocksource 'tsc' as unstable",
            EventTag::Watchdog,
        ),
        // The corrected-error line exactly as the file-log reader emits it (source File, severity Critical).
        (EventSource::File, Severity::Critical, "mce: [Hardware Error]: Machine check events logged", EventTag::Mce),
    ];
    for (source, sev, msg, tag) in cases {
        let e = env();
        first_boot(&e, |r| {
            r.event(END - 30 * SEC, sev, source, msg, &[tag]);
        });
        second_boot(&e, &[]);
        let rep = report(&e, None);
        assert!(only_crash_kinds(&rep).is_none(), "{msg}: {:?}", rep.ending);
        assert_eq!(rep.ending.class, EndingClass::PowerLossOrHardResetSuspected, "{msg}");
    }
}

#[test]
fn pstore_records_count_only_for_panic_reasons() {
    for (msg, crash) in [
        ("pstore record dmesg-efi-1: previous boot saved a kernel dump (Panic#1 part 1)", true),
        ("pstore record dmesg-efi-1: previous boot saved a kernel dump (Reboot#1 part 1)", false),
        ("pstore record dmesg-efi-1: previous boot saved a kernel dump (Poweroff#1 part 1)", false),
    ] {
        let e = env();
        first_boot(&e, |_| {});
        let mut r = Rec::start(&e.store, 2, END + 90 * SEC, 'b');
        r.declare(&[("cpu.total.util", Unit::Percent)]);
        let mut ev = pstore_event('b', END + 92 * SEC, msg);
        if !crash {
            ev.severity = Severity::Notice;
            ev.tags.clear();
        }
        r.w.append(&hypsicare_core::Record::Event(ev)).unwrap();
        r.sample(END + 100 * SEC, &[("cpu.total.util", 1.0)]);
        r.finish_at(END + 101 * SEC, EndReason::CleanStop);
        let rep = report(&e, None);
        assert_eq!(only_crash_kinds(&rep).is_some(), crash, "{msg}: {:?}", rep.ending);
        if crash {
            assert_eq!(rep.ending.confidence, Confidence::Verified);
        }
    }
}

#[test]
fn the_same_boot_continuing_outranks_a_logged_lockup() {
    // A real soft lockup was logged, but a later session records the SAME boot: Linux kept running.
    let e = env();
    first_boot(&e, |r| {
        r.kernel(
            END - 60 * SEC,
            Severity::Critical,
            "BUG: soft lockup - CPU#3 stuck for 22s! [x:1]",
            &[EventTag::Lockup],
        );
    });
    let mut r = Rec::start(&e.store, 2, END + 90 * SEC, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.sample(END + 100 * SEC, &[("cpu.total.util", 1.0)]);
    r.finish_at(END + 101 * SEC, EndReason::CleanStop);
    let rep = report(&e, None);
    assert_eq!(rep.ending.class, EndingClass::RecorderStoppedOnly, "{:?}", rep.ending);
    assert!(rep.ending.reasons.iter().any(|m| m.contains("kept running")));

    // Same with only `current_boot` known (no later session).
    let e = env();
    first_boot(&e, |r| {
        r.kernel(
            END - 60 * SEC,
            Severity::Critical,
            "BUG: soft lockup - CPU#3 stuck for 22s! [x:1]",
            &[EventTag::Lockup],
        );
    });
    let q = Query::new(&e.store, Scope::All);
    let req =
        PreviousRunRequest { session: Some(sid(1)), current_boot: Some(boot('a')), ..PreviousRunRequest::default() };
    let rep = build_previous_run(&q, &req, None).unwrap();
    assert_eq!(rep.ending.class, EndingClass::RecorderStoppedOnly, "{:?}", rep.ending);
}

#[test]
fn the_recorders_own_events_do_not_count_as_a_journal() {
    use hypsicare_analyze::previous_run::StoreJournal;
    let e = env();
    first_boot(&e, |_| {});
    second_boot(&e, &[]);
    let q = Query::new(&e.store, Scope::All);
    let sj = StoreJournal::new(q.clone());
    let req = PreviousRunRequest { session: Some(sid(1)), ..PreviousRunRequest::default() };
    let with_store = build_previous_run(&q, &req, Some(&sj)).unwrap();
    let without = build_previous_run(&q, &req, None).unwrap();
    assert_eq!(with_store.ending.class, EndingClass::PowerLossOrHardResetSuspected);
    assert_eq!(with_store.ending.confidence, Confidence::Uncertain, "no system journal was read");
    assert_eq!(with_store.ending.confidence, without.ending.confidence);
    assert!(with_store.ending.missing.iter().any(|m| m.contains("journal")));
}
