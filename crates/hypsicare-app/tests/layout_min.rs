//! Layout at 1100x700, once the minimum window size (the minimum is now 480x480, covered by
//! `layout_sizes.rs`): in Network, Storage, Devices and Board no widget lies
//! outside the window and no two widgets of different panels overlap.

mod common;

use common::{Home, demo_init, settled};
use egui_kittest::Harness;
use hypsicare_app::headless::Shell;
use hypsicare_app::nav::ViewId;

type H = Harness<'static, Shell>;

const W: f64 = 1100.0;
const H_: f64 = 700.0;

fn open(view: ViewId) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(view);
    let mut h = settled(init);
    h.set_size(egui::vec2(W as f32, H_ as f32));
    h.run_steps(12);
    (h, home)
}

#[derive(Debug, Clone)]
struct Wid {
    rect: egui::Rect,
    /// The part that is not clipped away (a scrolled-out widget has none).
    shown: egui::Rect,
    interactive: bool,
}

fn widgets(h: &H) -> Vec<Wid> {
    widgets_all(h, false)
}

/// Every widget and every `Ui` of the main layers as the last pass laid it out.
fn widgets_all(h: &H, all: bool) -> Vec<Wid> {
    h.ctx.viewport(|v| {
        let mut out = Vec::new();
        for (layer, list) in v.prev_pass.widgets.layers() {
            if !matches!(layer.order, egui::Order::Background | egui::Order::Middle) {
                continue;
            }
            for w in list {
                if w.visible && (w.interact_rect.is_positive() || all) {
                    out.push(Wid { rect: w.rect, shown: w.interact_rect, interactive: w.sense.interactive() });
                }
            }
        }
        out
    })
}

/// Containers and the frames or scroll areas inside them differ by a few pixels of margin; that is nesting.
/// egui's root `Ui` reaches 8 px past every edge of the window.
const EDGE_PAD: f32 = 8.0;

const NEST_SLACK: f32 = 10.0;

/// Whether `a` and `b` cover each other partly: they share more than two pixels both ways and neither lies
/// inside the other (a card inside a page, a label inside a card are nesting, not overlap).
fn partly_overlap(a: egui::Rect, b: egui::Rect) -> bool {
    let o = a.intersect(b);
    o.width() > 2.0
        && o.height() > 2.0
        && !a.expand(NEST_SLACK).contains_rect(b)
        && !b.expand(NEST_SLACK).contains_rect(a)
}

const MIN_PANEL: (f32, f32) = (120.0, 40.0);

/// What is wrong with the layout of `h`: text or controls that lie beyond the window's edges (a page
/// scrolls vertically, never sideways), and two large areas (panels, cards) of different branches that
/// cover each other. Scroll bars float over their content by design and are left out.
fn defects(h: &H) -> Vec<String> {
    let mut out = Vec::new();
    let ws = widgets(h);
    // wider than the window and clipped by the window itself (not by a scroll area of its own)
    for w in &ws {
        if w.rect.max.x > W as f32 + EDGE_PAD + 1.0 && w.shown.max.x >= W as f32 - 1.0 {
            out.push(format!("wider than the window: {:?} (right edge {:.0})", w.rect, w.rect.max.x));
        }
    }
    let big: Vec<&Wid> = ws
        .iter()
        .filter(|w| w.shown.min.x >= 196.0 && w.shown.width() >= MIN_PANEL.0 && w.shown.height() >= MIN_PANEL.1)
        .collect();
    for (a, x) in big.iter().enumerate() {
        for y in &big[a + 1..] {
            if partly_overlap(x.shown, y.shown) {
                out.push(format!("overlapping areas {:?} and {:?}", x.rect, y.rect));
            }
        }
    }
    let small: Vec<&Wid> = ws
        .iter()
        .filter(|w| w.interactive && w.shown.min.x >= 196.0 && w.shown.width() > 14.0 && w.shown.height() > 14.0)
        .collect();
    for (a, x) in small.iter().enumerate() {
        for y in &small[a + 1..] {
            if partly_overlap(x.shown, y.shown) {
                out.push(format!("overlapping controls {:?} and {:?}", x.rect, y.rect));
            }
        }
    }
    out
}

fn check(view: ViewId) {
    let (h, _home) = open(view);
    assert!(widgets(&h).len() > 60, "{view:?}: the page did not draw");
    let d = defects(&h);
    assert!(d.is_empty(), "{view:?} at {W}x{H_}: {} defect(s):\n{}", d.len(), d.join("\n"));
}

#[test]
fn network_fits_the_minimum_window() {
    check(ViewId::Network);
}

#[test]
fn storage_fits_the_minimum_window() {
    check(ViewId::Storage);
}

#[test]
fn devices_fits_the_minimum_window() {
    check(ViewId::Devices);
}

#[test]
fn board_fits_the_minimum_window() {
    check(ViewId::Board);
}

/// Regression: a long driver package or reset line made the GPU card wider than its column and pushed the
/// Network card off the page.
#[test]
fn overview_fits_the_minimum_window_with_long_driver_lines() {
    check(ViewId::Overview);
}

#[test]
fn the_detector_tells_overlap_from_nesting() {
    let r = |x0: f32, y0: f32, x1: f32, y1: f32| egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
    assert!(partly_overlap(r(0.0, 0.0, 100.0, 100.0), r(50.0, 50.0, 200.0, 200.0)), "two cards that overlap");
    assert!(!partly_overlap(r(0.0, 0.0, 100.0, 100.0), r(10.0, 10.0, 50.0, 50.0)), "a label inside a card");
    assert!(!partly_overlap(r(0.0, 0.0, 100.0, 100.0), r(100.0, 0.0, 200.0, 100.0)), "neighbours");
    assert!(!partly_overlap(r(0.0, 0.0, 100.0, 100.0), r(-6.0, 4.0, 90.0, 104.0)), "a frame inside its margin");
}

/// Regression: the GPU card has the driver rows and was taller than its neighbours, so a row of cards ended
/// ragged. Every card of a row ends at the same y, at the minimum window and at a wide one.
#[test]
fn the_cards_of_an_overview_row_are_equally_tall() {
    use egui::accesskit::Role;
    use egui_kittest::kittest::{NodeT, Queryable};
    for (w, hgt) in [(1100.0_f32, 700.0_f32), (1600.0, 900.0)] {
        let (mut h, _home) = open(ViewId::Overview);
        h.set_size(egui::vec2(w, hgt));
        h.run_steps(12);
        let bottom = |name: &str| {
            let n = h.get_by_role_and_label(Role::Button, name);
            let b = n.accesskit_node().bounding_box().expect("laid out");
            (b.y0, b.y1)
        };
        for row in [
            ["CPU card", "GPU card", "Memory card, used"],
            ["VRAM card, used", "Disk card, busy time", "Network card, download"],
        ] {
            let r: Vec<(f64, f64)> = row.iter().map(|n| bottom(n)).collect();
            for x in &r {
                assert!((x.0 - r[0].0).abs() < 1.0, "{row:?} start at different heights: {r:?}");
                assert!((x.1 - r[0].1).abs() < 1.0, "{row:?} end at different heights: {r:?} at {w}x{hgt}");
            }
        }
    }
}
