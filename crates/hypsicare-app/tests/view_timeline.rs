//! The Timeline view, headless: demo data, stored recordings written with the real store writer and read by
//! the real analysis layer, brush / zoom / pick gestures, the hand-offs of a selection, and the empty and
//! error states. No window, no display server, nothing outside a temporary home.
#![allow(clippy::unwrap_used, missing_docs)]

mod view_investigate_support;

use egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::state::ExportEntry;
use hypsicare_app::units::format_utc_datetime;
use hypsicare_app::views::TimelineView;
use hypsicare_core::{MetricId, SessionId, TimeRange};
use view_investigate_support::*;

const SIZE: (f32, f32) = (1280.0, 1500.0);

fn lanes_rect(h: &egui_kittest::Harness<'static, Rig<TimelineView>>) -> egui::Rect {
    h.get_by_label("Timeline lanes").rect()
}

fn demo_harness() -> (Home, egui_kittest::Harness<'static, Rig<TimelineView>>) {
    let home = Home::new();
    let mut h = rig(TimelineView::default(), &home, true, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()), "the lanes did not load");
    (home, h)
}

/// Brushes from `a` to `b` pixels right of the plot's left edge.
fn brush(h: &mut egui_kittest::Harness<'static, Rig<TimelineView>>, a: f32, b: f32) {
    let r = lanes_rect(h);
    let x0 = r.left() + 118.0 + 54.0;
    let y = r.top() + 40.0;
    h.hover_at(egui::pos2(x0 + a, y));
    h.step();
    h.drag_at(egui::pos2(x0 + a, y));
    h.step();
    h.hover_at(egui::pos2(x0 + b, y));
    h.step();
    h.step();
    h.drop_at(egui::pos2(x0 + b, y));
    steps(h, 3);
}

#[test]
fn renders_in_demo_mode_with_every_data_state() {
    let (_home, h) = demo_harness();
    let t = texts(&h);
    assert!(t.iter().any(|x| x == "Timeline"));
    assert!(t.iter().any(|x| x.contains("recording now")), "the live session is the default: {t:?}");
    assert!(t.iter().any(|x| x == "Metrics (5)"));
    assert!(t.iter().any(|x| x == "Warning and worse"));
    // the metric the user may not read and the one the driver does not expose are named, not zeroed
    assert!(t.iter().any(|x| x == "needs permission"), "{t:?}");
    assert!(t.iter().any(|x| x == "unsupported"), "{t:?}");
    for bad in ["0", "0 W", "0 RPM", "0 rpm", "0 %"] {
        assert!(!t.iter().any(|x| x == bad), "an unavailable reading was drawn as {bad:?}");
    }
    assert!(t.iter().any(|x| x == "No range selected. Drag across the lanes to select one."));
}

#[test]
fn zoom_pan_and_fit_change_the_shared_window() {
    let (_home, mut h) = demo_harness();
    let showing = |h: &egui_kittest::Harness<'static, Rig<TimelineView>>| {
        texts(h).into_iter().find(|t| t.starts_with("Showing ")).expect("window caption")
    };
    let whole = showing(&h);
    h.get_by_label("Zoom in").click();
    steps(&mut h, 3);
    let zoomed = showing(&h);
    assert_ne!(zoomed, whole);
    h.get_by_label("Earlier").click();
    steps(&mut h, 3);
    assert_ne!(showing(&h), zoomed, "panning moves the window");
    h.get_by_label("Fit").click();
    steps(&mut h, 6);
    assert_eq!(showing(&h), whole, "fit shows the whole recording again");
}

#[test]
fn brushing_enables_the_three_actions_and_sets_the_selection() {
    let (_home, mut h) = demo_harness();
    assert!(h.query_by_label("Export selection").is_none());
    brush(&mut h, 80.0, 360.0);
    let sel = h.state().state.time_selection.expect("a range was selected");
    assert!(sel.len_ms() > 60_000, "{sel:?}");
    for b in ["Export selection", "Share selection", "Create incident report", "Zoom to selection", "Clear selection"] {
        assert!(h.query_by_label(b).is_some(), "{b} is available once a range is selected");
    }
    h.get_by_label("Clear selection").click();
    steps(&mut h, 3);
    assert!(h.state().state.time_selection.is_none());
    assert!(h.query_by_label("Export selection").is_none());
}

