//! The size sweep of the interface design: every view at every window size from 480x480 to 2560x1440 (and at
//! 150 % and 200 % scale), in the dark theme, once in light and twice in black. No widget may lie beyond the window's sides or
//! be cut off sideways by the area it is in, and no two panels or controls may cover each other. The frame
//! (top bar, banners, status bar, drawer) is part of what is checked. Also: every view is reachable through
//! the drawer, "Stop all" never disappears, the appearance choices persist and the scale shortcuts work.
//!
//! Sizes are window sizes in points at 100 %; at 150 % the same window holds two thirds as many.

mod common;
mod view_sweep_support;

use common::{Home, NOW_MS, demo_init, settled};
use egui::accesskit::Role;
use egui::{Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use hypsicare_app::app::AppInit;
use hypsicare_app::headless::set_window_size;
use hypsicare_app::nav::{RailGroup, ViewId};
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderStatus};
use hypsicare_app::services::testctl::DemoTests;
use hypsicare_app::state::Settings;
use hypsicare_app::theme::{ThemePreference, UiScale};
use hypsicare_app::widgets::WidthClass;
use std::sync::Arc;
use view_sweep_support::{H, defects, defects_of, resize, widgets};

const SIZES: [(f32, f32); 7] = [
    (480.0, 480.0),
    (640.0, 800.0),
    (800.0, 600.0),
    (1100.0, 700.0),
    (1280.0, 800.0),
    (1920.0, 1080.0),
    (2560.0, 1440.0),
];

/// Every (size, scale, theme) a view is checked at.
fn cases() -> Vec<((f32, f32), u16, ThemePreference)> {
    let mut v: Vec<_> = SIZES.iter().map(|s| (*s, 100, ThemePreference::Dark)).collect();
    v.push(((1280.0, 800.0), 150, ThemePreference::Dark));
    v.push(((1280.0, 800.0), 200, ThemePreference::Dark));
    v.push(((800.0, 600.0), 100, ThemePreference::Light));
    v.push(((480.0, 480.0), 100, ThemePreference::Black));
    v.push(((1280.0, 800.0), 100, ThemePreference::Black));
    v
}

// ---- driving ------------------------------------------------------------------------------------------------

fn app_state(h: &mut H) -> &mut hypsicare_app::state::AppState {
    &mut h.state_mut().app.as_mut().expect("app").state
}

fn open(init: AppInit) -> H {
    let mut h = settled(init);
    resize(&mut h, (1280.0, 800.0), 100, ThemePreference::Dark);
    h
}

fn open_view(view: ViewId) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(view);
    init.scale = Some(UiScale::Percent(100));
    let mut h = open(init);
    // demo data of the views arrives from background jobs
    for _ in 0..25 {
        h.run_steps(2);
        std::thread::sleep(std::time::Duration::from_millis(12));
    }
    (h, home)
}

