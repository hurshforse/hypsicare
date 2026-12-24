//! Closing the window lets a held run go: no further frame releases it. A binary of its own, because the gate is
//! one for the process.

mod common;

use common::{Home, demo_init, settled};
use hypsicare_app::app::SURFACE_GATE;
use std::time::{Duration, Instant};

#[test]
fn shutting_down_releases_a_held_run() {
    let home = Home::new(true);
    let (init, _clock) = demo_init(&home);
    let mut h = settled(init);
    SURFACE_GATE.hold(Duration::from_secs(60));
    h.state_mut().app.as_mut().expect("app").shutdown();
    let start = Instant::now();
    SURFACE_GATE.pass(|| ());
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
}