#[test]
fn a_selection_goes_to_export_share_and_incident() {
    for (button, view) in [
        ("Export selection", ViewId::Export),
        ("Share selection", ViewId::AiAccess),
        ("Create incident report", ViewId::Incident),
    ] {
        let (_home, mut h) = demo_harness();
        brush(&mut h, 100.0, 400.0);
        let sel = h.state().state.time_selection.unwrap();
        h.get_by_label(button).click();
        steps(&mut h, 2);
        let s = &h.state().state;
        assert_eq!(s.pending_view(), Some(view), "{button}");
        assert_eq!(s.time_selection, Some(sel));
        assert!(s.selected_session.is_some());
        if view != ViewId::Incident {
            assert_eq!(s.export.range, Some(sel));
            assert!(s.export.entries.iter().any(|e| matches!(e, ExportEntry::Session(_))));
            assert!(
                s.export.entries.iter().any(|e| matches!(e, ExportEntry::Metric { metric, range } if metric.as_str() == "cpu.total.util" && *range == sel)),
                "the graphed metrics travel with the range: {:?}",
                s.export.entries
            );
        }
    }
}

#[test]
fn the_session_picker_shows_a_stored_session_the_same_way() {
    let (_home, mut h) = demo_harness();
    let prev = SessionId::new(NOW_MS - 3 * 60 * MIN, 0xD370);
    let label = format!("{} UTC · ended without a stop record", format_utc_datetime(NOW_MS - 3 * 60 * MIN));
    h.get_by_role_and_label(Role::ComboBox, "Recording").click();
    steps(&mut h, 3);
    h.get_by_label(&label).click();
    assert!(pump(&mut h, |h| h
        .query_by_label("Missing: the final write was cut short: 37 bytes of the newest segment were not valid")
        .is_some()));
    assert_eq!(h.state().state.selected_session, Some(prev));
    assert!(h.query_by_label("Timeline lanes").is_some());
    assert!(h.query_by_label("Zoom in").is_some(), "the same controls work on a stored session");
}

#[test]
fn the_metric_picker_adds_and_removes_graphs() {
    let (_home, mut h) = demo_harness();
    h.get_by_label("Metrics (5)").click();
    steps(&mut h, 3);
    h.get_by_label("GPU temperature · gpu.0.temp").click();
    steps(&mut h, 3);
    assert!(has(&h, "Metrics (4)"));
    h.get_by_label("Memory used · mem.used").click();
    steps(&mut h, 3);
    assert!(has(&h, "Metrics (5)"), "a second pick works without reopening the menu");
}

#[test]
fn the_severity_floor_can_be_changed() {
    let (_home, mut h) = demo_harness();
    h.get_by_role_and_label(Role::ComboBox, "Events").click();
    steps(&mut h, 3);
    h.get_by_label("Error and worse").click();
    steps(&mut h, 6);
    assert!(has(&h, "Error and worse"));
}

#[test]
fn a_metric_evidence_link_zooms_to_the_window_and_adds_the_metric() {
    let home = Home::new();
    let mut h = rig(TimelineView::default(), &home, true, SIZE);
    let range = TimeRange::new(NOW_MS - 40 * MIN, NOW_MS - 30 * MIN);
    h.state_mut().state.focus = Some(EvidenceTarget::Metric { metric: MetricId::new("gpu.0.vram.used"), range });
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
    steps(&mut h, 6);
    assert!(h.state().state.focus.is_none(), "the view consumes the focus");
    assert!(has(&h, "Metrics (6)"), "the linked metric joins the graphs");
    assert_eq!(h.state().state.time_selection, Some(range));
}

#[test]
fn a_metric_the_session_does_not_have_is_not_present_never_zero() {
    let home = Home::new();
    let mut h = rig(TimelineView::default(), &home, true, SIZE);
    let range = TimeRange::new(NOW_MS - 40 * MIN, NOW_MS - 30 * MIN);
    h.state_mut().state.focus = Some(EvidenceTarget::Metric { metric: MetricId::new("mem.swap.used"), range });
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
    steps(&mut h, 6);
    assert!(has(&h, "not present"), "{:?}", texts(&h));
    assert!(has_part(&h, "not recorded in this session"));
}

// ---- stored recordings, read by the real analysis layer ----

#[test]
fn an_empty_store_shows_the_empty_state() {
    let home = Home::new();
    let mut h = rig(TimelineView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("No recordings are stored yet").is_some()));
    assert!(h.query_by_label("Timeline lanes").is_none());
}