fn sweep(h: &mut H, what: &str) {
    let mut failures = Vec::new();
    for (size, percent, theme) in cases() {
        resize(h, size, percent, theme);
        assert!(widgets(&h.ctx).len() > 20, "{what}: the page did not draw");
        let d = defects(h);
        if !d.is_empty() {
            failures.push(format!(
                "{what} at {}x{} {percent} % {theme:?}: {} defect(s), first: {}",
                size.0,
                size.1,
                d.len(),
                d.iter().take(4).cloned().collect::<Vec<_>>().join("; ")
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn check(view: ViewId) {
    let (mut h, _home) = open_view(view);
    sweep(&mut h, view.slug());
}

macro_rules! layout_tests {
    ($($name:ident => $view:ident),+ $(,)?) => {
        $(
            #[test]
            fn $name() {
                check(ViewId::$view);
            }
        )+
    };
}

layout_tests!(
    layout_overview => Overview,
    layout_processes => Processes,
    layout_hardware => Hardware,
    layout_stability => Stability,
    layout_moose_bench => MooseBench,
    layout_results => Results,
    layout_storage => Storage,
    layout_board => Board,
    layout_devices => Devices,
    layout_services => Services,
    layout_events => Events,
    layout_os_stability => OsStability,
    layout_network => Network,
    layout_timeline => Timeline,
    layout_previous_run => PreviousRun,
    layout_incident => Incident,
    layout_ai_access => AiAccess,
    layout_export => Export,
    layout_settings => Settings,
);

#[test]
fn layout_settings_interface() {
    let (mut h, _home) = open_view(ViewId::Settings);
    h.get_by_role_and_label(Role::Button, "Interface").click();
    h.run_steps(4);
    app_state(&mut h).set_theme(ThemePreference::System);
    sweep(&mut h, "settings_interface");
}

/// The Devices view in the narrow layout with the details open.
#[test]
fn layout_devices_details() {
    let (mut h, _home) = open_view(ViewId::Devices);
    for size in [(480.0, 480.0), (640.0, 800.0)] {
        resize(&mut h, size, 100, ThemePreference::Dark);
        h.get_by_label_contains("Show details").click();
        h.run_steps(6);
        h.get_by_label("Back to the list");
        let d = defects(&h);
        assert!(d.is_empty(), "details at {size:?}: {}", d.join("; "));
        h.key_press(Key::Escape);
        h.run_steps(4);
        assert!(h.query_by_label("Back to the list").is_none(), "Esc goes back to the list");
    }
}

/// An application in the fullest state of the frame: recording, two tests running, the previous-run banner.
fn busy_frame() -> (H, Home) {
    busy_frame_with(RecorderStatus::Recording {
        session: hypsicare_core::SessionId::new(NOW_MS - 3_725_000, 1),
        started_ms: NOW_MS - 3_725_000,
        bytes: hypsicare_core::Reading::Value(12_400_000),
        last_saved_ms: Some(NOW_MS),
    })
}

fn busy_frame_with(status: RecorderStatus) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    let clock = ManualClock::new(NOW_MS);
    let parts = init.parts.as_mut().expect("parts");
    parts.recorder = Arc::new(FakeRecorder::new(status));
    parts.tests = Arc::new(DemoTests::new(clock.as_clock(), true));
    init.view = Some(ViewId::Devices);
    init.scale = Some(UiScale::Percent(100));
    let mut h = open(init);
    for _ in 0..20 {
        h.run_steps(2);
        std::thread::sleep(std::time::Duration::from_millis(12));
    }
    (h, home)
}

#[test]
fn layout_frame() {
    let (mut h, _home) = busy_frame();
    h.get_by_label_contains("did not end cleanly");
    sweep(&mut h, "frame");
    // and with the drawer open
    for (size, percent) in [((480.0, 480.0), 100), ((640.0, 800.0), 100), ((1280.0, 800.0), 200)] {
        resize(&mut h, size, percent, ThemePreference::Dark);
        h.get_by_role_and_label(Role::Button, "Menu").click();
        h.run_steps(6);
        h.get_by_role_and_label(Role::Button, "Close menu");
        let d = defects(&h);
        assert!(d.is_empty(), "drawer at {size:?} {percent} %: {}", d.join("; "));
        h.key_press(Key::Escape);
        h.run_steps(4);
        assert!(h.query_by_label("Close menu").is_none(), "Esc closes the drawer");
    }
}

#[test]
fn stop_all_is_visible_at_every_size() {
    let (mut h, _home) = busy_frame();
    for (size, percent, theme) in cases() {
        resize(&mut h, size, percent, theme);
        let screen = h.ctx.content_rect();
        let r = h.get_by_role_and_label(Role::Button, "Stop all").rect();
        assert!(screen.contains_rect(r), "{size:?} {percent} %: Stop all at {r:?} in {screen:?}");
    }
}

/// The smallest window at large scales, with each recorder state: the size drawn is limited, the choice is
/// kept, and "Stop all" is on screen.
#[test]
fn stop_all_is_visible_in_the_smallest_window_at_every_scale() {
    let states = [
        RecorderStatus::Recording {
            session: hypsicare_core::SessionId::new(NOW_MS - 3_725_000, 1),
            started_ms: NOW_MS - 3_725_000,
            bytes: hypsicare_core::Reading::Value(12_400_000),
            last_saved_ms: Some(NOW_MS),
        },
        RecorderStatus::NotRecording,
        RecorderStatus::Unreachable { reason: "no recorder socket".into() },
    ];
    for status in states {
        let (mut h, _home) = busy_frame_with(status.clone());
        for asked in [150, 175, 200, 300] {
            resize(&mut h, (480.0, 480.0), asked, ThemePreference::Dark);
            let screen = h.ctx.content_rect();
            let native = screen.width() * h.ctx.zoom_factor();
            assert!((native - 480.0).abs() < 1.5, "the window is {native} wide at {asked} %");
            assert!(screen.width() >= 319.0, "{asked} %: {screen:?}");
            let s = app_state(&mut h);
            assert_eq!(s.ui_percent, 150);
            assert_eq!(s.ui_limited_from, (asked > 150).then_some(asked));
            assert_eq!(s.scale_override, Some(UiScale::Percent(asked)), "the choice is not changed");
            let r = h.get_by_role_and_label(Role::Button, "Stop all").rect();
            assert!(screen.contains_rect(r), "{status:?} {asked} %: Stop all at {r:?} in {screen:?}");
            let d = defects(&h);
            assert!(d.is_empty(), "{status:?} {asked} %: {}", d.join("; "));
        }
    }
}

#[test]
fn a_limited_size_is_explained_and_larger_does_not_lower_the_choice() {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(ViewId::Settings);
    let mut h = settled(init);
    h.get_by_role_and_label(Role::Button, "Interface").click();
    // the click must land before the size changes, or it lands where the button no longer is
    h.run_steps(3);
    app_state(&mut h).set_ui_scale(UiScale::Percent(300));
    h.run_steps(4);
    set_window_size(&mut h, (480.0, 480.0));
    h.run_steps(6);
    h.get_by_label_contains("too small for 300 %; it is drawn at 150 %");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Plus);
    h.run_steps(4);
    assert_eq!(app_state(&mut h).settings.ui_scale, UiScale::Percent(300));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Minus);
    h.run_steps(4);
    assert_eq!(app_state(&mut h).settings.ui_scale, UiScale::Percent(125));
}

/// In a small window the size control is at the foot of the menu: the limit is written out beside it, in sight.
#[test]
fn a_limited_size_is_written_out_beside_the_control_in_the_menu() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    app_state(&mut h).set_ui_scale(UiScale::Percent(300));
    h.run_steps(4);
    set_window_size(&mut h, (480.0, 480.0));
    h.run_steps(6);
    h.get_by_role_and_label(Role::Button, "Menu").click();
    h.run_steps(8);
    let window = h.ctx.content_rect();
    let said = h.get_by_label_contains("too small for 300 %; it is drawn at 150 %").rect();
    assert!(window.contains_rect(said), "{said:?} in {window:?}");
    for name in ["Smaller interface", "Larger interface"].into_iter().chain(THEME_BUTTONS) {
        let r = h.get_by_role_and_label(Role::Button, name).rect();
        assert!(window.contains_rect(r) && r.min.y >= said.max.y - 0.5, "{name}: {r:?} under {said:?}");
    }
    let d = defects(&h);
    assert!(d.is_empty(), "{d:?}");
}

const THEME_BUTTONS: [&str; 4] = ["Theme: system", "Theme: light", "Theme: dark", "Theme: black"];

/// The four theme buttons are whole and apart: at the foot of the menu in the smallest window, and in the status
/// bar at the narrowest width that has them there.
#[test]
fn every_theme_button_is_on_screen() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    let check = |h: &H, what: &str| {
        let window = h.ctx.content_rect();
        let rects: Vec<_> = THEME_BUTTONS.map(|n| h.get_by_role_and_label(Role::Button, n).rect()).into();
        for (i, r) in rects.iter().enumerate() {
            assert!(window.contains_rect(*r), "{what}: {} at {r:?} in {window:?}", THEME_BUTTONS[i]);
            assert!(i == 0 || r.min.x >= rects[i - 1].max.x, "{what}: {} overlaps", THEME_BUTTONS[i]);
        }
    };
    let mut width = 480.0;
    while WidthClass::of(width).is_compact() {
        width += 1.0;
    }
    // twice the threshold for 200 %, so that the bar keeps the buttons at both sizes
    for (size, percent) in [((width, 600.0), 100), ((2.0 * width, 800.0), 200)] {
        resize(&mut h, size, percent, ThemePreference::Black);
        assert!(!WidthClass::of(h.ctx.content_rect().width()).is_compact(), "{percent} %: compact");
        check(&h, &format!("status bar, {percent} %"));
    }
    for percent in [100, 200] {
        resize(&mut h, (480.0, 480.0), percent, ThemePreference::Black);
        h.get_by_role_and_label(Role::Button, "Menu").click();
        h.run_steps(8);
        check(&h, &format!("menu, {percent} %"));
        h.get_by_role_and_label(Role::Button, "Close menu").click();
        h.run_steps(4);
    }
}

