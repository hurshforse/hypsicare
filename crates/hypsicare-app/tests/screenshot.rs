//! The offscreen render path: a window-less software render of the Overview in both themes, and the real
//! `--screenshot` command line with no display server in its environment.

mod common;

use common::{Home, demo_init};
use hypsicare_app::headless::render_view;
use hypsicare_app::nav::ViewId;
use hypsicare_app::theme::{Theme, ThemeKind};
use std::process::Command;

fn near(a: [u8; 4], c: egui::Color32) -> bool {
    let d = |x: u8, y: u8| i16::from(x).abs_diff(i16::from(y));
    d(a[0], c.r()) <= 6 && d(a[1], c.g()) <= 6 && d(a[2], c.b()) <= 6
}

#[test]
fn overview_renders_non_blank_with_the_accent_colour_in_both_themes() {
    for kind in [ThemeKind::Dark, ThemeKind::Light] {
        let home = Home::new(true);
        let (init, _clock) = demo_init(&home);
        let img = render_view(init, ViewId::Overview, (1280, 720), Some(kind)).expect("software render");
        assert_eq!((img.width(), img.height()), (1280, 720));
        let th = Theme::of(kind);
        let mut distinct = std::collections::HashSet::new();
        let mut accent = 0usize;
        let mut background = 0usize;
        for p in img.pixels() {
            distinct.insert(p.0);
            accent += usize::from(near(p.0, th.tokens.accent));
            background += usize::from(near(p.0, th.tokens.bg_window));
        }
        assert!(distinct.len() > 200, "{kind:?}: only {} distinct colours, the image is nearly blank", distinct.len());
        assert!(accent > 20, "{kind:?}: the accent colour appears in {accent} pixels");
        assert!(background > 10_000, "{kind:?}: the window background is missing ({background} pixels)");
    }
}

#[test]
fn the_screenshot_command_writes_a_png_without_a_display() {
    let home = Home::new(true);
    let out = home.dir.path().join("shots").join("overview.png");
    let status = Command::new(env!("CARGO_BIN_EXE_hypsicare"))
        .args(["--demo", "--theme", "dark", "--home"])
        .arg(home.dir.path())
        .args(["--screenshot", "overview"])
        .arg(&out)
        .arg("800x600")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("LP_NUM_THREADS", "2")
        .status()
        .expect("run hypsicare");
    assert!(status.success());
    let img = image::open(&out).expect("png").to_rgba8();
    assert_eq!((img.width(), img.height()), (800, 600));
}

#[test]
fn bad_arguments_exit_with_status_two_and_a_message() {
    let o = Command::new(env!("CARGO_BIN_EXE_hypsicare")).args(["--view", "nope"]).output().expect("run");
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown view"));
    let v = Command::new(env!("CARGO_BIN_EXE_hypsicare")).arg("--version").output().expect("run");
    assert!(String::from_utf8_lossy(&v.stdout).starts_with("hypsicare "));
}
