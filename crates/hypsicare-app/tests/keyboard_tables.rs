//! Tables by keyboard: one named Tab stop for the whole table, arrows move a row cursor, Enter picks the row,
//! and what the row opens is a few Tabs away. The resize handles are no stops of their own.

mod common;

use common::{Home, demo_init, settled};
use egui::Key;
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use hypsicare_app::headless::{Shell, set_window_size};
use hypsicare_app::nav::ViewId;

type H = Harness<'static, Shell>;

fn open(view: ViewId, size: (f32, f32)) -> (H, Home) {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    set_window_size(&mut h, size);
    h.state_mut().app.as_mut().expect("app").state.navigate(view);
    h.run_steps(30);
    // the demo recordings are written to disk first, which takes real time on a busy disk
    let begin = std::time::Instant::now();
    while common::all_texts(&h).iter().any(|t| t == "Reading the stored results\u{2026}") {
        assert!(begin.elapsed().as_secs() < 60, "{view:?}: the results did not arrive");
        std::thread::sleep(std::time::Duration::from_millis(10));
        h.step();
    }
    (h, home)
}

/// Label and role of the focused control.
fn focused(h: &H) -> Option<(String, String)> {
    h.query_all(By::new().predicate(|n| n.is_focused())).next().map(|n| {
        let n = n.accesskit_node();
        (n.label().unwrap_or_default(), format!("{:?}", n.role()))
    })
}

fn press(h: &mut H, key: Key) {
    h.key_press(key);
    h.run_steps(12);
}

/// Presses Tab until `want` says the focused control is the one; returns how many presses it took.
fn tab_until(h: &mut H, limit: usize, what: &str, want: impl Fn(&str, &str) -> bool) -> usize {
    let mut seen = Vec::new();
    for n in 1..=limit {
        press(h, Key::Tab);
        let now = focused(h);
        if now.as_ref().is_some_and(|(l, r)| want(l, r)) {
            return n;
        }
        seen.push(now);
    }
    panic!("{what} not reached in {limit} Tabs: {seen:#?}");
}

fn row_stop(h: &mut H) -> String {
    tab_until(h, 100, "the table", |_, r| r == "Row");
    focused(h).expect("focus").0
}

fn row_number(label: &str) -> usize {
    label.rsplit_once(", row ").and_then(|(_, t)| t.split_once(' ')).and_then(|(n, _)| n.parse().ok()).expect("row")
}

#[test]
fn a_table_is_one_named_stop_and_the_details_are_a_few_tabs_away() {
    for (view, button) in [(ViewId::Services, "Restart"), (ViewId::Devices, "Copy")] {
        let (mut h, _home) = open(view, (1280.0, 800.0));
        let first = row_stop(&mut h);
        // the cursor starts on the selected row
        press(&mut h, Key::ArrowDown);
        let second = focused(&h).expect("focus").0;
        assert_eq!(row_number(&second), row_number(&first) + 1, "{view:?}: {first} then {second}");
        press(&mut h, Key::Enter);
        assert_eq!(focused(&h).expect("focus").0, second, "{view:?}: Enter keeps the focus on the row");
        tab_until(&mut h, 14, button, |l, _| l.starts_with(button));
    }
}

#[test]
fn no_tab_stop_in_a_table_view_is_without_a_name() {
    for view in [ViewId::Services, ViewId::Devices, ViewId::Processes, ViewId::Results, ViewId::Events] {
        let (mut h, _home) = open(view, (1280.0, 800.0));
        let mut rows = 0;
        for _ in 0..100 {
            press(&mut h, Key::Tab);
            if let Some((label, role)) = focused(&h) {
                // text fields are named by their placeholder, which is not part of this test
                let at = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id)).map(|r| r.rect);
                assert!(!label.is_empty() || role.contains("TextInput"), "{view:?}: an unnamed {role} at {at:?}");
                rows += usize::from(role == "Row");
            }
        }
        assert!(rows >= 1, "{view:?}: the table was not reached");
    }
}

#[test]
fn in_a_narrow_window_enter_opens_the_details_and_arrows_do_not() {
    for view in [ViewId::Services, ViewId::Devices, ViewId::Events] {
        let (mut h, _home) = open(view, (640.0, 800.0));
        row_stop(&mut h);
        press(&mut h, Key::ArrowDown);
        assert!(h.query_by_label("Back to the list").is_none(), "{view:?}: an arrow opened the details");
        press(&mut h, Key::Enter);
        assert!(h.query_by_label("Back to the list").is_some(), "{view:?}: Enter did not open the details");
        press(&mut h, Key::Escape);
        assert!(h.query_by_label("Back to the list").is_none(), "{view:?}: Esc did not go back");
    }
}

