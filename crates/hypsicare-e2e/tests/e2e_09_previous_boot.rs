//! CRITERION: "The previous-boot view is honest: logs of the failed boot are aligned to the recording's final
//! minutes by boot id, a boot the journal no longer holds is reported as exactly that, and a torn tail is described
//! as possibly missing the newest data."
//!
//! Evidence: a synthetic two-boot store written through the real store (boot A: unterminated, killed mid-run;
//! boot B: the next session) and an injected `JournalSource` (`StaticJournal`) for every journal situation:
//! retained, retained with a foreign boot mixed in, boot not listed, boot listed but unreadable, journal absent,
//! journal not asked. The classification (clean shutdown seen / crash evidence / power loss suspected) is checked
//! per journal content, and the same store is exported to Markdown and the wording is read back. Run with
//! `cargo test -p hypsicare-e2e --test e2e_09_previous_boot -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::previous_run::{
    EndingClass, JournalBatch, JournalBoot, LogsUnavailable, PreviousBootLogs, PreviousRunReport, PreviousRunRequest,
    RecordingEnd, StaticJournal, build_previous_run,
};
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{
    CancelToken, EndReason, Event, EventOrigin, EventSource, Missing, Reading, SessionId, Severity, Unavailable, Unit,
};
use hypsicare_report::{ExportRequest, ExportScope, Layout, RedactionPolicy, export};

const SAMPLES_UNTIL: i64 = T0 + 20 * MIN;

fn jev(ms: i64, boot_char: char, source: EventSource, msg: &str) -> Event {
    let mut e = Event::new(ts(ms), Severity::Warning, source, msg, EventOrigin::new("journal", format!("j-{ms}")));
    e.boot_id = Some(boot(boot_char));
    e
}

/// Boot A (unterminated, last sample at `SAMPLES_UNTIL - 10 s`), then boot B as a later session.
fn two_boots(home: &Home) -> (SessionId, SessionId) {
    let store = home.store();
    let mut a = Rec::start(&store, 1, T0, 'a', host_named("host-a"));
    a.declare(&[("cpu.total.util", Unit::Percent)]);
    let mut t = T0 + 10 * SEC;
    while t < SAMPLES_UNTIL {
        a.sample(t, &[("cpu.total.util", 30.0 + (t / SEC % 5) as f64)]);
        t += 10 * SEC;
    }
    a.event(SAMPLES_UNTIL - 3 * MIN, Severity::Info, EventSource::Journal, "recorder-side: nothing unusual", &[]);
    let s1 = a.abandon();
    let mut b = Rec::start(&store, 2, SAMPLES_UNTIL + 5 * MIN, 'b', host_named("host-a"));
    b.declare(&[("cpu.total.util", Unit::Percent)]);
    b.sample(SAMPLES_UNTIL + 5 * MIN + 10 * SEC, &[("cpu.total.util", 5.0)]);
    let s2 = b.finish(EndReason::CleanStop);
    (s1, s2)
}

fn report(home: &Home, s1: &SessionId, journal: Option<&StaticJournal>) -> PreviousRunReport {
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let req = PreviousRunRequest { session: Some(s1.clone()), ..PreviousRunRequest::default() };
    build_previous_run(&q, &req, journal.map(|j| j as &dyn hypsicare_analyze::previous_run::JournalSource)).unwrap()
}

fn logs_unavailable(r: &PreviousRunReport) -> (LogsUnavailable, String) {
    match &r.previous_boot_logs {
        PreviousBootLogs::Unavailable { reason, detail } => (*reason, detail.clone()),
        other => panic!("expected unavailable logs, got {other:?}"),
    }
}

