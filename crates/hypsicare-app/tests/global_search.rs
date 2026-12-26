//! `Ctrl+F` and the search fields: every view that can filter by text has exactly one field for it, at every width,
//! and `Ctrl+F` leads there.

mod common;

use common::{Home, all_texts, demo_init};
use egui::accesskit::Role;
use egui::{Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::{Shell, harness, settle};
use hypsicare_app::nav::ViewId;
use std::time::{Duration, Instant};

type H = Harness<'static, Shell>;

const WITH_SEARCH: [ViewId; 6] =
    [ViewId::Processes, ViewId::Events, ViewId::Services, ViewId::Devices, ViewId::Results, ViewId::AiAccess];

fn open(view: ViewId, size: (f32, f32)) -> (H, Home) {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(view);
    let mut h = harness(init, size, false);
    assert!(settle(&mut h, Duration::from_secs(30)), "the demo data did not arrive in time");
    (h, home)
}

/// The text of the field that has the focus, if one has.
fn focused_field(h: &H) -> Option<String> {
    h.query_all_by_role(Role::TextInput)
        .find(|n| n.accesskit_node().is_focused())
        .map(|n| n.accesskit_node().value().unwrap_or_default().to_string())
}

/// Steps the harness until `done`, at most half a minute (how long a view reads its rows depends on the load).
fn wait(h: &mut H, mut done: impl FnMut(&H) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(30);
    while !done(h) {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
        h.step();
    }
    true
}

/// `Ctrl+F`, `text`, `Enter`.
fn search(h: &mut H, text: &str) {
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    assert!(focused_field(h).is_some(), "Ctrl+F reaches a field");
    h.event(egui::Event::Text(text.to_owned()));
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(4);
}

fn has(h: &H, needle: &str) -> bool {
    all_texts(h).iter().any(|t| t.contains(needle))
}

#[test]
fn ctrl_f_leads_to_the_field_of_every_view_that_filters_and_the_text_filters() {
    for v in WITH_SEARCH {
        for size in [(1280.0, 720.0), (800.0, 600.0)] {
            let (mut h, _home) = open(v, size);
            h.run_steps(6);
            search(&mut h, "qqqq-marker");
            let holding = |h: &H| {
                h.query_all_by_role(Role::TextInput)
                    .filter(|n| n.accesskit_node().value().as_deref() == Some("qqqq-marker"))
                    .count()
            };
            assert_eq!(holding(&h), 1, "{v:?} at {size:?}: one field holds the text");
            let filtered = wait(&mut h, |h| match v {
                ViewId::Devices => !has(h, "Demo Wi-Fi 6E adapter"),
                ViewId::Results => all_texts(h).iter().any(|t| t.starts_with("0 of ")),
                ViewId::Processes => has(h, "No processes match"),
                ViewId::Events => has(h, "No events match these filters"),
                ViewId::AiAccess => has(h, "No call matches this filter."),
                _ => !has(h, "ModemManager.service"),
            });
            assert!(filtered, "{v:?} at {size:?}: the text was not applied: {:?}", all_texts(&h));
        }
    }
}

/// Turns the wheel over the page, `down` points.
fn wheel(h: &mut H, down: f32) {
    let middle = h.ctx.content_rect().center();
    h.hover_at(middle);
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -down),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(20);
}

/// What is wrong with the place of the focused text field, if anything. A field behind the top bar or below the
/// fold is clipped there.
fn field_out_of_sight(h: &H) -> Option<String> {
    let id = h.ctx.memory(|m| m.focused());
    let Some(r) = id.and_then(|id| h.ctx.read_response(id)).filter(|_| focused_field(h).is_some()) else {
        return Some("no field has the focus".into());
    };
    let seen = r.interact_rect.expand(0.5).contains_rect(r.rect);
    (!seen).then(|| format!("the field is at {:?}, of which {:?} is in sight", r.rect, r.interact_rect))
}

fn ctrl_f(h: &mut H) {
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(12);
}

