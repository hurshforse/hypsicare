//! The Incident view, headless: demo data, stored recordings analysed by the real analysis layer, the four
//! questions with their evidence chips, the confidence summary, the hand-off of a suggested test to the
//! Stability view, and the Markdown / AI hand-offs. Nothing is started and nothing is written outside a
//! temporary home.
#![allow(clippy::unwrap_used, missing_docs)]

mod view_investigate_support;

use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::state::ExportEntry;
use hypsicare_app::views::IncidentView;
use hypsicare_core::{SessionId, TestKind, TimeRange};
use view_investigate_support::*;

const SIZE: (f32, f32) = (1280.0, 2800.0);
type H = egui_kittest::Harness<'static, Rig<IncidentView>>;

fn demo(setup: impl FnOnce(&mut Rig<IncidentView>)) -> (Home, H) {
    let home = Home::new();
    let mut h = rig(IncidentView::default(), &home, true, SIZE);
    setup(h.state_mut());
    assert!(pump(&mut h, |h| h.query_by_label("Confidence summary").is_some()), "{:?}", texts(&h));
    (home, h)
}

const SETUP_LABEL: &str = "Set up \"Hypsi Bench stress with load/idle transitions\" in Stability";

#[test]
fn renders_the_four_questions_and_the_confidence_summary_in_demo_mode() {
    let (_home, h) = demo(|_| {});
    for t in [
        "Incident",
        "Confidence summary",
        "1. What changed before the failure?",
        "2. Which measurements and events support it?",
        "3. What is missing or inconclusive?",
        "4. Which test narrows it down?",
        "Fault report found",
        "Export Markdown",
        "Share with AI",
        "Verified",
        "Suspected",
        "Uncertain",
        "Near the incident",
        "Routine background",
    ] {
        assert!(has(&h, t), "{t:?} missing in {:?}", texts(&h));
    }
    assert!(has_part(&h, "1 verified · 1 suspected · 2 uncertain"));
    assert!(has_part(&h, "Analysed window "));
}

#[test]
fn what_changed_lists_inventory_services_measurements_and_says_what_is_not_evidence() {
    let (_home, h) = demo(|_| {});
    assert!(has_part(&h, "Kernel version: 6.12.4-demo to 6.12.9-demo"));
    assert!(has_part(&h, "demo-daemon.service went from running to failed"));
    assert!(has_part(&h, "GPU temperature: median 83.5 °C against 70.0 °C"));
    assert!(has_part(&h, "Not used as evidence: clock and power moves alone are not evidence"));
}

#[test]
fn missing_data_is_listed_not_hidden() {
    let (_home, h) = demo(|_| {});
    assert!(has_part(&h, "no earlier boot is visible with the same hardware"));
    assert!(has_part(&h, "fan speed was not readable (unsupported by the driver)"));
    assert!(has_part(&h, "Not used as evidence: GPU clock changes"));
}

#[test]
fn evidence_chips_open_the_source() {
    let (_home, mut h) = demo(|_| {});
    let first_event = h.query_all_by_label("Event 1 (evidence link)").next().expect("an event chip");
    first_event.click();
    steps(&mut h, 2);
    {
        let s = &h.state().state;
        assert_eq!(s.pending_view(), Some(ViewId::Events));
        assert!(matches!(&s.focus, Some(EvidenceTarget::Event(o)) if o.locator == "demo-xid-79"), "{:?}", s.focus);
    }
    let (_home, mut h) = demo(|_| {});
    h.query_all_by_label("GPU temperature graph (evidence link)").next().expect("a metric chip").click();
    steps(&mut h, 2);
    let s = &h.state().state;
    assert_eq!(s.pending_view(), Some(ViewId::Timeline));
    assert!(matches!(&s.focus, Some(EvidenceTarget::Metric { metric, .. }) if metric.as_str() == "gpu.0.temp"));
}

#[test]
fn a_suggested_test_preconfigures_the_stability_view() {
    let (_home, mut h) = demo(|_| {});
    assert!(h.state().state.stability_request.is_none());
    h.get_by_label(SETUP_LABEL).click();
    steps(&mut h, 2);
    assert_eq!(h.state().state.pending_view(), Some(ViewId::Stability));
    let handoff = h.state_mut().state.stability_request.take().expect("the hand-off is waiting");
    assert_eq!(handoff.suggestion_id, "gpu_stress.transitions");
    assert_eq!(handoff.spec.kind, TestKind::GpuStress);
    assert_eq!(handoff.spec.name, "Hypsi Bench stress with load/idle transitions");
    assert!(handoff.rationale.contains("load and idle transitions"));
    assert_eq!(handoff.for_findings.len(), 2);
    assert_eq!(handoff.session, SessionId::new(NOW_MS - 3 * 60 * MIN, 0xD370));
    assert!(h.state().state.stability_request.is_none(), "taking it empties the slot");
    // nothing started on its own
    assert!(has_part(&h, "Starts only after you press Start in Stability."));
}