#[test]
fn previous_boot_logs_are_aligned_to_the_final_minutes_by_boot_id() {
    let home = Home::new();
    let (s1, _s2) = two_boots(&home);
    let last = T0 + 20 * MIN - 10 * SEC;
    let journal = StaticJournal::absent().with_boot(
        boot('a'),
        vec![
            jev(last + 20 * SEC, 'a', EventSource::Kernel, "late kernel line after the last sample"),
            jev(last - 90 * SEC, 'a', EventSource::Journal, "ordinary line 90 s before"),
            jev(last - 5 * SEC, 'a', EventSource::Journal, "ordinary line 5 s before"),
            jev(last - 30 * MIN, 'a', EventSource::Journal, "older than the final window"),
            jev(last - 4 * SEC, 'b', EventSource::Journal, "a line of ANOTHER boot mixed into the batch"),
        ],
    );
    let r = report(&home, &s1, Some(&journal));
    assert_eq!(r.recording_end, RecordingEnd::NoEndRecord);
    assert_eq!(r.last_sample.unwrap().wall_ms, last);
    let PreviousBootLogs::Available { boot_id, events, dropped_other_boot, .. } = &r.previous_boot_logs else {
        panic!("journal logs should be available: {:?}", r.previous_boot_logs)
    };
    assert_eq!(boot_id, &boot('a'));
    assert_eq!(*dropped_other_boot, 1, "the foreign boot's line is dropped, and counted");
    assert!(events.iter().all(|e| e.event.boot_id.as_ref() == Some(&boot('a'))));
    let offsets: Vec<i64> = events.iter().map(|e| e.offset_ms).collect();
    assert!(offsets.windows(2).all(|w| w[0] <= w[1]), "chronological: {offsets:?}");
    for e in events {
        assert_eq!(e.offset_ms, e.event.ts.wall_ms - last, "offset is relative to the last saved sample");
    }
    let msgs: Vec<&str> = events.iter().map(|e| e.event.message.as_str()).collect();
    assert!(msgs.contains(&"late kernel line after the last sample") && msgs.contains(&"ordinary line 5 s before"));
    assert!(!msgs.iter().any(|m| m.contains("ANOTHER boot")));
    assert!(offsets.contains(&20_000) && offsets.contains(&-5_000));
    // the final window is the last 10 minutes of the recording; the recorder's own events are aligned too
    assert_eq!(r.final_window.end_ms, last + 1);
    assert_eq!(r.final_window.start_ms, last - 10 * MIN);
    assert!(
        r.next_boot.as_ref().is_some_and(|n| n.boot_id.as_ref() == Some(&boot('b'))),
        "next boot found: {:?}",
        r.next_boot
    );
    assert!(r.gap_ms.is_some_and(|g| g > 4 * MIN));
    evidence!(
        "previous-boot/alignment",
        "{} journal lines of boot A aligned to the last sample (offsets {:?}), 1 foreign-boot line dropped and counted, next boot B found {} s later",
        events.len(),
        offsets,
        r.gap_ms.unwrap() / 1000
    );
}

#[test]
fn the_ending_is_classified_from_the_journal_content_and_never_from_silence() {
    let home = Home::new();
    let (s1, _) = two_boots(&home);
    let last = T0 + 20 * MIN - 10 * SEC;
    let quiet = vec![jev(last - 5 * SEC, 'a', EventSource::Journal, "an ordinary line")];
    let quiet_r = report(&home, &s1, Some(&StaticJournal::absent().with_boot(boot('a'), quiet.clone())));
    assert_eq!(quiet_r.ending.class, EndingClass::PowerLossOrHardResetSuspected, "{:?}", quiet_r.ending);
    assert!(
        quiet_r.ending.summary.to_lowercase().contains("suspect")
            || quiet_r.caveats.iter().any(|c| c.to_lowercase().contains("power"))
    );

    let mut shut = quiet.clone();
    shut.push(jev(last + 2 * SEC, 'a', EventSource::Service, "Reached target Power-Off."));
    let shut_r = report(&home, &s1, Some(&StaticJournal::absent().with_boot(boot('a'), shut)));
    assert_eq!(shut_r.ending.class, EndingClass::CleanShutdownSeen, "{:?}", shut_r.ending);

    let mut panic = quiet;
    panic.push(jev(last + SEC, 'a', EventSource::Kernel, "Kernel panic - not syncing: Fatal exception"));
    let panic_r = report(&home, &s1, Some(&StaticJournal::absent().with_boot(boot('a'), panic)));
    assert!(matches!(panic_r.ending.class, EndingClass::EvidenceOfCrash { .. }), "{:?}", panic_r.ending);

    // a forged shutdown line from an ordinary process (not PID 1 or the kernel) proves nothing
    let forged = vec![jev(last + 2 * SEC, 'a', EventSource::Journal, "Reached target Power-Off.")];
    let forged_r = report(&home, &s1, Some(&StaticJournal::absent().with_boot(boot('a'), forged)));
    assert_ne!(forged_r.ending.class, EndingClass::CleanShutdownSeen, "{:?}", forged_r.ending);

    // without any journal the report must not claim to know more than it does
    let none_r = report(&home, &s1, None);
    assert!(
        !matches!(none_r.ending.class, EndingClass::CleanShutdownSeen | EndingClass::EvidenceOfCrash { .. }),
        "{:?}",
        none_r.ending
    );
    assert!(
        none_r
            .ending
            .missing
            .iter()
            .chain(&none_r.missing)
            .any(|m| m.contains("cannot be ruled out") || m.contains("not queried")),
        "must say what is unknown: {:?} / {:?}",
        none_r.ending.missing,
        none_r.missing
    );
    evidence!(
        "previous-boot/classification",
        "journal quiet -> power loss suspected; Power-Off from PID 1 -> clean shutdown seen; kernel panic -> evidence of crash; forged shutdown line from a process ignored; no journal -> no claim, limits stated"
    );
}

