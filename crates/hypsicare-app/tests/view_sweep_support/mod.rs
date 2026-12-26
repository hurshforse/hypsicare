//! The size sweep of `layout_sizes.rs`, for the states of Settings, Export and AI access that it does not reach
//! (other sections, wizard steps, a finished export, the folder chooser). The detector both use is here.
#![allow(dead_code)]

use egui_kittest::Harness;
use hypsicare_app::headless::{Shell, set_window_size};
use hypsicare_app::theme::{ThemePreference, UiScale};

pub(crate) type H = Harness<'static, Shell>;

// ---- the detector -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub(crate) struct Wid {
    layer: egui::LayerId,
    rect: egui::Rect,
    /// The part that is not clipped away (a scrolled-out widget has none vertically).
    shown: egui::Rect,
    interactive: bool,
}

/// Every visible widget and `Ui` of the last pass: the panels and, when open, the drawer and dialogs.
pub(crate) fn widgets(ctx: &egui::Context) -> Vec<Wid> {
    ctx.viewport(|v| {
        let mut out = Vec::new();
        for (layer, list) in v.prev_pass.widgets.layers() {
            if !matches!(layer.order, egui::Order::Background | egui::Order::Middle | egui::Order::Foreground) {
                continue;
            }
            for w in list {
                if w.visible {
                    out.push(Wid {
                        layer: *layer,
                        rect: w.rect,
                        shown: w.interact_rect,
                        interactive: w.sense.interactive(),
                    });
                }
            }
        }
        out
    })
}

/// egui's root `Ui` reaches 8 px past every edge of the window.
const EDGE_PAD: f32 = 8.0;
/// Containers and the frames or scroll areas inside them differ by a few pixels of margin; that is nesting.
const NEST_SLACK: f32 = 10.0;
/// Clipping up to this much is a frame stroke or a margin.
const CLIP_SLACK: f32 = 4.0;
const MIN_PANEL: (f32, f32) = (120.0, 40.0);

fn partly_overlap(a: egui::Rect, b: egui::Rect) -> bool {
    let o = a.intersect(b);
    o.width() > 2.0
        && o.height() > 2.0
        && !a.expand(NEST_SLACK).contains_rect(b)
        && !b.expand(NEST_SLACK).contains_rect(a)
}

/// What is wrong with a layout in a window `width` points wide.
pub(crate) fn defects_of(ws: &[Wid], width: f32) -> Vec<String> {
    let mut out = Vec::new();
    let mut by_size: Vec<&Wid> = ws.iter().collect();
    by_size.sort_by(|a, b| a.rect.area().total_cmp(&b.rect.area()));
    for w in by_size {
        if w.rect.width() <= 0.0 {
            continue;
        }
        // beyond the sides of the window: a page scrolls vertically, never sideways
        if w.rect.max.x > width + EDGE_PAD + 1.0 || w.rect.min.x < -EDGE_PAD - 1.0 {
            out.push(format!("outside the window: {:?}", w.rect));
        // cut off sideways by the panel, card or column it is in (vertical scrolling keeps the width)
        } else if w.shown.width() < w.rect.max.x.min(width) - w.rect.min.x.max(0.0) - CLIP_SLACK {
            out.push(format!(
                "cut off sideways: {:?} shows {:.0} of {:.0} wide",
                w.rect,
                w.shown.width(),
                w.rect.width()
            ));
        }
    }
    let big: Vec<&Wid> = ws
        .iter()
        .filter(|w| w.shown.is_positive() && w.shown.width() >= MIN_PANEL.0 && w.shown.height() >= MIN_PANEL.1)
        .collect();
    let small: Vec<&Wid> = ws
        .iter()
        .filter(|w| w.interactive && w.shown.is_positive() && w.shown.width() > 14.0 && w.shown.height() > 14.0)
        .collect();
    for (what, list) in [("areas", big), ("controls", small)] {
        for (a, x) in list.iter().enumerate() {
            for y in &list[a + 1..] {
                if x.layer == y.layer && partly_overlap(x.shown, y.shown) {
                    out.push(format!("overlapping {what} {:?} and {:?}", x.rect, y.rect));
                }
            }
        }
    }
    out
}

pub(crate) fn defects(h: &H) -> Vec<String> {
    defects_of(&widgets(&h.ctx), h.ctx.content_rect().width())
}

const SIZES: [(f32, f32); 7] = [
    (480.0, 480.0),
    (640.0, 800.0),
    (800.0, 600.0),
    (1100.0, 700.0),
    (1280.0, 800.0),
    (1920.0, 1080.0),
    (2560.0, 1440.0),
];

/// Every (size, scale, theme) a state is checked at.
fn cases() -> Vec<((f32, f32), u16, ThemePreference)> {
    let mut v = Vec::new();
    for theme in [ThemePreference::Dark, ThemePreference::Light] {
        v.extend(SIZES.iter().map(|s| (*s, 100, theme)));
        v.push(((1280.0, 800.0), 150, theme));
        v.push(((1280.0, 800.0), 200, theme));
    }
    // black differs from dark in colour only: a narrow and a usual size are enough
    v.push(((480.0, 480.0), 100, ThemePreference::Black));
    v.push(((1280.0, 800.0), 100, ThemePreference::Black));
    v
}

pub(crate) fn resize(h: &mut H, size: (f32, f32), percent: u16, theme: ThemePreference) {
    let s = &mut h.state_mut().app.as_mut().expect("app").state;
    s.scale_override = Some(UiScale::Percent(percent));
    s.theme_override = Some(theme);
    s.resolve_theme();
    h.run_steps(2);
    set_window_size(h, size);
    h.run_steps(8);
}

/// Checks the state now on screen at every size, and leaves the window at 1280x3000 so that the next control
/// to press is on screen.
pub(crate) fn sweep(h: &mut H, what: &str) {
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
    resize(h, (1280.0, 3000.0), 100, ThemePreference::Dark);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An application that can render (on the software adapter only), for the picture tests.
pub(crate) fn picture_app(init: hypsicare_app::app::AppInit) -> H {
    let mut h = hypsicare_app::headless::harness_lenient(init, (1280.0, 800.0), true);
    assert!(hypsicare_app::headless::settle(&mut h, std::time::Duration::from_secs(20)));
    h
}

/// Saves the window at `size` in every theme as `<HYPSI_SHOTS or target/ui-shots>/<name>_<w>x<h>_<theme>.png`.
pub(crate) fn picture(h: &mut H, name: &str, size: (f32, f32)) {
    let dir = std::env::var_os("HYPSI_SHOTS").map_or_else(
        || std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-shots"),
        std::path::PathBuf::from,
    );
    std::fs::create_dir_all(&dir).expect("dir");
    for (theme, tag) in
        [(ThemePreference::Dark, "dark"), (ThemePreference::Light, "light"), (ThemePreference::Black, "black")]
    {
        resize(h, size, 100, theme);
        let img = h.render().expect("render");
        img.save(dir.join(format!("{name}_{}x{}_{tag}.png", size.0, size.1))).expect("save");
    }
}