#[test]
fn export_markdown_and_share_with_ai_collect_the_evidence_and_navigate() {
    for (button, view) in [("Export Markdown", ViewId::Export), ("Share with AI", ViewId::AiAccess)] {
        let (_home, mut h) = demo(|_| {});
        h.get_by_label(button).click();
        steps(&mut h, 2);
        let s = &h.state().state;
        assert_eq!(s.pending_view(), Some(view), "{button}");
        let range = s.export.range.expect("the analysed window travels with the selection");
        assert_eq!(s.time_selection, Some(range));
        assert!(s.export.entries.iter().any(|e| matches!(e, ExportEntry::Session(_))));
        assert!(s.export.entries.iter().any(|e| matches!(e, ExportEntry::Event(o) if o.locator == "demo-xid-79")));
        assert!(
            s.export
                .entries
                .iter()
                .any(|e| matches!(e, ExportEntry::Metric { metric, .. } if metric.as_str() == "gpu.0.temp")),
            "{:?}",
            s.export.entries
        );
        assert!(s.export.filters.iter().any(|f| f.starts_with("incident report:")));
    }
}

#[test]
fn copy_as_markdown_copies_the_report_without_leaving_the_view() {
    let (_home, mut h) = demo(|_| {});
    h.get_by_label("Copy as Markdown").click();
    let mut copied = None;
    for _ in 0..200 {
        steps(&mut h, 1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        copied = h.output().platform_output.commands.iter().find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        });
        if copied.is_some() {
            break;
        }
    }
    let text = copied.expect("the Markdown was copied");
    assert!(text.contains("## Incident report") && text.contains("VerifiedFaultReport"), "{text}");
    assert_eq!(h.state().state.pending_view(), None);
}

#[test]
fn a_recording_without_findings_is_inconclusive_and_says_so() {
    let (_home, mut h) = demo(|_| {});
    h.get_by_role_and_label(Role::ComboBox, "Recording").click();
    steps(&mut h, 3);
    // the live recording
    let label = format!("{} UTC · recording now", hypsicare_app::units::format_utc_datetime(NOW_MS - 5_025_000));
    h.get_by_label(&label).click();
    assert!(pump(&mut h, |h| h.query_by_label("Inconclusive").is_some()), "{:?}", texts(&h));
    assert!(has(&h, "No event or measurement in this window stands out as evidence."));
    assert!(has(&h, "No targeted test is suggested for what was found."));
    assert!(has_part(&h, "The session is still being recorded"));
}

#[test]
fn the_selection_from_the_timeline_is_what_is_analysed() {
    let (_home, h) = demo(|r| {
        let live = SessionId::new(NOW_MS - 5_025_000, 0xFACE);
        r.state.selected_session = Some(live);
        r.state.time_selection = Some(TimeRange::new(NOW_MS - 30 * MIN, NOW_MS - 20 * MIN));
    });
    let caption = texts(&h).into_iter().find(|t| t.starts_with("Analysed window ")).unwrap();
    assert!(caption.contains("around"), "{caption}");
    assert!(has(&h, "Use the last saved data instead"));
}

#[test]
fn a_range_that_belongs_to_no_recording_is_said_to_be_unused() {
    let (_home, h) = demo(|r| {
        r.state.selected_session = None;
        r.state.time_selection = Some(TimeRange::new(NOW_MS - 30 * MIN, NOW_MS - 20 * MIN));
    });
    assert!(has_part(&h, "was not taken from the recording shown here"), "{:?}", texts(&h));
    assert!(!has(&h, "Use the last saved data instead"));
}

// ---- stored recordings, read by the real analysis layer ----

