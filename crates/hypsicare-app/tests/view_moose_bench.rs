//! Hypsi Bench, driven through the whole application with the demo backend: the idle screen, the
//! confirmation, a benchmark / stress / integrity run, the result card, Compare, Save as baseline and the
//! hand-off of the run to the recorder.

mod common;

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

fn pick(h: &mut H, combo_label: &str, option: &str) {
    h.get_by_role_and_label(Role::ComboBox, combo_label).click();
    h.run_steps(3);
    h.get_by_label(option).click();
    h.run_steps(3);
}

#[test]
fn the_idle_screen_shows_every_control_and_never_a_made_up_number() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let h = open(init);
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
        "Preview (PLACEHOLDER)",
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
    click_button(&mut h, "720p");
    assert!(has(&h, "Strand density: Low"), "{:#?}", all_texts(&h));
    click_button(&mut h, "4K");
    assert!(has(&h, "Strand density: Ultra"), "{:#?}", all_texts(&h));
    pick(&mut h, "MSAA: \u{d7}8", "\u{d7}2");
    assert!(has(&h, "MSAA: \u{d7}2"), "{:#?}", all_texts(&h));
    assert!(has(&h, "Custom"));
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
    until(&mut h, "the run shows as running", |h| !moose_running(h).is_empty());
    let running = moose_running(&h);
    assert_eq!(running.len(), 1);
    assert!(running[0].name.starts_with("Hypsi Bench"), "{}", running[0].name);
    h.get_by_role_and_label(Role::Button, "Stop");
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
fn compare_opens_results() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = open(init);
    click_button(&mut h, "Compare to\u{2026}");
    assert_eq!(app(&h).current_view(), ViewId::Results);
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
        if let Some(a) = h.state_mut().app.as_mut() {
            a.shutdown();
        }
    }
}
