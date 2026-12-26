//! The Timeline view, headless: demo data, stored recordings written with the real store writer and read by
//! the real analysis layer, brush / zoom / pick gestures, the hand-offs of a selection, and the empty and
//! error states. No window, no display server, nothing outside a temporary home.
#![allow(clippy::unwrap_used, missing_docs)]

mod view_investigate_support;

use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::nav::{EvidenceTarget, ViewId};
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::{ServiceParts, Services};
use hypsicare_app::state::ExportEntry;
use hypsicare_app::units::format_utc_datetime;
use hypsicare_app::views::{AiAccessView, TimelineView};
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
    assert!(t.iter().any(|x| x == "Warning or worse"));
    // the metric the user may not read and the one the driver does not expose are named, not zeroed
    assert!(t.iter().any(|x| x == "needs permission"), "{t:?}");
    assert!(t.iter().any(|x| x == "unsupported"), "{t:?}");
    for bad in ["0", "0 W", "0 RPM", "0 rpm", "0 %"] {
        assert!(!t.iter().any(|x| x == bad), "an unavailable reading was drawn as {bad:?}");
    }
    assert!(t.iter().any(|x| x.starts_with("Drag across the lanes to select a range.")), "{t:?}");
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
    assert!(h.get_by_label("Zoom to selection").accesskit_node().is_disabled());
    brush(&mut h, 80.0, 360.0);
    let sel = h.state().state.time_selection.expect("a range was selected");
    assert!(sel.len_ms() > 60_000, "{sel:?}");
    assert!(!h.get_by_label("Zoom to selection").accesskit_node().is_disabled());
    for b in ["Export selection", "Share selection", "Create incident report", "Clear selection"] {
        assert!(h.query_by_label(b).is_some(), "{b} is available once a range is selected");
    }
    h.get_by_label("Clear selection").click();
    steps(&mut h, 3);
    assert!(h.state().state.time_selection.is_none());
    assert!(h.query_by_label("Export selection").is_none());
}

/// What a click or a drag brings up stands above the lanes, and they stay where they are: the pointer is still on
/// the mark it picked.
#[test]
fn a_selection_and_a_picked_item_show_above_the_lanes_without_moving_them() {
    for width in [1280.0, 980.0, 760.0, 460.0, 320.0] {
        let home = Home::new();
        let mut h = rig(TimelineView::default(), &home, true, (width, 1600.0));
        assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
        steps(&mut h, 4);
        let lanes = lanes_rect(&h);
        let above = |h: &egui_kittest::Harness<'static, Rig<TimelineView>>, label: &str| {
            let r = h.get_by_label(label).rect();
            assert!(r.bottom() <= lanes.top(), "{label} at {r:?}, the lanes at {lanes:?}, {width} wide");
            assert!(r.right() <= width, "{label} at {r:?}, {width} wide");
        };
        // the narrow lanes have no column of names, so that the same place is further right in them
        let to = if width < 400.0 { 120.0 } else { 200.0 };
        brush(&mut h, 30.0, to);
        assert_eq!(lanes_rect(&h), lanes, "a selection moved the lanes at {width}");
        for label in ["Clear selection", "Create incident report"] {
            above(&h, label);
        }
        // the running test: its bar ends at the right edge of the lanes
        let mut y = lanes.top() + 24.0;
        while h.query_by_label("Close").is_none() && y < lanes.top() + 160.0 {
            click_at(&mut h, egui::pos2(lanes.right() - 30.0, y));
            y += 6.0;
        }
        assert_eq!(lanes_rect(&h), lanes, "a picked item moved the lanes at {width}");
        above(&h, "Close");
        above(&h, "Open in Results (evidence link)");
        assert!(h.query_by_label("Clear selection").is_none(), "one thing at a time");
        assert_fits(&h, width);
        // the selection is still there behind it
        h.get_by_label("Close").click();
        steps(&mut h, 3);
        above(&h, "Clear selection");
        assert_eq!(lanes_rect(&h), lanes);
        // and a new one is what the user looks at next, not the item picked before
        click_at(&mut h, egui::pos2(lanes.right() - 30.0, y - 6.0));
        assert!(h.query_by_label("Close").is_some());
        brush(&mut h, 20.0, to - 10.0);
        assert!(h.query_by_label("Close").is_none(), "a new selection puts the picked item away");
        above(&h, "Clear selection");
    }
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