fn stored() -> (Home, H) {
    let home = Home::new();
    let store = home.store();
    finished_session(&store, 1);
    unterminated_session(&store, 2, T0 + 2 * 60 * MIN);
    let mut h = rig(IncidentView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Confidence summary").is_some()), "{:?}", texts(&h));
    (home, h)
}

#[test]
fn a_stored_recording_gets_a_real_report_with_the_gpu_fault_as_verified_evidence() {
    let (_home, h) = stored();
    assert!(has(&h, "Fault report found"), "{:?}", texts(&h));
    assert!(has_part(&h, "fallen off the bus"));
    assert!(has(&h, "Verified"));
    assert!(h.query_all_by_label("Event 1 (evidence link)").next().is_some());
    // the real analysis names a targeted test and nothing starts without the user
    let setups: Vec<_> = h
        .query_all_by_role(Role::Button)
        .filter(|n| n.accesskit_node().label().is_some_and(|l| l.ends_with("in Stability")))
        .collect();
    assert!(!setups.is_empty(), "a suggested test is offered");
    assert!(has_part(&h, "Starts only after you press Start in Stability."));
}

#[test]
fn a_stored_suggestion_travels_to_stability_with_its_spec() {
    let (_home, mut h) = stored();
    let btn = h
        .query_all_by_role(Role::Button)
        .find(|n| n.accesskit_node().label().is_some_and(|l| l.ends_with("in Stability")))
        .expect("a button");
    btn.click();
    steps(&mut h, 2);
    let handoff = h.state_mut().state.stability_request.take().expect("hand-off");
    assert!(!handoff.suggestion_id.is_empty());
    assert!(!handoff.rationale.is_empty());
    assert_eq!(handoff.session, sid(2));
    assert_eq!(h.state().state.pending_view(), Some(ViewId::Stability));
}

#[test]
fn an_empty_store_says_there_is_nothing_to_analyse() {
    let home = Home::new();
    let mut h = rig(IncidentView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("No recordings are stored yet").is_some()), "{:?}", texts(&h));
    assert!(!has(&h, "Confidence summary"));
}

#[test]
fn a_broken_store_is_an_error_with_a_retry() {
    let home = Home::new();
    let sessions = home.store().sessions_dir().to_path_buf();
    std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
    std::fs::write(&sessions, b"a file where a directory should be").unwrap();
    let mut h = rig(IncidentView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Stored recordings could not be listed.").is_some()), "{:?}", texts(&h));
    assert!(h.query_by_label("Try again").is_some());
}

#[test]
fn hostile_log_text_never_breaks_the_report() {
    let home = Home::new();
    let store = home.store();
    let mut r = Rec::start(&store, 2, T0, 'b');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.run(T0, T0 + 10 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 10.0)]);
    r.kernel(
        T0 + 9 * MIN,
        hypsicare_core::Severity::Error,
        "NVRM: Xid (PCI:\u{202e}0000:01:00): 79, \u{0}\u{1b}[31m \u{1f600} GPU has fallen off the bus.",
        &[hypsicare_core::EventTag::GpuReset],
    );
    r.abandon();
    let mut h = rig_with(IncidentView::default(), &home, false, SIZE, true);
    assert!(pump(&mut h, |h| h.query_by_label("Confidence summary").is_some()), "{:?}", texts(&h));
    for t in texts(&h) {
        assert!(!t.chars().any(|c| c.is_control() && c != '\n'), "control characters reached the screen: {t:?}");
    }
}

#[test]
fn the_report_says_why_it_chose_the_recording_and_fits_a_narrow_window() {
    let home = Home::new();
    let mut h = rig(IncidentView::default(), &home, true, (460.0, 3600.0));
    assert!(pump(&mut h, |h| h.query_by_label("Confidence summary").is_some()), "{:?}", texts(&h));
    steps(&mut h, 4);
    assert!(has_part(&h, "Nothing is selected"), "{:?}", texts(&h));
    assert!(h.query_by_label("Choose a time in the Timeline").is_some());
    assert_fits(&h, 460.0);
}

#[test]
fn the_old_report_is_not_shown_under_the_words_of_a_new_request() {
    for unreadable in [false, true] {
        let home = Home::new();
        let id = seven_warnings(&home.store());
        let mut h = rig(IncidentView::default(), &home, false, (1000.0, 1600.0));
        assert!(pump(&mut h, |h| h.query_by_label("Confidence summary").is_some()));
        if unreadable {
            wipe(home.dir.path());
        }
        h.state_mut().state.selected_session = Some(id);
        h.state_mut().state.time_selection = Some(TimeRange::new(T0 + 2 * MIN, T0 + 4 * MIN));
        h.step();
        assert!(!has_part(&h, "outside this recording's newest boot"), "{:?}", texts(&h));
        if unreadable {
            assert!(pump(&mut h, |h| h.query_by_label("Try again").is_some()), "{:?}", texts(&h));
            assert!(!has(&h, "Confidence summary"), "the old report is gone");
        } else {
            assert!(pump(&mut h, |h| h.query_by_label("Confidence summary").is_some()));
        }
        assert!(!has_part(&h, "outside this recording's newest boot"), "{:?}", texts(&h));
    }
}
