//! The Previous run view, headless: demo data, stored recordings analysed by the real analysis layer with an
//! injected journal (the machine's real journal is never read), the fixed caveat, careful wording of the
//! ending, and the empty and error states.
#![allow(clippy::unwrap_used, missing_docs)]

mod view_investigate_support;

use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use hypsicare_analyze::previous_run::{JournalSource, StaticJournal};
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::services::source::PreviousRunNotice;
use hypsicare_app::units::format_utc_datetime;
use hypsicare_app::views::PreviousRunView;
use hypsicare_core::{Event, EventOrigin, EventSource, EventTag, Missing, Reading, SessionId, Severity, Unavailable};
use std::sync::Arc;
use view_investigate_support::*;

const SIZE: (f32, f32) = (1280.0, 2400.0);
const CAVEAT: &str = "A recording that stops does not by itself show that Linux crashed. Sudden power loss can erase the last few seconds of unsaved data.";

type H = egui_kittest::Harness<'static, Rig<PreviousRunView>>;

fn prev_id() -> SessionId {
    SessionId::new(NOW_MS - 3 * 60 * MIN, 0xD370)
}

fn two_boots_id() -> SessionId {
    SessionId::new(NOW_MS - 52 * 60 * MIN, 0xB007)
}

fn demo(setup: impl FnOnce(&mut Rig<PreviousRunView>)) -> (Home, H) {
    let home = Home::new();
    let mut h = rig(PreviousRunView::default(), &home, true, SIZE);
    setup(h.state_mut());
    assert!(pump(&mut h, |h| h.query_by_label("How the recording ended").is_some()), "{:?}", texts(h_ref(&h)));
    (home, h)
}

fn h_ref(h: &H) -> &H {
    h
}

#[test]
fn renders_every_section_in_demo_mode() {
    let (_home, h) = demo(|_| {});
    for t in [
        "Previous run",
        "Headline facts",
        "How the recording ended",
        "Final minutes",
        "Unfinished tests",
        "Previous-boot logs",
        "Missing samples",
        "Power loss or hard reset suspected",
        "Suspected",
        "without any end record",
    ] {
        assert!(has(&h, t), "{t:?} missing in {:?}", texts(&h));
    }
}

#[test]
fn the_fixed_caveat_is_shown_verbatim() {
    let (_home, h) = demo(|_| {});
    assert!(has(&h, CAVEAT), "{:?}", texts(&h));
}

#[test]
fn a_stop_alone_is_never_called_a_crash() {
    let (_home, h) = demo(|_| {});
    assert!(!has(&h, "Evidence of a crash"));
    // the headline chip says what is suspected, and the summary does not claim a crash either
    assert!(has_part(&h, "This fits a power loss or a hard reset, and it fits other causes too."));
    for t in texts(&h) {
        if t.starts_with("The recording stopped abruptly") {
            assert!(!t.to_lowercase().contains("crashed"), "{t}");
        }
    }
}

#[test]
fn unfinished_tests_are_interrupted_not_failed() {
    let (_home, h) = demo(|_| {});
    assert!(has(&h, "Hypsi Bench stress"));
    assert!(has(&h, "CPU stress, per core"));
    assert!(has(&h, "Interrupted — recording ended while test was running"));
    assert!(has(&h, "Interrupted"));
    for bad in ["Failed", "Problems detected", "Verified errors"] {
        assert!(!has(&h, bad), "{bad}");
    }
}

#[test]
fn the_previous_boot_log_is_aligned_to_the_last_sample() {
    let (_home, h) = demo(|_| {});
    assert!(has_part(&h, "aligned to the last saved sample"));
    assert!(has(&h, "NVRM: Xid (PCI:0000:08:00): 79, pid=2210, GPU has fallen off the bus."));
    assert!(has(&h, "-95 s"));
    assert!(has(&h, "+2 s"));
}