#[test]
fn a_broken_store_shows_an_error_and_a_retry() {
    let home = Home::new();
    let sessions = home.store().sessions_dir().to_path_buf();
    std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
    std::fs::write(&sessions, b"this is a file, not a directory").unwrap();
    let mut h = rig(TimelineView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Stored recordings could not be listed.").is_some()), "{:?}", texts(&h));
    assert!(h.query_by_label("Try again").is_some());
    assert!(h.query_by_label("Timeline lanes").is_none());
}

#[test]
fn stored_recordings_are_listed_and_drawn_from_the_real_analysis() {
    let home = Home::new();
    let store = home.store();
    let finished = finished_session(&store, 1);
    let unterminated = unterminated_session(&store, 2, T0 + 2 * 60 * MIN);
    let mut h = rig(TimelineView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()), "{:?}", texts(&h));
    // the newest recording is shown first; it ended without a stop record
    assert!(has_part(&h, "ended without a stop record"), "{:?}", texts(&h));
    assert_eq!(h.state().state.selected_session, Some(unterminated.clone()));
    // the sensor nobody could read is named
    assert!(has(&h, "needs permission"), "{:?}", texts(&h));
    // switch to the finished one
    h.get_by_role_and_label(Role::ComboBox, "Recording").click();
    steps(&mut h, 3);
    let label = format!("{} UTC · stopped normally", format_utc_datetime(T0));
    h.get_by_label(&label).click();
    assert!(pump(&mut h, |h| h.state().state.selected_session == Some(finished.clone())));
    steps(&mut h, 10);
    assert!(h.query_by_label("Timeline lanes").is_some());
    // the recording gap of the finished session is not drawn as a value
    assert!(!has(&h, "0"));
    // a brush on a stored session works like on the live one
    brush(&mut h, 60.0, 300.0);
    assert!(h.state().state.time_selection.is_some());
    assert!(h.query_by_label("Create incident report").is_some());
}

#[test]
fn hostile_log_text_never_breaks_the_view() {
    let home = Home::new();
    let store = home.store();
    let mut r = Rec::start(&store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.event(
        T0 + 5 * MIN,
        hypsicare_core::Severity::Error,
        hypsicare_core::EventSource::Journal,
        "\u{202e}evil\u{0}\u{1b}[31m red \u{1f600} \u{fffe}\n second line and then a very long tail ................................................................................................................................................................................................",
        &[],
    );
    r.run(T0, T0 + 10 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 10.0)]);
    r.abandon();
    let mut h = rig_with(TimelineView::default(), &home, false, SIZE, true);
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
    let rect = lanes_rect(&h);
    // scan the rows for the single tick; the click picks it and the detail card appears
    let x0 = rect.left() + 118.0 + 54.0;
    let x1 = rect.right() - 4.0;
    let x = x0 + (x1 - x0) * 0.5; // the tick is at the middle of the ten recorded minutes
    let mut y = rect.top() + 24.0;
    let mut found = false;
    while y < rect.top() + 160.0 && !found {
        click_at(&mut h, egui::pos2(x, y));
        found = h.query_by_label("Close").is_some();
        y += 4.0;
    }
    assert!(found, "the event tick could not be picked: {:?} rect {rect:?}", texts(&h));
    for t in texts(&h) {
        assert!(!t.chars().any(|c| c.is_control() && c != '\n'), "control characters reached the screen: {t:?}");
    }
}

#[test]
fn the_view_never_asks_for_the_real_machine() {
    // The store-backed provider reads only files under the temporary home; the demo provider needs no files.
    let home = Home::new();
    let mut h = rig(TimelineView::default(), &home, true, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
    assert!(
        !home.paths.data_dir().join("sessions").exists()
            || std::fs::read_dir(home.paths.data_dir().join("sessions")).unwrap().next().is_none()
    );
}

/// The narrow layout: lane names above the lanes, so the plot starts after the value labels only.
#[test]
fn a_narrow_window_keeps_the_lanes_usable() {
    let home = Home::new();
    let mut h = rig(TimelineView::default(), &home, true, (460.0, 1600.0));
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
    steps(&mut h, 4);
    let r = lanes_rect(&h);
    assert!(r.width() - 58.0 > 300.0, "the plot has most of the width: {r:?}");
    assert_fits(&h, 460.0);
    let x0 = r.left() + 54.0;
    let y = r.top() + 50.0;
    h.hover_at(egui::pos2(x0 + 40.0, y));
    h.step();
    h.drag_at(egui::pos2(x0 + 40.0, y));
    h.step();
    h.hover_at(egui::pos2(x0 + 200.0, y));
    steps(&mut h, 2);
    h.drop_at(egui::pos2(x0 + 200.0, y));
    steps(&mut h, 4);
    assert!(h.state().state.time_selection.is_some(), "a range can be brushed");
    assert!(h.query_by_label("Create incident report").is_some());
    assert_fits(&h, 460.0);
}

#[test]
fn a_picked_item_with_a_long_text_keeps_close_in_reach_on_a_narrow_window() {
    let home = Home::new();
    let store = home.store();
    let mut r = Rec::start(&store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    let long = "a very long description of what went wrong ".repeat(7);
    r.event(T0 + 5 * MIN, hypsicare_core::Severity::Error, hypsicare_core::EventSource::Journal, &long, &[]);
    r.run(T0, T0 + 10 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 10.0)]);
    r.abandon();
    let mut h = rig(TimelineView::default(), &home, false, (460.0, 1600.0));
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
    steps(&mut h, 4);
    let rect = lanes_rect(&h);
    let x = rect.left() + 54.0 + (rect.width() - 58.0) * 0.5;
    let mut y = rect.top() + 24.0;
    while h.query_by_label("Close").is_none() && y < rect.top() + 200.0 {
        click_at(&mut h, egui::pos2(x, y));
        y += 4.0;
    }
    steps(&mut h, 4);
    let close = h.get_by_label("Close").rect();
    assert!(close.right() <= 460.0, "{close:?}");
    assert_fits(&h, 460.0);
}