#[test]
fn ctrl_f_brings_the_field_into_sight_wherever_the_page_is_scrolled_to() {
    let mut bad = Vec::new();
    for v in WITH_SEARCH {
        for size in [(1280.0, 800.0), (640.0, 400.0), (480.0, 480.0)] {
            let (mut h, _home) = open(v, size);
            h.run_steps(6);
            // from the top, from further down, and with the field focused already
            for down in [0.0, 300.0, 3000.0] {
                wheel(&mut h, down);
                ctrl_f(&mut h);
                if let Some(why) = field_out_of_sight(&h) {
                    bad.push(format!("{v:?} at {size:?}, scrolled by {down}: {why}"));
                }
            }
            h.event(egui::Event::Text("a".into()));
            h.run_steps(6);
            if let Some(why) = field_out_of_sight(&h) {
                bad.push(format!("{v:?} at {size:?}, after typing: {why}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn ctrl_f_over_narrow_details_returns_to_the_field_not_to_the_row() {
    for size in [(640.0, 400.0), (480.0, 480.0)] {
        let (mut h, _home) = open(ViewId::Processes, size);
        h.run_steps(6);
        wheel(&mut h, 200.0);
        // a click on a row opens its details in place of the list
        let c = h.ctx.content_rect();
        let mut opened = false;
        for y in [0.55, 0.65, 0.45, 0.75] {
            let at = egui::pos2(c.center().x, c.height() * y);
            h.hover_at(at);
            for pressed in [true, false] {
                let (button, modifiers) = (egui::PointerButton::Primary, Modifiers::NONE);
                h.event(egui::Event::PointerButton { pos: at, button, pressed, modifiers });
                h.run_steps(1);
            }
            h.run_steps(8);
            opened = h.query_by_label("Back to the list").is_some();
            if opened {
                break;
            }
        }
        assert!(opened, "{size:?}: a row was opened");
        ctrl_f(&mut h);
        assert!(h.query_by_label("Back to the list").is_none(), "{size:?}: the list is back");
        assert_eq!(field_out_of_sight(&h), None, "{size:?}");
    }
}

#[test]
fn ctrl_f_moves_nothing_in_a_view_without_a_field() {
    let (mut h, _home) = open(ViewId::Overview, (480.0, 480.0));
    h.run_steps(6);
    // a control of the page has the focus and is scrolled out of sight
    for _ in 0..40 {
        h.key_press(Key::Tab);
        h.run_steps(8);
        let r = h.ctx.memory(|m| m.focused()).and_then(|id| h.ctx.read_response(id));
        if r.is_some_and(|r| r.rect.center().y > 100.0 && r.rect.center().y < 440.0 && r.rect.width() > 100.0) {
            break;
        }
    }
    let id = h.ctx.memory(|m| m.focused()).expect("a control has the focus");
    wheel(&mut h, 900.0);
    let place = |h: &H| h.ctx.read_response(id).expect("it is drawn").rect;
    let before = place(&h);
    assert!(before.max.y < 40.0, "the control is above the window: {before:?}");
    ctrl_f(&mut h);
    assert_eq!(place(&h), before);
}

#[test]
fn clearing_the_field_brings_the_list_back() {
    let (mut h, _home) = open(ViewId::Services, (1280.0, 720.0));
    assert!(wait(&mut h, |h| has(h, "ModemManager.service")), "the demo list has several units");
    search(&mut h, "zzz-no-such-unit-zzz");
    assert!(wait(&mut h, |h| !has(h, "ModemManager.service")), "nothing matches, so no unit row is left");
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.key_press(Key::Backspace);
    h.run_steps(4);
    assert!(wait(&mut h, |h| has(h, "ModemManager.service")), "the list is back");
}

#[test]
fn a_view_keeps_its_filter_and_does_not_hand_it_to_the_next_one() {
    let (mut h, _home) = open(ViewId::Services, (1280.0, 720.0));
    search(&mut h, "qqqq-marker");
    let fields = |h: &H| -> Vec<String> {
        h.query_all_by_role(Role::TextInput)
            .map(|n| n.accesskit_node().value().unwrap_or_default().to_string())
            .collect()
    };
    h.get_by_role_and_label(Role::Button, "Devices").click();
    h.run_steps(6);
    assert_eq!(fields(&h), [""], "the Devices filter is its own");
    h.get_by_role_and_label(Role::Button, "Services").click();
    h.run_steps(6);
    assert_eq!(fields(&h), ["qqqq-marker"], "the Services filter was kept");
}