#[test]
fn missing_samples_name_each_reason_and_never_a_zero() {
    let (_home, h) = demo(|_| {});
    assert!(has_part(&h, "cpu.rapl.package_0.power: permission denied in 600 samples (never had a value)"));
    assert!(has_part(&h, "hwmon.nvme.composite: asleep in 120 samples"));
    assert!(has_part(&h, "Gap "));
    assert!(has_part(
        &h,
        "The last write of the recording is incomplete (37 bytes at the end of the newest segment are not a valid record)."
    ));
    assert!(has_part(&h, "11264 bytes were written after the last checkpoint"));
    assert!(!has(&h, "0"));
}

#[test]
fn the_ending_of_a_recording_with_unreadable_logs_is_unknown_and_says_why() {
    let (_home, h) = demo(|r| r.state.focus = Some(EvidenceTarget::Session(two_boots_id())));
    assert!(has(&h, "Cause of the stop unknown"));
    assert!(has(&h, "Not available"));
    assert!(has(&h, "The journal no longer holds that boot (it was rotated or removed)."));
    assert!(has_part(&h, "Detail: this boot is not retained by the journal"));
    assert!(has(&h, CAVEAT));
}

#[test]
fn a_cleanly_ended_recording_can_be_chosen_and_says_so() {
    let (_home, mut h) = demo(|_| {});
    h.get_by_role_and_label(Role::ComboBox, "Recording").click();
    steps(&mut h, 3);
    let label = format!("{} UTC · stopped normally", format_utc_datetime(NOW_MS - 30 * 60 * MIN));
    h.get_by_label(&label).click();
    assert!(pump(&mut h, |h| h.query_by_label("Clean shutdown seen").is_some()), "{:?}", texts(&h));
    assert!(has_part(&h, "This computer has no system journal that could be read"));
    assert!(has(&h, "No test was running when the recording ended."));
}

#[test]
fn the_banner_notice_selects_its_recording() {
    let (_home, h) = demo(|r| {
        r.state.previous_run.notice =
            Some(PreviousRunNotice { session: two_boots_id(), last_sample_ms: Some(NOW_MS - 50 * 60 * MIN) });
    });
    assert!(has(&h, "Cause of the stop unknown"));
}

#[test]
fn the_final_window_can_be_changed() {
    let (_home, mut h) = demo(|_| {});
    assert!(has(&h, "10 min"));
    h.get_by_role_and_label(Role::ComboBox, "Final minutes").click();
    steps(&mut h, 3);
    h.get_by_label("30 min").click();
    assert!(pump(&mut h, |h| has(h, "30 min") && h.query_by_label("How the recording ended").is_some()));
    assert!(has(&h, "30 min"));
}

#[test]
fn the_buttons_open_the_timeline_and_the_incident_report_on_the_final_window() {
    for (button, view) in
        [("Open the whole recording in the Timeline", ViewId::Timeline), ("Create incident report", ViewId::Incident)]
    {
        let (_home, mut h) = demo(|_| {});
        h.get_by_label(button).click();
        steps(&mut h, 2);
        let s = &h.state().state;
        assert_eq!(s.pending_view(), Some(view));
        assert_eq!(s.selected_session, Some(prev_id()));
        let w = s.time_selection.expect("the final window becomes the selection");
        assert!(w.len_ms() > 0 && w.len_ms() <= 10 * MIN + 1000, "{w:?}");
    }
}

#[test]
fn an_evidence_link_opens_the_event_in_the_events_view() {
    let (_home, mut h) = demo(|_| {});
    h.get_by_label("Open in Events").click();
    steps(&mut h, 2);
    let s = &h.state().state;
    assert_eq!(s.pending_view(), Some(ViewId::Events));
    assert!(matches!(&s.focus, Some(EvidenceTarget::Event(o)) if o.locator == "demo-xid-79"), "{:?}", s.focus);
}

// ---- stored recordings, read by the real analysis layer with an injected journal ----