#[test]
fn going_back_to_automatic_forgets_the_fixed_percentage() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    for (size, fresh) in [((2150.0, 1180.0), 100), ((3300.0, 1850.0), 125)] {
        for fixed in [110, 130, 200] {
            app_state(&mut h).set_ui_scale(UiScale::Percent(fixed));
            h.run_steps(4);
            set_window_size(&mut h, size);
            app_state(&mut h).set_ui_scale(UiScale::Auto);
            h.run_steps(4);
            set_window_size(&mut h, size);
            assert_eq!(app_state(&mut h).ui_percent, fresh, "{size:?} after {fixed} %");
        }
    }
}

#[test]
fn the_drawer_has_stop_all_and_any_navigation_closes_it() {
    let (mut h, _home) = busy_frame();
    resize(&mut h, (480.0, 480.0), 100, ThemePreference::Dark);
    h.get_by_role_and_label(Role::Button, "Menu").click();
    h.run_steps(6);
    assert_eq!(h.query_all_by_role_and_label(Role::Button, "Stop all").count(), 2, "one in the drawer");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(4);
    assert!(!app_state(&mut h).drawer_open);
}

#[test]
fn esc_closes_a_top_bar_menu_and_leaves_the_details_open() {
    let (mut h, _home) = busy_frame();
    resize(&mut h, (480.0, 480.0), 100, ThemePreference::Dark);
    h.get_by_label_contains("Show details").scroll_to_me();
    h.run_steps(6);
    h.get_by_label_contains("Show details").click();
    h.run_steps(6);
    h.get_by_label_contains("01:02:05").click();
    h.run_steps(6);
    h.get_by_label("Stop recording");
    h.key_press(Key::Escape);
    h.run_steps(6);
    assert!(h.query_by_label("Stop recording").is_none(), "the menu closed");
    h.get_by_label("Back to the list");
    h.key_press(Key::Escape);
    h.run_steps(6);
    assert!(h.query_by_label("Back to the list").is_none(), "the next Esc goes back");
}

