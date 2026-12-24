//! The top-bar search box: shown only where it drives a text filter, and it really filters the view on
//! screen (and the text typed inside a view shows up in the box).

mod common;

use common::{Home, all_texts, demo_init, settled};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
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

fn box_text(h: &H) -> Option<String> {
    h.query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().label().as_deref() == Some("Search (Ctrl+F)"))
        .map(|n| n.accesskit_node().value().unwrap_or_default().to_string())
}

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

/// Types into the box (focus it with a click, then type) and lets the pause and the view's own reload pass.
fn type_in_box(h: &mut H, text: &str) {
    h.get_by_role_and_label(Role::TextInput, "Search (Ctrl+F)").click();
    h.run_steps(2);
    h.get_by_role_and_label(Role::TextInput, "Search (Ctrl+F)").type_text(text);
    let end = Instant::now() + Duration::from_millis(900);
    while Instant::now() < end {
        h.step();
        std::thread::sleep(Duration::from_millis(30));
    }
    h.run_steps(4);
}

#[test]
fn the_box_is_shown_exactly_on_the_views_that_have_a_text_filter() {
    for v in ViewId::ALL {
        let with_box =
            matches!(v, ViewId::Processes | ViewId::Events | ViewId::Services | ViewId::Devices | ViewId::Results);
        let (h, _home) = open(v);
        assert_eq!(
            box_text(&h).is_some(),
            with_box,
            "{v:?}: the box must be there when it filters and absent when it would do nothing"
        );
    }
}

#[test]
fn typing_in_the_box_filters_the_services_list_and_clearing_it_restores_the_list() {
    let (mut h, _home) = open(ViewId::Services);
    let end = Instant::now() + Duration::from_secs(8);
    while !has(&h, "Demo") && !has(&h, ".service") && Instant::now() < end {
        h.step();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(has(&h, "ModemManager.service"), "the demo list has several units");
    type_in_box(&mut h, "zzz-no-such-unit-zzz");
    assert!(!all_texts(&h).iter().any(|t| t == "ModemManager.service"), "nothing matches, so no unit row is left");
    // the view's own field shows the same text
    assert!(
        h.query_all_by_role(Role::TextInput)
            .any(|n| n.accesskit_node().value().as_deref() == Some("zzz-no-such-unit-zzz")
                && n.accesskit_node().label().as_deref() != Some("Search (Ctrl+F)")),
        "the view's own search field holds the forwarded text"
    );
    // clearing the box restores the list
    h.get_by_role_and_label(Role::TextInput, "Search (Ctrl+F)").click();
    h.run_steps(2);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.key_press(egui::Key::Backspace);
    let end = Instant::now() + Duration::from_millis(900);
    while Instant::now() < end {
        h.step();
        std::thread::sleep(Duration::from_millis(30));
    }
    h.run_steps(4);
    assert!(has(&h, "ModemManager.service"), "the list is back");
}

#[test]
fn the_box_forwards_to_every_view_that_accepts_it() {
    for v in [ViewId::Processes, ViewId::Events, ViewId::Devices, ViewId::Results, ViewId::Services] {
        let (mut h, _home) = open(v);
        h.run_steps(6);
        type_in_box(&mut h, "qqqq-marker");
        assert!(
            h.query_all_by_role(Role::TextInput)
                .filter(|n| n.accesskit_node().value().as_deref() == Some("qqqq-marker"))
                .count()
                >= 2,
            "{v:?}: the view's own field holds the text from the top-bar box as well"
        );
        // and the view really filtered by it, once it has read its rows (how long that takes depends on load)
        let applied = |texts: &[String]| match v {
            ViewId::Devices => !texts.iter().any(|t| t.contains("Demo Wi-Fi 6E adapter")),
            ViewId::Results => texts.iter().any(|t| t.starts_with("0 of ")),
            ViewId::Processes => texts.iter().any(|t| t.contains("No processes match")),
            ViewId::Events => texts.iter().any(|t| t.contains("No events match these filters")),
            ViewId::Services => !texts.iter().any(|t| t == "ModemManager.service"),
            _ => unreachable!(),
        };
        let end = Instant::now() + Duration::from_secs(30);
        let mut texts = all_texts(&h);
        while !applied(&texts) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(30));
            h.step();
            texts = all_texts(&h);
        }
        let filtered = applied(&texts);
        assert!(filtered, "{v:?}: the top-bar text was applied as a filter: {texts:?}");
    }
}

#[test]
fn leaving_a_view_does_not_carry_its_search_into_the_next_one() {
    let (mut h, _home) = open(ViewId::Services);
    type_in_box(&mut h, "qqqq-marker");
    h.get_by_role_and_label(Role::Button, "Devices").click();
    h.run_steps(6);
    assert_eq!(box_text(&h).as_deref(), Some(""), "the Devices filter is its own");
    h.get_by_role_and_label(Role::Button, "Services").click();
    h.run_steps(6);
    assert_eq!(box_text(&h).as_deref(), Some("qqqq-marker"), "the Services filter was kept");
}

#[test]
fn text_typed_in_the_view_s_own_field_shows_in_the_box() {
    let (mut h, _home) = open(ViewId::Services);
    h.run_steps(6);
    fn own(h: &H) -> egui_kittest::Node<'_> {
        h.query_all_by_role(Role::TextInput)
            .find(|n| n.accesskit_node().label().as_deref() != Some("Search (Ctrl+F)"))
            .expect("the view's own field")
    }
    own(&h).click();
    h.run_steps(2);
    own(&h).type_text("sshd");
    h.run_steps(6);
    assert_eq!(box_text(&h).as_deref(), Some("sshd"), "one search, shown in both places");
}
