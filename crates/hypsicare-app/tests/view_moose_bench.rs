//! Hypsi Bench, driven through the whole application with the demo backend: the idle screen, the
//! confirmation, a benchmark / stress / integrity run, the result card, Compare, Save as baseline and the
//! hand-off of the run to the recorder.

mod common;
mod view_sweep_support;

use common::{Home, NOW_MS, all_texts, demo_init};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::app::AppInit;
use hypsicare_app::headless::{Shell, render_view, settle};
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::recorder::{FakeRecorder, ForwardingTests};
use hypsicare_app::services::testctl::DemoTests;
use hypsicare_app::theme::ThemeKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

type H = Harness<'static, Shell>;

fn app(h: &H) -> &hypsicare_app::app::HypsicareApp {
    h.state().app.as_ref().expect("app")
}

/// Demo services whose runs are forwarded to `rec` (the stock helper wires the sink to its own recorder).
fn init_with_recorder(home: &Home, rec: Arc<FakeRecorder>) -> AppInit {
    let (mut init, _) = demo_init(home);
    let clock = ManualClock::new(NOW_MS);
    let mut parts = ServiceParts::demo(clock.as_clock());
    parts.recorder = rec.clone();
    parts.tests = Arc::new(ForwardingTests::new(Arc::new(DemoTests::new(clock.as_clock(), true)), rec));
    init.parts = Some(parts);
    init
}

fn open(mut init: AppInit) -> H {
    init.view = Some(ViewId::MooseBench);
    let mut h = hypsicare_app::headless::harness(init, (1280.0, 720.0), false);
    assert!(settle(&mut h, Duration::from_secs(10)), "the demo data did not arrive in time");
    h
}

/// Steps until `pred` holds (at most 10 s).
fn until(h: &mut H, what: &str, pred: impl Fn(&H) -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        h.step();
        if pred(h) {
            h.run_steps(2);
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for: {what}\nvisible: {:#?}", all_texts(h));
}

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

fn click_button(h: &mut H, label: &str) {
    let b = h.get_by_role_and_label(Role::Button, label);
    b.scroll_to_me();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, label).click();
    h.run_steps(3);
}

/// The Hypsi Bench runs among the tests that are running (the demo keeps a few of its own going).
fn moose_running(h: &H) -> Vec<hypsicare_app::services::testctl::RunningTest> {
    app(h).services.tests.running().iter().filter(|r| r.name.starts_with("Hypsi Bench")).cloned().collect()
}

fn moose_finished(h: &H) -> Vec<hypsicare_core::TestResult> {
    app(h).services.tests.finished().filter(|r| r.spec.name.starts_with("Hypsi Bench")).cloned().collect()
}

fn finished_count(h: &H) -> usize {
    moose_finished(h).len()
}

/// Presses Run and confirms.
fn run_confirmed(h: &mut H, confirm_label: &str) {
    click_button(h, "Run");
    h.get_by_label_contains("Run Hypsi Bench?");
    click_button(h, confirm_label);
}

/// Opens the collapsed "Customise" part, which holds the individual quality controls.
fn customise(h: &mut H) {
    h.get_by_label("Customise").scroll_to_me();
    h.run_steps(4);
    h.get_by_label("Customise").click();
    h.run_steps(8);
}

fn pick(h: &mut H, combo_label: &str, option: &str) {
    h.get_by_role_and_label(Role::ComboBox, combo_label).scroll_to_me();
    h.run_steps(8);
    h.get_by_role_and_label(Role::ComboBox, combo_label).click();
    h.run_steps(3);
    h.get_by_label(option).click();
    h.run_steps(3);
}

#[test]
fn the_idle_screen_shows_every_control_and_never_a_made_up_number() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    customise(&mut h);
    let texts = all_texts(&h);
    let joined = texts.join("\n");
    for needle in [
        "Hypsi Bench",
        "Mode",
        "Benchmark",
        "Stress",
        "Integrity pass",
        "720p",
        "1080p",
        "1440p",
        "4K",
        "8K",
        "Custom",
        "Strand density",
        "Feather mesh",
        "feather strands per frame",
        "Simulation",
        "Shadows",
        "Reflections",
        "Lighting quality",
        "Resolution",
        "MSAA",
        "Video memory",
        "Preview (STILL IMAGE)",
        "Not running",
    ] {
        assert!(
            joined.contains(needle) || joined.to_lowercase().contains(&needle.to_lowercase()),
            "missing {needle:?} in:\n{joined}"
        );
    }
    h.get_by_role_and_label(Role::Button, "Run");
    h.get_by_role_and_label(Role::Button, "Compare to\u{2026}");
    h.get_by_role_and_label(Role::Button, "Save as baseline");
    // The demo example card is labelled as synthetic.
    assert!(joined.contains("synthetic demo data"), "{joined}");
}