#[test]
fn a_boot_the_journal_does_not_hold_is_reported_as_exactly_that() {
    let home = Home::new();
    let (s1, _) = two_boots(&home);
    let other_boot = JournalBoot { boot_id: boot('c'), first_ms: T0 + 40 * MIN, last_ms: T0 + 50 * MIN };

    // (1) the journal lists boots, but not this one
    let listed_without = StaticJournal::absent().with_boots(Reading::Value(vec![other_boot.clone()]));
    let r = report(&home, &s1, Some(&listed_without));
    let (reason, detail) = logs_unavailable(&r);
    assert_eq!(reason, LogsUnavailable::BootNotRetained);
    assert!(detail.contains("oldest retained boot"), "the detail says where the journal starts: {detail}");
    assert!(r.missing.iter().any(|m| m.contains("does not retain this boot")), "{:?}", r.missing);

    // (2) the boot is listed, reading it says it is not present (vacuumed between the two calls)
    let vanished = StaticJournal::absent()
        .with_boots(Reading::Value(vec![JournalBoot { boot_id: boot('a'), first_ms: T0, last_ms: SAMPLES_UNTIL }]))
        .with_read_result(boot('a'), Reading::Unavailable(Missing::new(Unavailable::NotPresent)));
    let r2 = report(&home, &s1, Some(&vanished));
    assert_eq!(
        logs_unavailable(&r2).0,
        LogsUnavailable::BootNotRetained,
        "NotPresent while reading means: not retained"
    );

    // (3) no journal at all
    let r3 = report(&home, &s1, Some(&StaticJournal::absent()));
    let (reason3, _) = logs_unavailable(&r3);
    assert_eq!(reason3, LogsUnavailable::JournalAbsent);
    assert!(r3.missing.iter().any(|m| m.contains("journal is absent")), "{:?}", r3.missing);

    // (4) access denied is not confused with absence
    let denied = StaticJournal::absent().with_boots(Reading::Unavailable(Missing::new(Unavailable::PermissionDenied)));
    assert_eq!(logs_unavailable(&report(&home, &s1, Some(&denied))).0, LogsUnavailable::PermissionDenied);

    // (5) a read that fails is an error, not an empty log
    let broken = StaticJournal::absent()
        .with_boots(Reading::Value(vec![JournalBoot { boot_id: boot('a'), first_ms: T0, last_ms: SAMPLES_UNTIL }]))
        .with_read_result(boot('a'), Reading::Unavailable(Missing::new(Unavailable::Error)));
    assert_eq!(logs_unavailable(&report(&home, &s1, Some(&broken))).0, LogsUnavailable::Error);

    // (6) listed and readable but empty is "Available with no events", never "unavailable" and never a pass
    let empty = StaticJournal::absent()
        .with_boots(Reading::Value(vec![JournalBoot { boot_id: boot('a'), first_ms: T0, last_ms: SAMPLES_UNTIL }]))
        .with_read_result(boot('a'), Reading::Value(JournalBatch::default()));
    let r6 = report(&home, &s1, Some(&empty));
    assert!(
        matches!(&r6.previous_boot_logs, PreviousBootLogs::Available { events, .. } if events.is_empty()),
        "{:?}",
        r6.previous_boot_logs
    );

    // (7) not asked
    assert_eq!(logs_unavailable(&report(&home, &s1, None)).0, LogsUnavailable::NotQueried);

    // for every unavailable case the report must not claim a shutdown it did not see
    for r in [&r, &r2, &r3] {
        assert_ne!(r.ending.class, EndingClass::CleanShutdownSeen);
        assert!(r.ending.missing.iter().any(|m| m.contains("cannot be ruled out")), "{:?}", r.ending.missing);
    }
    evidence!(
        "previous-boot/journal-not-retained",
        "boot not listed and boot vanished while reading -> BootNotRetained (with the oldest retained time); absent / denied / failing / not-asked journals each get their own reason; the limits are written into `missing`"
    );
}