/// Each view makes its demo data when it is first opened: what is shared from here must still be there when the page
/// that shares it opens some seconds later.
#[test]
fn a_shared_demo_recording_is_the_one_the_next_page_shows() {
    let (home, mut h) = demo_harness();
    brush(&mut h, 100.0, 400.0);
    h.get_by_label("Share selection").click();
    steps(&mut h, 2);
    let mut ai = rig(AiAccessView::default(), &home, true, SIZE);
    let later = ManualClock::new(NOW_MS + 7 * SEC);
    let r = ai.state_mut();
    r.services = Services::new(ServiceParts::demo(later.as_clock()), std::time::Duration::from_secs(1), None);
    r.view = AiAccessView::default();
    std::mem::swap(&mut r.state, &mut h.state_mut().state);
    r.reshow();
    assert!(pump(&mut ai, |h| has(h, "The current view") && has_part(h, "recording")), "{:?}", texts(&ai));
    steps(&mut ai, 4);
    assert!(!has_part(&ai, "Nothing was open"), "{:?}", texts(&ai));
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
    h.get_by_label("Error or worse").click();
    steps(&mut h, 6);
    assert!(has(&h, "Error or worse"));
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

/// Writes images of the Timeline to `target/ui-shots`: a selection, a picked test and a zoom into it in every theme
/// and at every width, and stored recordings. Needs the software renderer, so it only runs on request:
/// `HYPSICARE_SHOT_DIR=<dir> cargo test -p hypsicare-app --test view_timeline -- --ignored`.
#[test]
#[ignore = "writes images under target/ui-shots"]
fn writes_selection_screenshots() {
    use hypsicare_app::theme::ThemeKind;
    let out = std::env::var_os("HYPSICARE_SHOT_DIR")
        .map_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-shots"), Into::into);
    std::fs::create_dir_all(&out).unwrap();
    let shot = |h: &mut egui_kittest::Harness<'static, Rig<TimelineView>>, name: String| {
        h.remove_cursor();
        steps(h, 3);
        h.render().unwrap().save(out.join(format!("timeline-{name}.png"))).unwrap();
    };
    let open = |home: &Home, demo: bool, size: (f32, f32), kind: ThemeKind| {
        let mut h = rig_full(TimelineView::default(), home, demo, size, true, true);
        h.state_mut().state.set_theme(kind);
        assert!(pump(&mut h, |h| h.query_by_label("Timeline lanes").is_some()));
        steps(&mut h, 6);
        h
    };
    for (name, kind, width) in [
        ("dark", ThemeKind::Dark, 1280.0),
        ("light", ThemeKind::Light, 1280.0),
        ("black", ThemeKind::Black, 1280.0),
        ("dark-800", ThemeKind::Dark, 800.0),
        ("dark-480", ThemeKind::Dark, 480.0),
    ] {
        let home = Home::new();
        let mut h = open(&home, true, (width, 1000.0), kind);
        brush(&mut h, 120.0, 230.0);
        shot(&mut h, format!("selection-{name}"));
        // pick the running test
        let r = lanes_rect(&h);
        let mut y = r.top() + 24.0;
        while h.query_by_label("Close").is_none() && y < r.top() + 160.0 {
            click_at(&mut h, egui::pos2(r.right() - 30.0, y));
            y += 6.0;
        }
        shot(&mut h, format!("picked-{name}"));
        h.get_by_label("Zoom to selection").click();
        steps(&mut h, 6);
        shot(&mut h, format!("zoomed-{name}"));
    }
    for (name, kind) in [("dark", ThemeKind::Dark), ("light", ThemeKind::Light), ("black", ThemeKind::Black)] {
        let home = Home::new();
        let mut h = open(&home, true, (900.0, 700.0), kind);
        h.get_by_label("Metrics (5)").click();
        steps(&mut h, 4);
        shot(&mut h, format!("metrics-menu-{name}"));
    }
    let home = Home::new();
    let store = home.store();
    finished_session(&store, 1);
    let mut h = open(&home, false, (1280.0, 1000.0), ThemeKind::Dark);
    shot(&mut h, "finished".to_string());
    unterminated_session(&store, 2, T0 + 2 * 60 * MIN);
    let mut h = open(&home, false, (1280.0, 1000.0), ThemeKind::Dark);
    shot(&mut h, "unterminated".to_string());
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
    h.get_by_label("Critical or worse").click();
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