#[test]
fn a_preset_selects_its_settings_and_a_changed_setting_makes_it_custom() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    customise(&mut h);
    click_button(&mut h, "720p");
    assert!(has(&h, "Strand density: Low"), "{:#?}", all_texts(&h));
    click_button(&mut h, "4K");
    assert!(has(&h, "Strand density: Ultra"), "{:#?}", all_texts(&h));
    pick(&mut h, "MSAA: \u{d7}8", "\u{d7}2");
    assert!(has(&h, "MSAA: \u{d7}2"), "{:#?}", all_texts(&h));
    assert!(has(&h, "Custom"));
}

#[test]
fn the_quality_controls_start_collapsed_and_picking_custom_opens_them() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    assert!(!has(&h, "Strand density"), "{:#?}", all_texts(&h));
    click_button(&mut h, "Custom");
    h.run_steps(8);
    assert!(has(&h, "Strand density"), "{:#?}", all_texts(&h));
}

#[test]
fn run_asks_first_and_cancel_starts_nothing() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "Run");
    // The dialog names the action and says it needs no password.
    h.get_by_label_contains("Run Hypsi Bench?");
    assert!(has(&h, "No password prompt follows"), "{:#?}", all_texts(&h));
    assert!(moose_running(&h).is_empty(), "nothing runs before the answer");
    click_button(&mut h, "Cancel");
    std::thread::sleep(Duration::from_millis(100));
    h.run_steps(4);
    assert!(moose_running(&h).is_empty());
    assert_eq!(finished_count(&h), 0);
    h.get_by_role_and_label(Role::Button, "Run");
}

#[test]
fn a_benchmark_runs_through_the_shared_runner_and_ends_in_a_result_card() {
    let home = Home::new(true);
    let rec = Arc::new(FakeRecorder::recording(1_797_735_000_000));
    let mut h = open(init_with_recorder(&home, rec.clone()));
    run_confirmed(&mut h, "Start benchmark");
    // all at one moment: on a busy computer the short demo run can end within the next few frames
    until(&mut h, "one Hypsi Bench run with a Stop button", |h| {
        let running = moose_running(h);
        running.len() == 1
            && running[0].name.starts_with("Hypsi Bench")
            && h.query_by_role_and_label(Role::Button, "Stop").is_some()
    });
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    until(&mut h, "the card shows the run", |h| has(h, "Run") && has(h, "Average FPS"));
    let r = moose_finished(&h).remove(0);
    assert!(r.spec.name.starts_with("Hypsi Bench"));
    assert!(has(&h, "Device lost: none reported"), "{:#?}", all_texts(&h));
    assert!(has(&h, "Integrity pass: identical"), "{:#?}", all_texts(&h));
    h.get_by_role_and_label(Role::Button, "Run");
    // The recorder link got the start and the end of the run.
    let calls = rec.calls();
    assert!(calls.iter().any(|c| c.starts_with("test_record: TestStarted")), "{calls:?}");
    assert!(calls.iter().any(|c| c.starts_with("test_record: TestFinished")), "{calls:?}");
}