#[test]
fn a_torn_tail_is_stated_as_possibly_missing_the_newest_data_in_analysis_and_markdown() {
    let home = Home::new();
    let (s1, _) = two_boots(&home);
    // cut the newest segment in the middle of its last frame, as a power loss would
    let dir = home.store().session_dir(&s1);
    let mut segs: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "hyc"))
        .collect();
    segs.sort();
    let seg = segs.pop().unwrap();
    let len = std::fs::metadata(&seg).unwrap().len();
    std::fs::OpenOptions::new().write(true).open(&seg).unwrap().set_len(len - 5).unwrap();

    let reader = home.store().open_session(&s1).unwrap();
    let torn = reader.recovery().torn_bytes;
    assert!(torn > 0, "the cut must land inside a frame: {:?}", reader.recovery());
    drop(reader);

    let journal =
        StaticJournal::absent().with_boot(boot('a'), vec![jev(T0 + 19 * MIN, 'a', EventSource::Journal, "a line")]);
    let r = report(&home, &s1, Some(&journal));
    assert_eq!(r.missing_samples.torn_tail_bytes, torn);
    assert!(
        r.missing.iter().any(|m| m.contains("last write of the recording is incomplete") && m.contains("killed")),
        "the analysis must say the newest data may be incomplete, and what can cause it: {:?}",
        r.missing
    );
    assert!(r.ending.reasons.iter().any(|m| m.contains("incomplete")), "{:?}", r.ending.reasons);
    let said = format!("{:?} {:?}", r.missing, r.ending.reasons).to_lowercase();
    assert!(!said.contains("machine stopped while it was being written"), "a torn tail does not show that: {said}");
    assert_ne!(r.ending.class, EndingClass::CleanShutdownSeen);

    // the Markdown export of the same store says so too
    let mut req =
        ExportRequest::with_redaction(ExportScope::of(Scope::session(s1.clone())), RedactionPolicy::default());
    req.options.layout = Layout::SingleFile;
    let dest = home.path().join("export");
    let res = export(&home.store(), &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let md: String = res.files.iter().map(|f| std::fs::read_to_string(dest.join(&f.path)).unwrap()).collect();
    let unit = if torn == 1 { "byte" } else { "bytes" };
    assert!(md.contains(&format!("{torn} torn {unit}")), "the export states the torn bytes");
    assert!(md.contains("may be missing"), "the export says data may be missing");
    assert!(
        res.missing.iter().any(|m| m.detail.contains("may be missing") || m.detail.contains("torn")),
        "the export's missing-data list: {:?}",
        res.missing
    );
    evidence!(
        "previous-boot/torn-tail",
        "{torn} torn bytes at the end of boot A: analysis says `last write of the recording is incomplete` with the possible causes and cites it as a reason; Markdown export states the torn bytes and `may be missing` and lists it as missing data"
    );
}