/// Devices at wide sizes: no text is cut short while the last column has room to give.
#[test]
fn a_wide_devices_table_truncates_nothing() {
    fn elided(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) if t.galley.elided => out.push(t.galley.text().to_string()),
            egui::Shape::Vec(v) => v.iter().for_each(|s| elided(s, out)),
            _ => {}
        }
    }
    // narrow first, so that growing is checked as well as opening wide
    let (mut h, _home) = open_view(ViewId::Devices);
    for size in [(1100.0, 700.0), (1920.0, 1080.0), (2560.0, 1440.0), (800.0, 600.0), (2560.0, 1440.0)] {
        for percent in [100, 125] {
            resize(&mut h, size, percent, ThemePreference::Dark);
            // at 125 % a 1920 window has no room to spare for every name
            if size.0 < 1900.0 || (percent > 100 && size.0 < 2500.0) {
                continue;
            }
            let mut cut = Vec::new();
            h.output().shapes.iter().for_each(|s| elided(&s.shape, &mut cut));
            assert!(cut.is_empty(), "{size:?} {percent} %: {cut:?}");
        }
    }
}

#[test]
fn every_view_is_reachable_through_the_drawer_at_480x480() {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.scale = Some(UiScale::Percent(100));
    let mut h = open(init);
    resize(&mut h, (480.0, 480.0), 100, ThemePreference::Dark);
    for view in ViewId::ALL {
        h.get_by_role_and_label(Role::Button, "Menu").click();
        h.run_steps(4);
        h.get_by_role_and_label(Role::Button, view.title()).scroll_to_me();
        h.run_steps(6);
        let screen = h.ctx.content_rect();
        let r = h.get_by_role_and_label(Role::Button, view.title()).rect();
        assert!(screen.contains_rect(r), "{view:?} at {r:?}");
        h.get_by_role_and_label(Role::Button, view.title()).click();
        h.run_steps(4);
        assert_eq!(app_state(&mut h).current, view);
        assert!(!app_state(&mut h).drawer_open, "a choice closes the drawer");
    }
    // the controls of the status bar are in the drawer's foot, and a click outside closes it
    h.get_by_role_and_label(Role::Button, "Menu").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Theme: light").click();
    h.run_steps(4);
    assert_eq!(app_state(&mut h).theme_preference(), ThemePreference::Light);
    h.get_by_role_and_label(Role::Button, "Larger interface");
    let at = egui::pos2(460.0, 240.0);
    h.hover_at(at);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }
    h.run_steps(4);
    assert!(!app_state(&mut h).drawer_open, "a click outside closes the drawer");
}