#[test]
fn stop_interrupts_a_stress_run_and_the_card_says_so() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "Stress");
    run_confirmed(&mut h, "Start stress test");
    until(&mut h, "the stress run shows as running", |h| !moose_running(h).is_empty());
    click_button(&mut h, "Stop");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    let r = moose_finished(&h).remove(0);
    assert!(matches!(r.verdict, hypsicare_core::Verdict::Interrupted { .. }), "{:?}", r.verdict);
    until(&mut h, "the card shows the verdict", |h| has(h, "Interrupted"));
}

#[test]
fn load_transitions_can_lose_the_device_and_the_card_reports_it() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "Stress");
    h.get_by_label_contains("Load transitions").click();
    h.run_steps(3);
    run_confirmed(&mut h, "Start stress test");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    until(&mut h, "the card reports the lost device", |h| has(h, "Device lost") && !has(h, "Device lost: none"));
}

#[test]
fn the_integrity_pass_reports_a_suspected_finding() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "Integrity pass");
    run_confirmed(&mut h, "Start integrity pass");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    until(&mut h, "the finding is on the card", |h| has(h, "Suspected"));
    assert!(has(&h, "pixels differ"), "{:#?}", all_texts(&h));
}

#[test]
fn settings_that_do_not_fit_end_as_a_failed_run_with_the_reason() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "4K");
    run_confirmed(&mut h, "Start benchmark");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    let r = moose_finished(&h).remove(0);
    assert!(matches!(r.verdict, hypsicare_core::Verdict::Failed { .. }), "{:?}", r.verdict);
    until(&mut h, "the reason is on the card", |h| has(h, "video memory"));
}

#[test]
fn without_a_graphics_window_the_run_button_is_off_and_says_why() {
    let home = Home::new(true);
    let h = open(common::realistic_init(&home, "worker"));
    let node = h.get_by_role_and_label(Role::Button, "Run");
    assert!(node.accesskit_node().is_disabled(), "Run must be disabled when no graphics device is available");
    let texts = all_texts(&h).join("\n");
    assert!(texts.contains("graphics device") || texts.contains("window"), "{texts}");
    assert!(!texts.contains("synthetic demo data"), "no demo card outside demo mode");
}

#[test]
fn every_state_of_the_page_fits_every_size() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    customise(&mut h);
    view_sweep_support::sweep(&mut h, "customise open");
    click_button(&mut h, "Stress");
    view_sweep_support::sweep(&mut h, "stress selected");
    run_confirmed(&mut h, "Start stress test");
    until(&mut h, "the stress run shows as running", |h| !moose_running(h).is_empty());
    view_sweep_support::sweep(&mut h, "running");
    click_button(&mut h, "Stop");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    view_sweep_support::sweep(&mut h, "finished");
}

/// Turns the mouse wheel over the middle of the page until nothing more can scroll.
fn scroll_to_the_end(h: &mut H) {
    let at = h.ctx.content_rect().center();
    h.hover_at(at);
    for _ in 0..12 {
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -600.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(4);
    }
}

fn button_is_on_screen(h: &H, label: &str) {
    let r = h.get_by_role_and_label(Role::Button, label).rect();
    let window = h.ctx.content_rect();
    assert!(window.contains_rect(r), "{label}: {r:?} outside {window:?}");
}

/// Stop (or Run) stays on screen in the smallest window, wherever the page is scrolled to.
#[test]
fn run_is_in_reach_in_a_small_window() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    hypsicare_app::headless::set_window_size(&mut h, (480.0, 480.0));
    h.run_steps(8);
    button_is_on_screen(&h, "Run");
    scroll_to_the_end(&mut h);
    button_is_on_screen(&h, "Run");

    hypsicare_app::headless::set_window_size(&mut h, (1280.0, 800.0));
    click_button(&mut h, "Stress");
    run_confirmed(&mut h, "Start stress test");
    until(&mut h, "the stress run shows as running", |h| !moose_running(h).is_empty());
    hypsicare_app::headless::set_window_size(&mut h, (480.0, 480.0));
    h.run_steps(8);
    scroll_to_the_end(&mut h);
    button_is_on_screen(&h, "Stop");
    click_button(&mut h, "Stop");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
}

