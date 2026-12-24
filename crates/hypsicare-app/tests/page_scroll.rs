//! Every page has its own scroll position: scrolling one down must not open another one scrolled.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;

use common::{Home, demo_init, settled};
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use hypsicare_app::headless::{Shell, set_window_size};
use hypsicare_app::nav::ViewId;

type H = Harness<'static, Shell>;

fn go(h: &mut H, view: ViewId) {
    h.state_mut().app.as_mut().expect("app").state.navigate(view);
    h.run_steps(8);
}

/// Where the page's title is drawn, if the page has one.
fn title_y(h: &H, view: ViewId) -> Option<f64> {
    h.query_all(By::new().label(view.title()).predicate(|n| n.role() == egui::accesskit::Role::Label))
        .filter_map(|n| n.accesskit_node().bounding_box().map(|b| b.y0))
        .min_by(f64::total_cmp)
}

#[test]
fn a_scrolled_page_does_not_scroll_the_others() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = settled(init);
    set_window_size(&mut h, (1000.0, 560.0));
    let fresh: Vec<(ViewId, f64)> = ViewId::ALL
        .iter()
        .filter_map(|v| {
            go(&mut h, *v);
            title_y(&h, *v).map(|y| (*v, y))
        })
        .collect();
    assert!(fresh.len() >= 12, "{fresh:?}");
    let mut wrong = Vec::new();
    for from in [ViewId::Overview, ViewId::Network, ViewId::Export] {
        for (to, y) in fresh.iter().filter(|(v, _)| *v != from) {
            go(&mut h, from);
            h.hover_at(egui::pos2(600.0, 350.0));
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -600.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
            });
            h.run_steps(8);
            go(&mut h, *to);
            let now = title_y(&h, *to);
            if now.is_none_or(|n| (n - y).abs() > 1.0) {
                wrong.push(format!("{to:?} after scrolling {from:?}: title at {now:?}, not {y}"));
            }
            // back to the top of the page that was scrolled
            go(&mut h, from);
            h.hover_at(egui::pos2(600.0, 350.0));
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, 5000.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
            });
            h.run_steps(8);
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