#[test]
fn processes_has_one_search_box_when_narrow_and_ctrl_f_reaches_it_from_the_details_too() {
    let (mut h, _home) = open(ViewId::Processes, (480.0, 480.0));
    assert_eq!(h.query_all_by_label("Search (Ctrl+F)").count(), 0, "no second box in the top bar");
    let typing = |h: &H| focused(h).is_some_and(|(_, r)| r == "TextInput");
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::F);
    h.run_steps(12);
    assert!(typing(&h), "{:?}", focused(&h));
    press(&mut h, Key::Escape);
    row_stop(&mut h);
    press(&mut h, Key::Enter);
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::F);
    h.run_steps(12);
    assert!(typing(&h), "from the details: {:?}", focused(&h));
}

/// The events table keeps the focus when Enter opens the details panel beside it.
#[test]
fn enter_in_the_events_table_keeps_the_focus_when_the_details_open_beside_it() {
    for size in [(1280.0, 800.0), (2560.0, 1440.0)] {
        let (mut h, _home) = open(ViewId::Events, size);
        row_stop(&mut h);
        press(&mut h, Key::ArrowDown);
        let row = focused(&h).expect("focus").0;
        press(&mut h, Key::Enter);
        assert_eq!(focused(&h).map(|f| f.0), Some(row), "{size:?}: Enter dropped the focus");
        tab_until(&mut h, 8, "Copy locator", |l, _| l.starts_with("Copy locator"));
    }
}

/// Where the details replace the list, the focus goes to "Back to the list" and returns to the row.
#[test]
fn in_a_narrow_window_the_focus_goes_into_the_details_and_back_to_the_row() {
    for view in [ViewId::Services, ViewId::Devices, ViewId::Events, ViewId::Processes] {
        let (mut h, _home) = open(view, (640.0, 800.0));
        row_stop(&mut h);
        press(&mut h, Key::ArrowDown);
        let row = focused(&h).expect("focus").0;
        for back_by in [Key::Escape, Key::Enter] {
            press(&mut h, Key::Enter);
            assert!(h.query_by_label("Back to the list").is_some(), "{view:?}: the details did not open");
            assert_eq!(focused(&h).map(|f| f.0).as_deref(), Some("Back to the list"), "{view:?}");
            press(&mut h, back_by);
            assert!(h.query_by_label("Back to the list").is_none(), "{view:?}: {back_by:?} did not go back");
            let now = focused(&h).map(|f| f.0).unwrap_or_default();
            // live rows may change their text; the row's number is what stays
            assert_eq!(row_number(&now), row_number(&row), "{view:?} {back_by:?}: {now} after {row}");
        }
    }
}

/// Presses `key` until the cursor is on row `n`.
fn go_to_row(h: &mut H, n: usize) {
    for _ in 0..40 {
        let at = row_number(&focused(h).expect("focus").0);
        if at == n {
            return;
        }
        press(h, if at < n { Key::ArrowDown } else { Key::ArrowUp });
    }
    panic!("row {n} not reached: {:?}", focused(h));
}

/// Picking and unpicking in Results changes which run is the candidate; the cursor stays where Enter was.
#[test]
fn the_results_cursor_stays_on_the_row_enter_was_pressed_on() {
    let (mut h, _home) = open(ViewId::Results, (1280.0, 800.0));
    row_stop(&mut h);
    for (row, what) in [(4, "first pick"), (7, "second pick"), (4, "unpick"), (4, "pick again"), (8, "third pick")] {
        go_to_row(&mut h, row);
        press(&mut h, Key::Enter);
        h.run_steps(20);
        let now = focused(&h).map(|f| f.0).unwrap_or_default();
        assert_eq!(row_number(&now), row, "{what}: the cursor moved to {now}");
    }
}

fn assert_cursor_row_in_the_window(h: &H, what: &str) {
    let window = h.ctx.content_rect();
    let (row, seen) = hypsicare_app::widgets::cursor_row_in_sight(&h.ctx)
        .unwrap_or_else(|| panic!("{what}: the cursor row is not drawn"));
    assert!(
        // the response rect reaches a little over the neighbours (half the item spacing each way)
        seen.height() >= row.height() - 2.5 && window.expand(0.5).contains_rect(seen),
        "{what}: the cursor row {row:?} shows only {seen:?} in {window:?}"
    );
}