/// Writes images of the Timeline with a brushed selection and a picked test, in both themes, to
/// `target/ui-shots`. Needs the software renderer, so it only runs on request:
/// `HYPSICARE_SHOT_DIR=<dir> cargo test -p hypsicare-app --test view_timeline -- --ignored`.
#[test]
#[ignore = "writes images under target/ui-shots"]
fn writes_selection_screenshots() {
    use hypsicare_app::theme::ThemeKind;
    let out = std::env::var_os("HYPSICARE_SHOT_DIR")
        .map_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-shots"), Into::into);
    std::fs::create_dir_all(&out).unwrap();
    for (name, kind) in [("dark", ThemeKind::Dark), ("light", ThemeKind::Light)] {
        let home = Home::new();
        let mut h = rig_full(TimelineView::default(), &home, true, (1280.0, 900.0), true, true);
        h.state_mut().state.set_theme(kind);
        assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
        steps(&mut h, 6);
        brush(&mut h, 150.0, 420.0);
        // pick the running test
        let r = lanes_rect(&h);
        click_at(&mut h, egui::pos2(r.right() - 60.0, r.top() + 66.0));
        steps(&mut h, 4);
        h.remove_cursor();
        steps(&mut h, 3);
        let img = h.render().unwrap();
        img.save(out.join(format!("timeline-selection-{name}.png"))).unwrap();
    }
}

fn headline(h: &egui_kittest::Harness<'static, Rig<TimelineView>>) -> String {
    texts(h).into_iter().find(|t| t.starts_with("Showing ")).expect("headline")
}

fn stored_warnings() -> (Home, egui_kittest::Harness<'static, Rig<TimelineView>>) {
    let home = Home::new();
    seven_warnings(&home.store());
    let mut h = rig(TimelineView::default(), &home, false, SIZE);
    assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()), "the lanes did not load");
    steps(&mut h, 6);
    (home, h)
}

fn choose_critical(h: &mut egui_kittest::Harness<'static, Rig<TimelineView>>) {
    h.get_by_role_and_label(Role::ComboBox, "Events").click();
    steps(h, 2);
    h.get_by_label("Critical and worse").click();
    h.step();
}

#[test]
fn the_headline_counts_what_is_on_screen_and_names_it() {
    let (_home, mut h) = stored_warnings();
    let whole = headline(&h);
    assert!(whole.ends_with("7 events at Warning or worse, 0 tests, 0 gaps in the recording."), "{whole}");
    h.get_by_label("Zoom in").click();
    steps(&mut h, 8);
    let zoomed = headline(&h);
    assert!(zoomed.ends_with("4 events at Warning or worse, 0 tests, 0 gaps in this range."), "{zoomed}");
}

#[test]
fn a_new_severity_floor_is_never_put_next_to_the_counts_of_the_old_one() {
    let (_home, mut h) = stored_warnings();
    choose_critical(&mut h);
    let first = headline(&h);
    assert!(!first.contains("7 events at Critical"), "{first}");
    assert!(pump(&mut h, |h| headline(h).contains("0 events at Critical or worse")), "{}", headline(&h));
}

#[test]
fn a_failed_reload_says_so_and_offers_to_try_again() {
    let (home, mut h) = stored_warnings();
    wipe(home.dir.path());
    choose_critical(&mut h);
    assert!(pump(&mut h, |h| h.query_by_label("Try again").is_some()), "{:?}", texts(&h));
    assert!(headline(&h).contains("7 events at Warning or worse"), "{}", headline(&h));
    assert!(has_part(&h, "could not be read again"));
}