/// In a wide window the end of a run scrolls to its result; Run stays where it is and the "Test finished"
/// message leaves the result's buttons free.
#[test]
fn a_finished_run_keeps_run_in_reach_and_its_message_off_the_result_buttons() {
    for size in [(1920.0, 1040.0), (1280.0, 720.0)] {
        let home = Home::new(true);
        let (init, _clock) = demo_init(&home);
        let mut h = open(init);
        hypsicare_app::headless::set_window_size(&mut h, size);
        h.run_steps(8);
        run_confirmed(&mut h, "Start benchmark");
        until(&mut h, "the run finished", |h| finished_count(h) == 1);
        until(&mut h, "the card shows the run", |h| has(h, "Average FPS"));
        h.run_steps(6);
        if size.0 > 1600.0 {
            let message =
                h.query_all_by_label_contains("Test finished:").map(|n| n.rect()).next().expect("the message");
            for label in ["Compare to\u{2026}", "Save as baseline"] {
                let button = h.get_by_role_and_label(Role::Button, label).rect();
                assert!(!button.intersects(message), "{size:?}: {label} {button:?} under {message:?}");
            }
        }
        h.run_steps(30);
        button_is_on_screen(&h, "Run");
    }
}

#[test]
fn a_stress_run_warns_about_a_moved_view_before_it_starts() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    for (mode, confirm) in [("Benchmark", "Start benchmark"), ("Stress", "Start stress test")] {
        click_button(&mut h, mode);
        assert!(has(&h, "Leave the picture still during the run"), "{mode}: {:#?}", all_texts(&h));
        click_button(&mut h, "Run");
        h.get_by_role_and_label(Role::Button, confirm);
        assert!(has(&h, "makes this run's frame rates not comparable"), "{mode}: {:#?}", all_texts(&h));
        click_button(&mut h, "Cancel");
    }
}

/// The read-out and the whole sensor strip are on screen under the picture while a test heats the GPU.
#[test]
fn the_sensors_are_on_screen_during_a_run() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "Stress");
    run_confirmed(&mut h, "Start stress test");
    until(&mut h, "the stress run shows as running", |h| !moose_running(h).is_empty());
    for size in [(1280.0, 800.0), (1920.0, 1080.0), (2560.0, 1440.0)] {
        hypsicare_app::headless::set_window_size(&mut h, size);
        h.run_steps(12);
        // above the status bar
        let bottom = h.ctx.content_rect().max.y - 30.0;
        for label in ["FPS", "Frame time", "Temperature", "memory", "fan"] {
            // the result card further down has a frame time too
            let r = h.get_all_by_label(label).next().expect(label).rect();
            assert!(r.max.y <= bottom, "{size:?}: {label} at {r:?}, below {bottom}");
        }
        assert!(h.query_by_label("GPU temperature").is_none(), "{size:?}: the temperature is shown once");
    }
    click_button(&mut h, "Stop");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
}

#[test]
fn a_wide_short_window_keeps_a_picture_worth_looking_at() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    // the wide layout and, for the middle one, the one-column layout, which has its header above the picture
    for (size, percent, least) in
        [((2560.0, 700.0), 200, 160.0), ((1920.0, 700.0), 200, 120.0), ((1280.0, 480.0), 100, 160.0)]
    {
        view_sweep_support::resize(&mut h, size, percent, hypsicare_app::theme::ThemePreference::Dark);
        let r = h.get_by_label_contains("Preview (").rect();
        assert!(r.height() >= least, "{size:?} at {percent} %: {r:?}");
    }
}