/// A table inside a scrolling page takes the page along with its cursor.
#[test]
fn the_cursor_row_of_a_table_in_a_scrolling_page_stays_in_the_window() {
    use hypsicare_app::theme::UiScale;
    let cases = [(ViewId::Results, 1), (ViewId::Network, 2), (ViewId::Events, 1), (ViewId::Processes, 1)];
    for (size, percent) in [((480.0, 480.0), 100), ((1280.0, 800.0), 200), ((480.0, 480.0), 200)] {
        for (view, tables) in cases {
            let (mut h, _home) = open(view, size);
            h.state_mut().app.as_mut().expect("app").state.set_ui_scale(UiScale::Percent(percent));
            set_window_size(&mut h, size);
            h.run_steps(20);
            // Network's second table is the one of local connections
            for _ in 0..tables {
                tab_until(&mut h, 120, "the table", |_, r| r == "Row");
            }
            let what = |k: &str| format!("{view:?} at {size:?} {percent} % after {k}");
            h.run_steps(20);
            assert_cursor_row_in_the_window(&h, &what("Tab"));
            for key in [Key::End, Key::ArrowUp, Key::Home, Key::PageDown] {
                press(&mut h, key);
                h.run_steps(20);
                assert_cursor_row_in_the_window(&h, &what(&format!("{key:?}")));
            }
            if view == ViewId::Results {
                press(&mut h, Key::End);
                press(&mut h, Key::Enter);
                h.run_steps(30);
                assert_cursor_row_in_the_window(&h, &what("a pick"));
            }
        }
    }
}

/// Lets background reads arrive: they take real time, which running steps alone does not give them.
fn wait(h: &mut H) {
    for _ in 0..50 {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(20);
}

/// The view at a window size and scale, with the focus on its table.
fn at_the_table(view: ViewId, size: (f32, f32), percent: u16) -> (H, Home) {
    let (mut h, home) = open(view, size);
    let scale = hypsicare_app::theme::UiScale::Percent(percent);
    h.state_mut().app.as_mut().expect("app").state.set_ui_scale(scale);
    set_window_size(&mut h, size);
    wait(&mut h);
    tab_until(&mut h, 120, "the table", |_, r| r == "Row");
    wait(&mut h);
    (h, home)
}

/// How many of 60 frames ask to be followed at once by another one.
fn immediate_repaints(h: &mut H) -> usize {
    (0..60)
        .filter(|_| {
            h.step();
            std::thread::sleep(std::time::Duration::from_millis(5));
            h.output().viewport_output[&egui::ViewportId::ROOT].repaint_delay < std::time::Duration::from_millis(8)
        })
        .count()
}

#[test]
fn the_last_row_is_shown_whole_in_small_windows() {
    for (view, size, percent) in [
        (ViewId::Services, (480.0, 480.0), 150),
        (ViewId::Events, (1280.0, 570.0), 100),
        (ViewId::Events, (640.0, 660.0), 100),
    ] {
        let (mut h, _home) = at_the_table(view, size, percent);
        press(&mut h, Key::End);
        wait(&mut h);
        assert_cursor_row_in_the_window(&h, &format!("{view:?} at {size:?} {percent} % after End"));
    }
}

#[test]
fn home_after_the_wheel_shows_the_first_row_again() {
    for (size, percent) in [((1280.0, 800.0), 100), ((1280.0, 800.0), 75), ((640.0, 480.0), 150)] {
        let (mut h, _home) = at_the_table(ViewId::Storage, size, percent);
        press(&mut h, Key::End);
        wait(&mut h);
        h.hover_at(h.ctx.content_rect().center());
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 300.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        });
        h.run_steps(30);
        press(&mut h, Key::Home);
        wait(&mut h);
        assert_cursor_row_in_the_window(&h, &format!("Storage at {size:?} {percent} % after Home"));
    }
}

#[test]
fn the_row_reached_with_tab_in_storage_is_whole_at_small_sizes() {
    for size in [(480.0, 480.0), (640.0, 480.0), (800.0, 480.0)] {
        let (h, _home) = at_the_table(ViewId::Storage, size, 150);
        assert_cursor_row_in_the_window(&h, &format!("Storage at {size:?} 150 % after Tab"));
    }
}

/// A cursor row that cannot be brought whole into sight must not keep the window repainting.
#[test]
fn an_idle_table_does_not_keep_repainting() {
    let mut busy = Vec::new();
    for (view, size, percent) in [
        (ViewId::Services, (480.0, 480.0), 150),
        (ViewId::Events, (480.0, 480.0), 75),
        (ViewId::Events, (1280.0, 570.0), 100),
        (ViewId::Events, (640.0, 660.0), 100),
        (ViewId::Events, (480.0, 480.0), 125),
        (ViewId::Events, (640.0, 480.0), 150),
        (ViewId::Events, (720.0, 560.0), 125),
    ] {
        let (mut h, _home) = at_the_table(view, size, percent);
        press(&mut h, Key::End);
        wait(&mut h);
        let now = immediate_repaints(&mut h);
        if now > 5 {
            busy.push(format!("{view:?} at {size:?} {percent} %: {now} of 60 frames"));
        }
    }
    assert!(busy.is_empty(), "{}", busy.join("\n"));
}
