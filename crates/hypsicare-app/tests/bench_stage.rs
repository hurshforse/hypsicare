//! The stage of Hypsi Bench: the picture filling the window or the screen. Entering and leaving it by button,
//! `F11` and `Esc`, what the control strip holds, when it hides, and its layout at every size.

mod common;
mod view_sweep_support;

use common::{Home, all_texts, demo_init};
use egui::accesskit::Role;
use egui::{Event, Key, Modifiers, ViewportCommand, ViewportId};
use egui_kittest::kittest::Queryable;
use hypsicare_app::headless::{harness, settle};
use hypsicare_app::nav::ViewId;
use hypsicare_app::state::BenchStage;
use hypsicare_app::theme::ThemePreference;
use std::time::{Duration, Instant};
use view_sweep_support::{H, defects, picture, picture_app, resize};

const FROM_PAGE: BenchStage = BenchStage::FullScreen { from_expanded: false };
/// The window was asked for nothing.
const NOTHING: [bool; 0] = [];
const FROM_EXPANDED: BenchStage = BenchStage::FullScreen { from_expanded: true };

fn open(home: &Home) -> H {
    let (mut init, _clock) = demo_init(home);
    init.view = Some(ViewId::MooseBench);
    init.persist_settings = false;
    let mut h = harness(init, (1280.0, 800.0), false);
    assert!(settle(&mut h, Duration::from_secs(10)));
    h
}

fn app(h: &H) -> &hypsicare_app::app::HypsicareApp {
    h.state().app.as_ref().expect("app")
}

fn stage(h: &H) -> BenchStage {
    app(h).state.stage()
}

/// Draws one frame with `events`; returns what it asked the window for.
fn frame(h: &mut H, events: Vec<Event>) -> Vec<bool> {
    h.input_mut().events.extend(events);
    h.step();
    let out = &h.output().viewport_output[&ViewportId::ROOT];
    let full = |c: &ViewportCommand| if let ViewportCommand::Fullscreen(on) = c { Some(*on) } else { None };
    out.commands.iter().filter_map(full).collect()
}

fn key(key: Key, pressed: bool, modifiers: Modifiers) -> Event {
    Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }
}

/// Presses and releases `k`; returns what the window was asked for.
fn press(h: &mut H, k: Key) -> Vec<bool> {
    let mut asked = frame(h, vec![key(k, true, Modifiers::NONE)]);
    asked.extend(frame(h, vec![key(k, false, Modifiers::NONE)]));
    h.run_steps(2);
    asked
}

/// The button with this name.
fn button<'a>(h: &'a H, label: &'a str) -> Option<egui_kittest::Node<'a>> {
    h.query_by_role_and_label(Role::Button, label)
}

/// Clicks the button where it is: on the stage nothing may have to be scrolled to.
fn click(h: &mut H, label: &str) -> Vec<bool> {
    let rect = button(h, label).unwrap_or_else(|| panic!("no {label:?} in {:#?}", all_texts(h))).rect();
    assert!(h.ctx.content_rect().contains_rect(rect), "{label} is not on screen: {rect:?}");
    let at = rect.center();
    let mouse = |pressed| Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    frame(h, vec![Event::PointerMoved(at)]);
    frame(h, vec![mouse(true)]);
    let mut asked = frame(h, vec![mouse(false)]);
    asked.extend(frame(h, vec![]));
    h.run_steps(2);
    asked
}