#[test]
fn the_markdown_export_of_the_previous_run_is_explicit_about_the_journal() {
    let home = Home::new();
    let (s1, _) = two_boots(&home);
    let mut req =
        ExportRequest::with_redaction(ExportScope::of(Scope::session(s1.clone())), RedactionPolicy::default());
    req.options.layout = Layout::SingleFile;
    let dest = home.path().join("export");
    let res = export(&home.store(), &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    assert_eq!(res.counts.previous_run_reports, 1, "an unterminated session gets a previous-run section");
    let md: String = res.files.iter().map(|f| std::fs::read_to_string(dest.join(&f.path)).unwrap()).collect();
    let lower = md.to_lowercase();
    assert!(lower.contains("previous run") || lower.contains("previous-run"), "no previous-run section");
    assert!(lower.contains("journal"), "the previous-run section must say what the journal did or did not show");
    assert!(!lower.contains("clean shutdown seen"), "must not claim an orderly shutdown it never saw");
    let line = md.lines().find(|l| l.to_lowercase().contains("journal")).unwrap_or("");
    evidence!(
        "previous-boot/markdown",
        "export of an unterminated session carries a previous-run section; journal wording: {:.140}",
        line
    );
}

/// The analysis layer's own journal path (`StoreJournal`, no injected `StaticJournal`): the events the recorder
/// stored for boot A are read back by boot id, aligned to the last saved sample, and the source says that it is
/// the recording and not the system journal, so it can never be mistaken for proof that nothing happened late.
/// (The daemon's own journal reading cannot be pointed at a hermetic journal from outside the process: its
/// event sources are injectable only through the library API, which `hypsicare-recorder`'s tests cover.)
#[test]
fn the_stores_own_journal_path_aligns_recorded_events_by_boot_id_and_is_not_taken_for_the_system_journal() {
    use hypsicare_analyze::previous_run::StoreJournal;
    let home = Home::new();
    let store = home.store();
    let mut a = Rec::start(&store, 1, T0, 'a', host_named("host-a"));
    a.declare(&[("cpu.total.util", Unit::Percent)]);
    let mut t = T0 + 10 * SEC;
    while t < SAMPLES_UNTIL {
        a.sample(t, &[("cpu.total.util", 30.0)]);
        t += 10 * SEC;
    }
    let last = SAMPLES_UNTIL - 10 * SEC;
    a.event(
        last - 20 * SEC,
        Severity::Warning,
        EventSource::Kernel,
        "recorded kernel line 20 s before the last sample",
        &[],
    );
    a.event(
        last - 3 * SEC,
        Severity::Warning,
        EventSource::Journal,
        "recorded journal line 3 s before the last sample",
        &[],
    );
    a.event(last + 4 * SEC, Severity::Error, EventSource::Kernel, "recorded kernel line after the last sample", &[]);
    let s1 = a.abandon();
    let mut b = Rec::start(&store, 2, SAMPLES_UNTIL + 5 * MIN, 'b', host_named("host-a"));
    b.declare(&[("cpu.total.util", Unit::Percent)]);
    b.event(SAMPLES_UNTIL + 5 * MIN + SEC, Severity::Warning, EventSource::Journal, "a line of boot B", &[]);
    b.finish(EndReason::CleanStop);

    let q = Query::new(&store, Scope::All);
    let journal = StoreJournal::new(q.clone());
    let req = PreviousRunRequest { session: Some(s1.clone()), ..PreviousRunRequest::default() };
    let r = build_previous_run(&q, &req, Some(&journal)).unwrap();
    let PreviousBootLogs::Available { boot_id, events, notes, .. } = &r.previous_boot_logs else {
        panic!("the recording's own events should be available: {:?}", r.previous_boot_logs)
    };
    assert_eq!(boot_id, &boot('a'));
    assert!(events.iter().all(|e| e.event.boot_id.as_ref() == Some(&boot('a'))), "boot B's line must not appear");
    assert!(!events.iter().any(|e| e.event.message.contains("boot B")));
    let msgs: Vec<&str> = events.iter().map(|e| e.event.message.as_str()).collect();
    for want in ["20 s before", "3 s before", "after the last sample"] {
        assert!(msgs.iter().any(|m| m.contains(want)), "{want:?} missing from {msgs:?}");
    }
    for e in events {
        assert_eq!(e.offset_ms, e.event.ts.wall_ms - last, "aligned to the last saved sample");
    }
    assert!(
        notes.iter().any(|n| n.contains("not from the system journal")),
        "the source must say what it is: {notes:?}"
    );
    // it is not the system journal, so it cannot rule out a late orderly shutdown or a kernel error
    assert!(
        !r.ending.reasons.iter().any(|x| x.to_lowercase().contains("journal shows no")),
        "a store-backed source must not count as journal availability: {:?}",
        r.ending
    );
    evidence!(
        "previous-boot/store-journal",
        "the analysis layer's own StoreJournal (no injected journal) returns {} recorded events of boot A aligned to the last sample (offsets {:?}), drops boot B, and states `not from the system journal`; ending class {:?}",
        events.len(),
        events.iter().map(|e| e.offset_ms).collect::<Vec<_>>(),
        r.ending.class
    );
}