#[test]
fn on_a_wide_window_the_menu_button_hides_the_rail_and_that_is_saved() {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.scale = Some(UiScale::Percent(100));
    let mut h = open(init);
    h.get_by_role_and_label(Role::Button, "Processes");
    h.get_by_role_and_label(Role::Button, "Menu").click();
    h.run_steps(4);
    assert!(app_state(&mut h).settings.rail_hidden);
    assert!(h.query_by_role_and_label(Role::Button, "Processes").is_none());
    h.get_by_role_and_label(Role::Button, "Menu").click();
    h.run_steps(4);
    assert!(!app_state(&mut h).settings.rail_hidden);
}

/// Scale and theme chosen in the window are written to the file and used at the next start. The source looks
/// real, as settings are not saved for synthetic data.
#[test]
fn scale_and_theme_choices_persist_and_reload() {
    let home = Home::new(true);
    let init = common::realistic_init(&home, "proc");
    let mut h = settled(init);
    h.get_by_role_and_label(Role::Button, "Theme: light").click();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Larger interface").click();
    h.run_steps(3);
    for _ in 0..200 {
        h.run_steps(2);
        let s = Settings::load(&home.paths).settings;
        if s.ui_scale == UiScale::Percent(110) && s.theme == ThemePreference::Light {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let s = Settings::load(&home.paths).settings;
    assert_eq!((s.ui_scale, s.theme), (UiScale::Percent(110), ThemePreference::Light));
    drop(h);
    let mut h = settled(common::realistic_init(&home, "proc"));
    h.run_steps(4);
    assert_eq!(app_state(&mut h).ui_percent, 110);
    assert!((h.ctx.zoom_factor() - 1.1).abs() < 0.001);
    assert_eq!(app_state(&mut h).theme.kind, hypsicare_app::theme::ThemeKind::Light);
}

/// Black is written as `black`, comes back at the next start, and `darker` is read as the same theme.
#[test]
fn the_black_theme_persists_and_reloads() {
    let home = Home::new(true);
    let mut h = settled(common::realistic_init(&home, "proc"));
    h.get_by_role_and_label(Role::Button, "Theme: black").click();
    for _ in 0..200 {
        h.run_steps(2);
        if Settings::load(&home.paths).settings.theme == ThemePreference::Black {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(h);
    let file = home.paths.config_file();
    let text = std::fs::read_to_string(&file).expect("config");
    assert!(text.contains("theme = \"black\""), "{text}");
    for written in [text.clone(), text.replace("\"black\"", "\"darker\"")] {
        std::fs::write(&file, written).expect("write");
        let mut h = settled(common::realistic_init(&home, "proc"));
        h.run_steps(4);
        assert_eq!(app_state(&mut h).theme_preference(), ThemePreference::Black);
        assert_eq!(app_state(&mut h).theme.kind, hypsicare_app::theme::ThemeKind::Black);
    }
}

#[test]
fn ctrl_plus_minus_and_zero_change_the_scale() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    let press = |h: &mut H, key| {
        h.key_press_modifiers(Modifiers::COMMAND, key);
        h.run_steps(4);
        let s = app_state(h);
        (s.settings.ui_scale, s.ui_percent)
    };
    assert_eq!(press(&mut h, Key::Plus), (UiScale::Percent(110), 110));
    assert_eq!(press(&mut h, Key::Equals), (UiScale::Percent(125), 125));
    assert_eq!(press(&mut h, Key::Minus), (UiScale::Percent(110), 110));
    assert!((h.ctx.zoom_factor() - 1.1).abs() < 0.001, "egui's own zoom did not add to it");
    assert_eq!(press(&mut h, Key::Num0).0, UiScale::Auto);
}

#[test]
fn automatic_scale_follows_the_window() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    for (size, percent) in
        [((1280.0, 800.0), 100), ((2560.0, 1440.0), 125), ((3840.0, 2160.0), 150), ((800.0, 600.0), 100)]
    {
        set_window_size(&mut h, size);
        h.run_steps(6);
        assert_eq!(app_state(&mut h).ui_percent, percent, "{size:?}");
    }
}

#[test]
fn a_screenshot_is_the_size_asked_for_at_every_scale_and_ignores_the_saved_one() {
    let home = Home::new(true);
    common::write_config(&home, "theme = \"system\"\nui_scale = 175\nwelcome_dismissed = true\n");
    for scale in [None, Some(UiScale::Percent(150)), Some(UiScale::Percent(200)), Some(UiScale::Auto)] {
        let (mut init, _) = demo_init(&home);
        init.scale = scale;
        let img = hypsicare_app::headless::render_view(init, ViewId::Devices, (800, 600), None).expect("render");
        assert_eq!((img.width(), img.height()), (800, 600), "{scale:?}");
        // the frame reaches the far corner: the picture is not a corner of a larger one
        let dark = hypsicare_app::theme::Theme::dark().tokens.bg_panel;
        let p = img.get_pixel(2, 598).0;
        assert_eq!((p[0], p[1], p[2]), (dark.r(), dark.g(), dark.b()), "{scale:?}: system resolves to dark");
    }
}

#[test]
fn the_detector_sees_off_screen_clipped_and_overlapping_widgets() {
    let run = |add: fn(&mut egui::Ui)| {
        let mut h = Harness::builder().with_size(egui::vec2(400.0, 300.0)).build_ui(add);
        h.run_steps(3);
        defects_of(&widgets(&h.ctx), 400.0)
    };
    let fine = run(|ui| {
        let _ = ui.button("inside");
    });
    assert!(fine.is_empty(), "{fine:?}");
    let off = run(|ui| {
        ui.put(egui::Rect::from_min_size(egui::pos2(500.0, 20.0), egui::vec2(80.0, 24.0)), egui::Button::new("gone"));
    });
    assert!(!off.is_empty(), "a button entirely off the right edge");
    let cut = run(|ui| {
        let clip = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 200.0));
        ui.shrink_clip_rect(clip);
        ui.put(egui::Rect::from_min_size(egui::pos2(60.0, 20.0), egui::vec2(120.0, 24.0)), egui::Button::new("cut"));
    });
    assert!(cut.iter().any(|d| d.starts_with("cut off")), "{cut:?}");
    let over = run(|ui| {
        ui.put(egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(100.0, 30.0)), egui::Button::new("one"));
        ui.put(egui::Rect::from_min_size(egui::pos2(70.0, 35.0), egui::vec2(100.0, 30.0)), egui::Button::new("two"));
    });
    assert!(over.iter().any(|d| d.starts_with("overlapping")), "{over:?}");
}

/// `Tab` must bring the control it moves to into sight, also where a page scrolls around a list or a side panel.
#[test]
fn tab_keeps_the_focused_control_in_sight_at_480x480() {
    let mut failures = Vec::new();
    for view in RailGroup::ALL.iter().flat_map(|g| g.items().iter().copied()) {
        let (mut h, _home) = open_view(view);
        resize(&mut h, (480.0, 480.0), 100, ThemePreference::Dark);
        let window = h.ctx.content_rect();
        let mut hidden = Vec::new();
        for n in 0..60 {
            h.key_press(Key::Tab);
            h.run_steps(8);
            let Some(r) = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id)) else { continue };
            // a control larger than the window cannot be shown whole
            if r.rect.height() < 200.0
                && !r.interact_rect.expand(1.0).contains_rect(r.rect.intersect(window.expand(2000.0)))
            {
                hidden.push((n, r.rect, r.interact_rect));
            }
        }
        if !hidden.is_empty() {
            failures.push(format!("{view:?}: {} times, first {:?}", hidden.len(), hidden[0]));
        }
    }
    assert!(failures.is_empty(), "focused but out of sight:\n{}", failures.join("\n"));
}