/// The longest verdicts: a run that could not start and a lost device.
#[test]
fn failed_runs_fit_every_size() {
    for lose_device in [false, true] {
        let home = Home::new(true);
        let (init, _clock) = demo_init(&home);
        let mut h = open(init);
        if lose_device {
            click_button(&mut h, "Stress");
            h.get_by_label_contains("Load transitions").click();
            h.run_steps(3);
            run_confirmed(&mut h, "Start stress test");
        } else {
            click_button(&mut h, "4K");
            run_confirmed(&mut h, "Start benchmark");
        }
        until(&mut h, "the run finished", |h| finished_count(h) == 1);
        view_sweep_support::sweep(&mut h, if lose_device { "device lost" } else { "failed" });
    }
}

#[test]
fn compare_opens_results() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    // the demo's own example is in no store: there is nothing to compare
    assert!(h.get_by_role_and_label(Role::Button, "Compare to\u{2026}").accesskit_node().is_disabled());
    run_confirmed(&mut h, "Start benchmark");
    until(&mut h, "the run finished", |h| finished_count(h) == 1);
    h.run_steps(4);
    click_button(&mut h, "Compare to\u{2026}");
    assert_eq!(app(&h).current_view(), ViewId::Results);
}

/// Run is the main button and as high as Stop, and nothing in its column moves when a run starts.
#[test]
fn a_run_moves_neither_the_settings_nor_the_readings() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    for size in [(1280.0, 800.0), (1920.0, 1080.0)] {
        hypsicare_app::headless::set_window_size(&mut h, size);
        h.run_steps(8);
        click_button(&mut h, "Stress");
        h.run_steps(8);
        let button = |h: &H, name| h.get_by_role_and_label(Role::Button, name).rect();
        let left =
            |h: &H| ["FPS", "1 % low", "Frame time"].map(|l| h.get_all_by_label(l).next().expect(l).rect().min.x);
        let (run, mode, cells) = (button(&h, "Run"), h.get_by_label("Mode").rect(), left(&h));
        assert!((run.height() - hypsicare_app::theme::MAIN_BUTTON_HEIGHT).abs() < 0.5, "{size:?}: {run:?}");
        run_confirmed(&mut h, "Start stress test");
        until(&mut h, "the stress run shows as running", |h| !moose_running(h).is_empty());
        until(&mut h, "the figures", |h| h.query_all_by_label_contains(" ms").next().is_some());
        h.run_steps(6);
        assert_eq!(button(&h, "Stop"), run, "{size:?}");
        assert_eq!(h.get_by_label("Mode").rect(), mode, "{size:?}: the column moved");
        assert_eq!(left(&h), cells, "{size:?}: the readings moved");
        let before = finished_count(&h);
        click_button(&mut h, "Stop");
        until(&mut h, "the run finished", |h| finished_count(h) == before + 1);
        h.run_steps(8);
    }
}

/// The integrity pass has its own frame: neither the options nor the question before it describe another one.
#[test]
fn the_integrity_pass_names_no_setting_that_does_not_apply() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    let own = "Always renders one 480\u{d7}270 frame, twice.";
    assert!(has(&h, "feather strands per frame") && !has(&h, own));
    click_button(&mut h, "Integrity pass");
    assert!(has(&h, own) && !has(&h, "feather strands per frame"), "{:#?}", all_texts(&h));
    assert!(h.get_by_role_and_label(Role::Button, "1080p").accesskit_node().is_disabled());
    assert!(has(&h, "Integrity pass \u{b7} one small frame, twice"));
    // of all texts, only the example result below the question speaks of a density
    let density = |h: &H| all_texts(h).iter().filter(|t| t.contains("strand density")).count();
    let before = density(&h);
    click_button(&mut h, "Run");
    h.get_by_role_and_label(Role::Button, "Start integrity pass");
    assert!(has(&h, own) && density(&h) <= before, "{:#?}", all_texts(&h));
    click_button(&mut h, "Cancel");
}

