//! The GPU driver block on its three screens: package, update and last reset are shown with the standard
//! data-state wording, and "last reset" says that this build does not provide it.

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui_kittest::Harness;
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

type H = Harness<'static, Shell>;

fn open(view: ViewId) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(view);
    (settled(init), home)
}

fn wait_for(h: &mut H, what: &str, f: impl Fn(&[String]) -> bool) {
    let end = Instant::now() + Duration::from_secs(8);
    while !f(&all_texts(h)) {
        assert!(Instant::now() < end, "{what}: {:?}", all_texts(h));
        h.step();
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_overview_gpu_card_shows_package_update_and_last_reset() {
    let (mut h, _home) = open(ViewId::Overview);
    wait_for(&mut h, "the driver rows", |t| t.iter().any(|s| s.contains("demo-driver-kmod")));
    let t = all_texts(&h);
    for needle in ["Driver package", "Driver update", "Last driver reset"] {
        assert!(t.iter().any(|s| s.contains(needle)), "missing {needle}: {t:?}");
    }
    assert!(t.iter().any(|s| s.contains("an update is available")), "{t:?}");
    // the card shows the day and the boot (the whole line is its tooltip, and is in Moose Bench and Hardware)
    assert!(t.iter().any(|s| s.contains(" \u{b7} prev. boot") && s.len() <= 30), "{t:?}");
}

#[test]
fn moose_bench_names_the_driver_package_and_last_reset() {
    let (mut h, _home) = open(ViewId::MooseBench);
    wait_for(&mut h, "the driver line", |t| t.iter().any(|s| s.contains("demo-driver-kmod")));
    let t = all_texts(&h);
    let at = t.iter().position(|s| s == "last reset").expect("the last reset label");
    assert!(t[at..].iter().take(4).any(|s| s.contains("NVIDIA Xid error")), "the reset line follows it: {t:?}");
}

#[test]
fn a_headless_screenshot_waits_for_the_gpu_driver_lookup() {
    let (mut h, _home) = open(ViewId::Overview);
    assert!(h.state().settled(), "the demo data and the driver lookup have arrived");
    // a lookup that has not answered yet (a slow package manager) keeps the shell unsettled
    let (release, hold) = std::sync::mpsc::channel::<()>();
    {
        let app = h.state_mut().app.as_mut().expect("the application");
        let jobs = app.services.slow_jobs.clone();
        app.services.driver_facts.start(&jobs, "hold-driver-facts", move |_| {
            let _ = hold.recv_timeout(Duration::from_secs(20));
            Ok(Vec::new())
        });
    }
    assert!(!h.state().settled(), "settled while the GPU driver lookup still runs");
    release.send(()).expect("release the lookup");
    let end = Instant::now() + Duration::from_secs(8);
    while !h.state().settled() {
        assert!(Instant::now() < end, "never settled after the lookup answered");
        h.step();
        std::thread::sleep(Duration::from_millis(20));
    }
}