fn until(h: &mut H, what: &str, pred: impl Fn(&H) -> bool) {
    // only the pictures take long: they are drawn in software, at up to 2560x1440
    let end = Instant::now() + Duration::from_secs(60);
    while Instant::now() < end {
        h.step();
        if pred(h) {
            h.run_steps(2);
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for: {what}\nvisible: {:#?}", all_texts(h));
}

fn bench_runs(h: &H) -> bool {
    app(h).services.tests.running().iter().any(|r| r.name.starts_with("Hypsi Bench"))
}

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

/// Starts a run of `mode` from the page.
fn start(h: &mut H, mode: &str, confirm: &str) {
    for label in [mode, "Run"] {
        h.get_by_role_and_label(Role::Button, label).scroll_to_me();
        h.run_steps(4);
        click(h, label);
    }
    click(h, confirm);
    until(h, "the run", |h| bench_runs(h) && button(h, "Stop").is_some());
}

/// No bar of the shell is on screen.
fn alone(h: &H) -> bool {
    h.query_by_label("Processes").is_none() && !has(h, "sampling 1 s") && button(h, "Start recording").is_none()
}

fn picture_rect(h: &H) -> egui::Rect {
    h.get_by_label_contains("Preview (").rect()
}

#[test]
fn the_buttons_lead_to_the_stage_and_back() {
    let home = Home::new(true);
    let mut h = open(&home);
    let small = picture_rect(&h);
    assert!(!alone(&h));
    assert_eq!(click(&mut h, "Expand"), NOTHING);
    assert_eq!(stage(&h), BenchStage::Expanded);
    assert!(alone(&h), "{:#?}", all_texts(&h));
    let big = picture_rect(&h);
    assert!(big.area() > 1.8 * small.area(), "{small:?} -> {big:?}");
    assert!((big.width() / big.height() - 16.0 / 9.0).abs() < 0.01, "{big:?}");
    assert_eq!(click(&mut h, "Full screen"), [true]);
    assert_eq!(stage(&h), FROM_EXPANDED);
    assert_eq!(click(&mut h, "Exit full screen"), [false]);
    assert_eq!(stage(&h), BenchStage::Expanded);
    assert_eq!(click(&mut h, "Back to the page"), NOTHING);
    assert_eq!(stage(&h), BenchStage::Page);
    assert!(!alone(&h));
    // from the page straight to full screen and back
    assert_eq!(click(&mut h, "Full screen"), [true]);
    assert_eq!(stage(&h), FROM_PAGE);
    assert!(alone(&h));
    assert_eq!(click(&mut h, "Back to the page"), [false]);
    assert_eq!(stage(&h), BenchStage::Page);
}

#[test]
fn f11_and_esc_go_one_step_at_a_time_and_a_dialog_comes_first() {
    let home = Home::new(true);
    let mut h = open(&home);
    assert_eq!(press(&mut h, Key::F11), [true]);
    assert_eq!(stage(&h), FROM_PAGE);
    assert_eq!(press(&mut h, Key::F11), [false]);
    assert_eq!(stage(&h), BenchStage::Page);
    press(&mut h, Key::F11);
    assert_eq!(press(&mut h, Key::Escape), [false], "from the page back to the page");
    assert_eq!(stage(&h), BenchStage::Page);

    click(&mut h, "Expand");
    press(&mut h, Key::F11);
    assert_eq!(stage(&h), FROM_EXPANDED);
    click(&mut h, "Run");
    h.get_by_label_contains("Run Hypsi Bench?");
    assert_eq!(press(&mut h, Key::Escape), NOTHING);
    assert!(h.query_by_label_contains("Run Hypsi Bench?").is_none(), "the dialog took it");
    assert_eq!(stage(&h), FROM_EXPANDED);
    // a button that has the focus does not
    button(&h, "Run").expect("run").focus();
    h.run_steps(2);
    assert_eq!(press(&mut h, Key::Escape), [false]);
    assert_eq!(stage(&h), BenchStage::Expanded);
    assert_eq!(press(&mut h, Key::Escape), NOTHING);
    assert_eq!(stage(&h), BenchStage::Page);
    // and there it does nothing more
    press(&mut h, Key::Escape);
    assert_eq!((stage(&h), app(&h).current_view()), (BenchStage::Page, ViewId::MooseBench));
}

#[test]
fn a_key_held_down_is_one_press() {
    let home = Home::new(true);
    let mut h = open(&home);
    click(&mut h, "Expand");
    press(&mut h, Key::F11);
    for _ in 0..5 {
        frame(&mut h, vec![key(Key::Escape, true, Modifiers::NONE)]);
    }
    assert_eq!(stage(&h), BenchStage::Expanded, "one step, however long it is held");
    frame(&mut h, vec![key(Key::Escape, false, Modifiers::NONE)]);
    for _ in 0..4 {
        frame(&mut h, vec![key(Key::F11, true, Modifiers::NONE)]);
    }
    assert_eq!(stage(&h), FROM_EXPANDED);
}

#[test]
fn f11_belongs_to_hypsi_bench_only() {
    let home = Home::new(true);
    let mut h = open(&home);
    h.state_mut().app.as_mut().expect("app").state.navigate(ViewId::Overview);
    h.run_steps(3);
    assert_eq!(press(&mut h, Key::F11), NOTHING);
    assert_eq!(stage(&h), BenchStage::Page);
}

#[test]
fn going_to_another_view_leaves_the_stage_and_the_full_screen() {
    let home = Home::new(true);
    let mut h = open(&home);
    for (n, full) in [(1, true), (2, false)] {
        press(&mut h, Key::F11);
        if !full {
            press(&mut h, Key::F11);
            click(&mut h, "Expand");
        }
        assert!(stage(&h).on());
        let k = if n == 1 { Key::Num1 } else { Key::Num3 };
        let mut asked = frame(&mut h, vec![key(k, true, Modifiers::COMMAND)]);
        asked.extend(frame(&mut h, vec![key(k, false, Modifiers::COMMAND)]));
        h.run_steps(3);
        assert_eq!(asked, if full { vec![false] } else { vec![] });
        assert_ne!(app(&h).current_view(), ViewId::MooseBench);
        assert!(!alone(&h), "the bars are back");
        h.state_mut().app.as_mut().expect("app").state.navigate(ViewId::MooseBench);
        h.run_steps(4);
        assert_eq!(stage(&h), BenchStage::Page, "it opens on its page");
    }
}

fn report(h: &mut H, full: bool) {
    h.input_mut().viewports.entry(ViewportId::ROOT).or_default().fullscreen = Some(full);
}

#[test]
fn full_screen_ended_by_the_window_system_is_followed() {
    let home = Home::new(true);
    let mut h = open(&home);
    report(&mut h, false);
    click(&mut h, "Expand");
    assert_eq!(press(&mut h, Key::F11), [true]);
    assert_eq!(stage(&h), FROM_EXPANDED, "the frames before the window has changed are no exit");
    report(&mut h, true);
    h.run_steps(8);
    assert_eq!(stage(&h), FROM_EXPANDED);
    report(&mut h, false);
    assert_eq!(frame(&mut h, vec![]), NOTHING);
    for _ in 0..12 {
        assert_eq!(frame(&mut h, vec![]), NOTHING, "it is not asked for again");
    }
    assert_eq!(stage(&h), BenchStage::Expanded);
}

#[test]
fn a_run_can_be_watched_and_stopped_on_the_stage_and_its_result_leads_to_the_card() {
    let home = Home::new(true);
    let mut h = open(&home);
    start(&mut h, "Stress", "Start stress test");
    click(&mut h, "Full screen");
    until(&mut h, "figures", |h| has(h, "ms per frame"));
    let picture = picture_rect(&h);
    for figure in ["FPS", "ms per frame"] {
        let r = h.get_all_by_label_contains(figure).next().expect("figure").rect();
        assert!(!picture.intersects(r), "{figure} is on the picture");
    }
    assert!(has(&h, "GPU"), "the temperature");
    // during a run nothing hides, however long nobody touches anything
    h.run_steps(40);
    assert_ne!(h.output().platform_output.cursor_icon, egui::CursorIcon::None);
    for label in ["Stop", "Exit full screen", "Back to the page"] {
        assert!(button(&h, label).is_some(), "{label}");
    }
    click(&mut h, "Stop");
    until(&mut h, "the end", |h| !bench_runs(h) && button(h, "Run").is_some());
    assert_eq!(stage(&h), FROM_PAGE, "the end of the run changes nothing about the stage");
    // one line, which waits for somebody to see it
    h.run_steps(40);
    assert!(has(&h, "Interrupted") && has(&h, "Average"), "{:#?}", all_texts(&h));
    assert_eq!(click(&mut h, "Show the result"), [false]);
    assert_eq!(stage(&h), BenchStage::Page);
    h.run_steps(8);
    let card = button(&h, "Save as baseline").expect("the card").rect();
    assert!(h.ctx.content_rect().contains_rect(card), "the result card is in sight: {card:?}");
}

#[test]
fn a_run_started_on_the_stage_asks_first_and_stays_there() {
    let home = Home::new(true);
    let mut h = open(&home);
    click(&mut h, "Expand");
    click(&mut h, "Run");
    h.get_by_label_contains("Run Hypsi Bench?");
    click(&mut h, "Start benchmark");
    until(&mut h, "the result", |h| has(h, "No errors detected"));
    assert_eq!(stage(&h), BenchStage::Expanded);
    assert!(has(&h, "1 % low"), "{:#?}", all_texts(&h));
    // the message about the end of the test is above the strip
    let toast = h.get_all_by_label_contains("Test finished: Hypsi Bench").next().expect("toast").rect();
    assert!(toast.max.y < button(&h, "Run").expect("run").rect().min.y);
}

#[test]
fn the_strip_of_an_idle_full_screen_hides_with_the_pointer_and_comes_back() {
    let home = Home::new(true);
    let mut h = open(&home);
    press(&mut h, Key::F11);
    let hidden = |h: &H| button(h, "Run").is_none();
    assert!(!hidden(&h), "it is there at first");
    // a frame of the harness is a quarter of a second
    h.run_steps(8);
    assert!(!hidden(&h));
    h.run_steps(12);
    assert!(hidden(&h));
    assert_eq!(h.output().platform_output.cursor_icon, egui::CursorIcon::None);
    let whole = h.ctx.content_rect();
    let picture = picture_rect(&h);
    assert!((picture.width() - whole.width()).abs() < 1.0, "{picture:?} in {whole:?}");

    // at once with the pointer, over the picture, which does not change size
    frame(&mut h, vec![Event::PointerMoved(egui::pos2(300.0, 200.0))]);
    frame(&mut h, vec![Event::PointerMoved(egui::pos2(310.0, 200.0))]);
    assert!(!hidden(&h));
    assert_ne!(h.output().platform_output.cursor_icon, egui::CursorIcon::None);
    assert_eq!(picture_rect(&h), picture);
    h.run_steps(20);
    assert!(hidden(&h));
    // and with a key; while the focus is in the strip it stays
    frame(&mut h, vec![key(Key::Tab, true, Modifiers::NONE)]);
    assert!(!hidden(&h));
    frame(&mut h, vec![key(Key::Tab, false, Modifiers::NONE)]);
    button(&h, "Back to the page").expect("button").focus();
    h.run_steps(30);
    assert!(!hidden(&h), "the keyboard is in it");
    // expanded in the window it never hides
    press(&mut h, Key::Escape);
    click(&mut h, "Expand");
    h.run_steps(30);
    assert!(!hidden(&h));
}

#[test]
fn after_a_run_the_page_scrolls_also_in_a_window_the_user_made_full_screen() {
    for full in [false, true] {
        let home = Home::new(true);
        let mut h = open(&home);
        report(&mut h, full);
        start(&mut h, "Stress", "Start stress test");
        click(&mut h, "Stop");
        until(&mut h, "the end", |h| !bench_runs(h) && button(h, "Run").is_some());
        h.run_steps(8);
        let card = |h: &H| button(h, "Save as baseline").expect("the card").rect().min.y;
        let shown = card(&h);
        frame(&mut h, vec![Event::PointerMoved(egui::pos2(576.0, 480.0))]);
        let wheel = Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, 4000.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        };
        frame(&mut h, vec![wheel]);
        h.run_steps(20);
        assert!(card(&h) > shown + 50.0, "full screen {full}: the card stays at {shown}");
    }
}

#[test]
fn the_result_is_in_sight_when_the_window_takes_its_time_to_leave_full_screen() {
    let home = Home::new(true);
    let mut h = open(&home);
    report(&mut h, false);
    h.step();
    start(&mut h, "Stress", "Start stress test");
    click(&mut h, "Full screen");
    report(&mut h, true);
    resize(&mut h, (2560.0, 1440.0), 100, ThemePreference::Dark);
    click(&mut h, "Stop");
    until(&mut h, "the end", |h| !bench_runs(h) && button(h, "Show the result").is_some());
    assert_eq!(click(&mut h, "Show the result"), [false]);
    // it still has the old size for some frames
    h.run_steps(3);
    report(&mut h, false);
    h.set_size(egui::vec2(1280.0, 800.0));
    h.run_steps(8);
    let card = button(&h, "Save as baseline").expect("the card").rect();
    assert!(h.ctx.content_rect().contains_rect(card), "{card:?}");
}

#[test]
fn a_window_that_was_full_screen_before_the_stage_stays_full_screen_after_it() {
    let home = Home::new(true);
    let mut h = open(&home);
    report(&mut h, true);
    h.run_steps(4);
    assert_eq!(press(&mut h, Key::F11), NOTHING);
    assert_eq!(stage(&h), FROM_PAGE);
    h.run_steps(12);
    assert_eq!(press(&mut h, Key::Escape), NOTHING);
    assert_eq!(stage(&h), BenchStage::Page);
}

#[test]
fn the_keyboard_stops_only_at_what_has_a_name() {
    use egui_kittest::kittest::{By, NodeT};
    let home = Home::new(true);
    let mut h = open(&home);
    press(&mut h, Key::F11);
    let mut stops = Vec::new();
    for _ in 0..5 {
        press(&mut h, Key::Tab);
        assert!(h.ctx.memory(|m| m.focused()).is_some());
        let focused = h.query_all(By::new()).find(|n| n.accesskit_node().is_focused());
        stops.push(focused.and_then(|n| n.accesskit_node().label()).unwrap_or_default());
    }
    assert!(stops.iter().all(|s| !s.is_empty()), "{stops:?}");
    assert!(stops.iter().any(|s| s == "Run") && stops.iter().any(|s| s == "Back to the page"), "{stops:?}");
}

const SIZES: [((f32, f32), u16); 10] = [
    ((480.0, 480.0), 100),
    ((480.0, 480.0), 200),
    ((640.0, 480.0), 100),
    ((800.0, 600.0), 100),
    ((1280.0, 800.0), 100),
    ((1280.0, 800.0), 200),
    ((1700.0, 700.0), 100),
    ((1920.0, 1080.0), 100),
    ((2560.0, 1440.0), 100),
    ((2560.0, 1440.0), 200),
];

/// Checks the stage now on screen at every size: nothing cut off or overlapping, the buttons `wanted` in sight.
fn check(h: &mut H, what: &str, wanted: &[&str]) {
    let mut failures = Vec::new();
    for ((w, ht), percent) in SIZES {
        for full in [false, true] {
            h.state_mut().app.as_mut().expect("app").state.bench_stage =
                if full { FROM_EXPANDED } else { BenchStage::Expanded };
            resize(h, (w, ht), percent, ThemePreference::Dark);
            // somebody is there
            frame(h, vec![Event::PointerMoved(egui::pos2(50.0, 40.0))]);
            frame(h, vec![Event::PointerMoved(egui::pos2(60.0, 40.0))]);
            let at = format!("{what} at {w}x{ht} {percent} % full {full}");
            let window = h.ctx.content_rect();
            // the strip of an idle full screen lies over the bottom of the picture on purpose, and over nothing else
            let picture = format!("{:?}", picture_rect(h));
            let on_purpose = |d: &str| full && !bench_runs(h) && d.starts_with("overlapping") && d.contains(&picture);
            for d in defects(h).into_iter().filter(|d| !on_purpose(d)) {
                failures.push(format!("{at}: {d}"));
            }
            for label in wanted {
                match button(h, label) {
                    None => failures.push(format!("{at}: no {label:?}")),
                    Some(b) if !window.contains_rect(b.rect()) => {
                        failures.push(format!("{at}: {label:?} at {:?} is outside {window:?}", b.rect()));
                    }
                    Some(_) => {}
                }
            }
            let p = picture_rect(h);
            if p.height() < 80.0 || !window.expand(0.5).contains_rect(p) {
                failures.push(format!("{at}: the picture is {p:?} in {window:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn the_idle_stage_fits_every_size() {
    let home = Home::new(true);
    let mut h = open(&home);
    check(&mut h, "idle", &["Run", "Back to the page"]);
}

#[test]
fn the_running_and_the_finished_stage_fit_every_size() {
    let home = Home::new(true);
    let mut h = open(&home);
    start(&mut h, "Stress", "Start stress test");
    click(&mut h, "Expand");
    until(&mut h, "figures", |h| has(h, "ms per frame"));
    check(&mut h, "running", &["Stop", "Back to the page"]);
    click(&mut h, "Stop");
    until(&mut h, "the end", |h| button(h, "Show the result").is_some());
    check(&mut h, "finished", &["Run", "Back to the page", "Show the result"]);
}

/// The page keeps its layout with the two new buttons in it.
#[test]
fn the_page_has_the_buttons_at_every_size() {
    let home = Home::new(true);
    let mut h = open(&home);
    for ((w, ht), percent) in SIZES {
        resize(&mut h, (w, ht), percent, ThemePreference::Dark);
        assert_eq!(defects(&h), Vec::<String>::new(), "{w}x{ht} {percent}");
        assert!(button(&h, "Expand").is_some() && button(&h, "Full screen").is_some(), "{w}x{ht} {percent}");
    }
}

/// Pictures to look at: `HYPSI_SHOTS=<dir> cargo test --test bench_stage pictures -- --ignored`.
#[test]
#[ignore = "writes pictures for a person to look at"]
fn pictures() {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::MooseBench);
    init.persist_settings = false;
    let mut h = picture_app(init);
    let sizes = [(480.0, 480.0), (800.0, 600.0), (1280.0, 800.0), (1920.0, 1080.0), (2560.0, 1440.0)];
    let shoot = |h: &mut H, name: &str| {
        for size in sizes {
            picture(h, name, size);
        }
    };
    shoot(&mut h, "page");
    h.state_mut().app.as_mut().expect("app").state.bench_stage = BenchStage::Expanded;
    shoot(&mut h, "expanded_idle");
    h.state_mut().app.as_mut().expect("app").state.bench_stage = BenchStage::Page;
    resize(&mut h, (1280.0, 800.0), 100, ThemePreference::Dark);
    start(&mut h, "Stress", "Start stress test");
    h.state_mut().app.as_mut().expect("app").state.bench_stage = BenchStage::Expanded;
    until(&mut h, "figures", |h| has(h, "ms per frame"));
    shoot(&mut h, "stage_running");
    click(&mut h, "Stop");
    until(&mut h, "the end", |h| button(h, "Show the result").is_some());
    shoot(&mut h, "stage_finished");
    h.state_mut().app.as_mut().expect("app").state.bench_stage = FROM_EXPANDED;
    resize(&mut h, (1920.0, 1080.0), 100, ThemePreference::Dark);
    frame(&mut h, vec![Event::PointerMoved(egui::pos2(50.0, 40.0))]);
    frame(&mut h, vec![Event::PointerMoved(egui::pos2(60.0, 40.0))]);
    let dir = std::env::var_os("HYPSI_SHOTS").map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    h.render().expect("render").save(dir.join("full_screen_overlay.png")).expect("save");
    h.run_steps(20);
    h.render().expect("render").save(dir.join("full_screen_bare.png")).expect("save");
    frame(&mut h, vec![Event::PointerMoved(egui::pos2(80.0, 60.0))]);
    h.run_steps(2);
    click(&mut h, "Exit full screen");
    click(&mut h, "Run");
    h.render().expect("render").save(dir.join("stage_dialog.png")).expect("save");
}