#[test]
fn save_as_baseline_annotates_the_recording_once() {
    let home = Home::new(true);
    let rec = Arc::new(FakeRecorder::recording(1_797_735_000_000));
    let mut h = open(init_with_recorder(&home, rec.clone()));
    click_button(&mut h, "Save as baseline");
    h.run_steps(3);
    let notes: Vec<String> = rec.calls().into_iter().filter(|c| c.starts_with("annotate: baseline:")).collect();
    assert_eq!(notes.len(), 1, "{:?}", rec.calls());
    assert!(notes[0].contains("fps"), "{notes:?}");
    assert!(has(&h, "Baseline saved"));
    // The button is now disabled: a second press adds nothing.
    h.get_by_role_and_label(Role::Button, "Baseline saved").click();
    h.run_steps(3);
    assert_eq!(rec.calls().iter().filter(|c| c.starts_with("annotate: baseline:")).count(), 1);
}

#[test]
fn the_view_renders_a_real_picture_in_both_themes() {
    for theme in [ThemeKind::Dark, ThemeKind::Light] {
        let home = Home::new(true);
        let (init, _clock) = demo_init(&home);
        let img = match render_view(init, ViewId::MooseBench, (1280, 720), Some(theme)) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("no software adapter, skipping the render check: {e}");
                return;
            }
        };
        assert_eq!((img.width(), img.height()), (1280, 720));
        let distinct: std::collections::HashSet<[u8; 4]> = img.pixels().step_by(7).map(|p| p.0).collect();
        assert!(distinct.len() > 40, "{theme:?}: the render is nearly blank ({} colours)", distinct.len());
        // Look for a substantial area of green plumage in the preview, in either theme.
        let green = img
            .enumerate_pixels()
            .filter(|(x, y, p)| {
                let [r, g, b, _] = p.0.map(i16::from);
                *x > 250 && *x < 920 && *y > 120 && *y < 550 && g > r + 32 && g > b + 10
            })
            .count();
        assert!(green > 1500, "{theme:?}: only {green} plumage pixels");
    }
}

/// Writes screenshots of the running and the finished state when `HYPSICARE_SHOT_DIR` is set (a look-and-fix
/// aid; the `--screenshot` command only reaches the idle screen).
#[test]
fn screenshots_of_run_states_when_asked() {
    let Some(dir) = std::env::var_os("HYPSICARE_SHOT_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("shot dir");
    for (theme, name) in [(ThemeKind::Dark, "dark"), (ThemeKind::Light, "light")] {
        let home = Home::new(true);
        let (mut init, _clock) = demo_init(&home);
        init.view = Some(ViewId::MooseBench);
        init.theme = Some(theme);
        init.persist_settings = false;
        let mut h = hypsicare_app::headless::harness_lenient(init, (1280.0, 720.0), true);
        settle(&mut h, Duration::from_secs(8));
        click_button(&mut h, "Run");
        h.get_by_label_contains("Run Hypsi Bench?");
        h.render().expect("render").save(dir.join(format!("moose-bench-confirm-{name}.png"))).expect("save");
        click_button(&mut h, "Start benchmark");
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end && !moose_running(&h).iter().any(|r| r.fraction.unwrap_or(0.0) > 0.4) {
            h.step();
            std::thread::sleep(Duration::from_millis(20));
        }
        h.run_steps(2);
        h.render().expect("render").save(dir.join(format!("moose-bench-running-{name}.png"))).expect("save");
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end && finished_count(&h) == 0 {
            h.step();
            std::thread::sleep(Duration::from_millis(20));
        }
        h.run_steps(6);
        h.render().expect("render").save(dir.join(format!("moose-bench-result-{name}.png"))).expect("save");
        click_button(&mut h, "Stress");
        run_confirmed(&mut h, "Start stress test");
        until(&mut h, "running", |h| !moose_running(h).is_empty());
        for (w, ht) in [(480.0, 480.0), (800.0, 600.0), (1280.0, 800.0), (2560.0, 1440.0)] {
            hypsicare_app::headless::set_window_size(&mut h, (w, ht));
            h.run_steps(8);
            let file = format!("moose-bench-running-{w}x{ht}-{name}.png");
            h.render().expect("render").save(dir.join(file)).expect("save");
        }
        click_button(&mut h, "Stop");
        if let Some(a) = h.state_mut().app.as_mut() {
            a.shutdown();
        }
    }
}