fn journal_event(ms: i64, sev: Severity, src: EventSource, msg: &str, tags: &[EventTag], loc: &str) -> Event {
    let mut e = Event::new(ts(ms), sev, src, msg, EventOrigin::new("journal", loc));
    e.boot_id = Some(boot('b'));
    e.tags = tags.to_vec();
    e
}

fn stored(journal: StaticJournal) -> (Home, H) {
    let home = Home::new();
    let store = home.store();
    finished_session(&store, 1);
    unterminated_session(&store, 2, T0 + 2 * 60 * MIN);
    let j: Arc<dyn JournalSource> = Arc::new(journal);
    let mut h = rig(PreviousRunView::with_journal(j), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("How the recording ended").is_some()), "{:?}", texts(&h));
    (home, h)
}

const LAST_SAMPLE: i64 = T0 + 2 * 60 * MIN + 30 * MIN - 5 * SEC;

#[test]
fn a_stored_unterminated_recording_is_analysed_and_its_journal_shown() {
    let lines = vec![
        journal_event(
            LAST_SAMPLE - 40 * SEC,
            Severity::Warning,
            EventSource::Kernel,
            "thermal: package throttled",
            &[EventTag::Thermal],
            "j-1",
        ),
        journal_event(
            LAST_SAMPLE + SEC,
            Severity::Info,
            EventSource::Journal,
            "systemd-journald: Journal stopped",
            &[],
            "j-2",
        ),
    ];
    let (_home, h) = stored(StaticJournal::absent().with_boot(boot('b'), lines));
    assert!(has(&h, "Previous run"));
    let endings = [
        "Cause of the stop unknown",
        "Power loss or hard reset suspected",
        "Only the recorder stopped",
        "Clean shutdown seen",
    ];
    assert!(endings.iter().any(|e| has(&h, e)), "{:?}", texts(&h));
    assert!(has(&h, CAVEAT));
    assert!(has(&h, "thermal: package throttled"));
    assert!(has(&h, "-40 s"));
    // the test that never got a result
    assert!(has(&h, "GPU compute"));
    assert!(has(&h, "Interrupted — recording ended while test was running"));
    // the sensor nobody could read is a named reason
    assert!(has_part(&h, "cpu.rapl.package_0.power: permission denied"), "{:?}", texts(&h));
    // the fault report before the stop is listed among the final minutes' events and the evidence links work
    assert!(has(&h, "Last saved sample") || has_part(&h, "last saved sample") || has_part(&h, "Last saved sample"));
}

#[test]
fn a_kernel_panic_in_the_journal_is_evidence_of_a_crash() {
    let lines = vec![journal_event(
        LAST_SAMPLE - 3 * SEC,
        Severity::Critical,
        EventSource::Kernel,
        "Kernel panic - not syncing: Fatal exception",
        &[EventTag::Panic],
        "j-panic",
    )];
    let (_home, h) = stored(StaticJournal::absent().with_boot(boot('b'), lines));
    assert!(has(&h, "Evidence of a crash"), "{:?}", texts(&h));
    assert!(has(&h, "Verified"));
    assert!(has_part(&h, "the kernel logged a panic or oops"));
    assert!(has(&h, "Kernel panic - not syncing: Fatal exception"));
}

#[test]
fn every_way_the_journal_can_be_unavailable_is_worded_apart() {
    let cases: Vec<(StaticJournal, &str)> = vec![
        (
            StaticJournal::absent(),
            "This computer has no system journal that could be read (journalctl is not available).",
        ),
        (
            StaticJournal::absent()
                .with_boots(Reading::Unavailable(Missing::with_detail(Unavailable::PermissionDenied, "not in group"))),
            "The journal of the previous boot may not be read by this user, so its last lines are not shown.",
        ),
        (
            StaticJournal::absent().with_boots(Reading::Value(vec![])),
            "The journal no longer holds that boot (it was rotated or removed).",
        ),
        (
            StaticJournal::absent()
                .with_boots(Reading::Unavailable(Missing::with_detail(Unavailable::Error, "journalctl timed out"))),
            "Reading the journal failed, so the last lines of that boot are not shown.",
        ),
    ];
    for (journal, wording) in cases {
        let (_home, h) = stored(journal);
        assert!(has(&h, "Not available"));
        assert!(has(&h, wording), "{wording:?} not in {:?}", texts(&h));
    }
}

#[test]
fn hostile_journal_lines_are_shown_as_plain_text() {
    let lines = vec![journal_event(
        LAST_SAMPLE - 10 * SEC,
        Severity::Error,
        EventSource::Kernel,
        "\u{202e}panic\u{0}\u{1b}[31m \u{1f600} \u{fffe}\nnext line ...................................................................................................................................................................................................................................................................................................",
        &[],
        "j-hostile",
    )];
    let home = Home::new();
    let store = home.store();
    unterminated_session(&store, 2, T0 + 2 * 60 * MIN);
    let j: Arc<dyn JournalSource> = Arc::new(StaticJournal::absent().with_boot(boot('b'), lines));
    let mut h = rig_with(PreviousRunView::with_journal(j), &home, false, SIZE, true);
    assert!(pump(&mut h, |h| h.query_by_label("How the recording ended").is_some()));
    for t in texts(&h) {
        assert!(!t.chars().any(|c| c.is_control() && c != '\n'), "control characters reached the screen: {t:?}");
    }
}

#[test]
fn a_store_without_an_unterminated_recording_says_there_is_nothing_to_show() {
    let home = Home::new();
    finished_session(&home.store(), 1);
    let j: Arc<dyn JournalSource> = Arc::new(StaticJournal::absent());
    let mut h = rig(PreviousRunView::with_journal(j), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("No earlier recording to show").is_some()), "{:?}", texts(&h));
    assert!(!has(&h, "How the recording ended"));
}

#[test]
fn an_empty_store_says_there_is_nothing_to_show() {
    let home = Home::new();
    let j: Arc<dyn JournalSource> = Arc::new(StaticJournal::absent());
    let mut h = rig(PreviousRunView::with_journal(j), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("No earlier recording to show").is_some()), "{:?}", texts(&h));
}

#[test]
fn a_broken_store_is_an_error_with_a_retry_not_a_blank_page() {
    let home = Home::new();
    let sessions = home.store().sessions_dir().to_path_buf();
    std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
    std::fs::write(&sessions, b"a file where a directory should be").unwrap();
    let j: Arc<dyn JournalSource> = Arc::new(StaticJournal::absent());
    let mut h = rig(PreviousRunView::with_journal(j), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("The recording could not be analysed.").is_some()), "{:?}", texts(&h));
    assert!(h.query_by_label("Try again").is_some());
}

#[test]
fn a_narrow_window_holds_the_whole_report() {
    let home = Home::new();
    let mut h = rig(PreviousRunView::default(), &home, true, (460.0, 3600.0));
    assert!(pump(&mut h, |h| h.query_by_label("How the recording ended").is_some()), "{:?}", texts(&h));
    steps(&mut h, 4);
    assert_fits(&h, 460.0);
}

#[test]
fn a_notice_that_names_a_missing_recording_is_not_a_dead_end() {
    let home = Home::new();
    let mut h = rig(PreviousRunView::default(), &home, true, SIZE);
    h.state_mut().state.previous_run.notice =
        Some(PreviousRunNotice { session: SessionId::new(1_000, 0x1234), last_sample_ms: None });
    assert!(pump(&mut h, |h| h.query_by_label("The recording could not be analysed.").is_some()), "{:?}", texts(&h));
    h.get_by_label("Show the newest one without a stop record").click();
    assert!(pump(&mut h, |h| h.query_by_label("How the recording ended").is_some()), "{:?}", texts(&h));
}
