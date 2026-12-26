//! The window frame as it looks and as the keyboard meets it: hover and focus in the rail, the order of `Tab`, the
//! steady top bar, and text of every kind on one line. With `HYPSICARE_FRAME_PICS=<folder>` the last test also
//! writes pictures of the menus, dialogs and messages, which no start picture can show.

mod common;

use common::{Home, NOW_MS, demo_init, init_with_recorder};
use egui::accesskit::Role;
use egui::{FontFamily, FontId, Key, Modifiers, Rect, RichText, pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use hypsicare_app::app::AppInit;
use hypsicare_app::headless::{Shell, harness, settle, software_setup};
use hypsicare_app::nav::ViewId;
use hypsicare_app::services::recorder::{FakeRecorder, RecorderLink, RecorderStatus};
use hypsicare_app::theme::{Theme, ThemeKind, install_fonts};
use hypsicare_app::widgets::{ConfirmRequest, PasswordPrompt, ToastLevel};
use std::sync::Arc;
use std::time::Duration;

type H = Harness<'static, Shell>;

fn open(init: AppInit, size: (f32, f32), render: bool) -> H {
    let mut h = harness(init, size, render);
    assert!(settle(&mut h, Duration::from_secs(30)), "the demo data did not arrive in time");
    h
}

fn button(h: &H, name: &str) -> Rect {
    h.get_by_role_and_label(Role::Button, name).rect()
}

/// The names of the controls that `Tab` reaches, in its order.
fn tab_order(h: &mut H, presses: usize) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..presses {
        h.key_press(Key::Tab);
        h.run_steps(2);
        let focused = h.query_all(By::new()).find(|n| n.accesskit_node().is_focused());
        out.extend(focused.and_then(|n| n.accesskit_node().label()));
    }
    out
}

#[test]
fn tab_reads_the_banner_and_the_status_bar_from_left_to_right() {
    // the one-line banner and the wide one
    for size in [(800.0, 600.0), (1280.0, 720.0)] {
        let home = Home::new(true);
        let (mut init, _) = demo_init(&home);
        init.view = Some(ViewId::Hardware);
        let mut h = open(init, size, false);
        let order = tab_order(&mut h, 60);
        let at = |name: &str| {
            order
                .iter()
                .position(|n| n == name)
                .unwrap_or_else(|| panic!("{size:?}: Tab never reaches {name}: {order:?}"))
        };
        assert_eq!(at("Dismiss"), at("Review previous run") + 1, "{size:?}: {order:?}");
        let controls = [
            "Smaller interface",
            "UI scale: 100 % (automatic)",
            "Larger interface",
            "Theme: system",
            "Theme: light",
            "Theme: dark",
            "Theme: black",
        ];
        for pair in controls.windows(2) {
            assert_eq!(at(pair[1]), at(pair[0]) + 1, "{size:?}: {order:?}");
            assert!(button(&h, pair[0]).max.x <= button(&h, pair[1]).min.x, "{pair:?} stand in that order too");
        }
        // the groups end at the margin of the window
        assert!((button(&h, "Theme: black").max.x - (size.0 - 12.0)).abs() < 1.0);
        let end = size.0 - button(&h, "Dismiss").max.x;
        assert!((8.0..=14.0).contains(&end), "{size:?}: Dismiss ends {end} from the edge");
    }
}

#[test]
fn the_controls_beside_the_pill_stay_in_place_while_a_recording_goes_on() {
    let home = Home::new(true);
    let rec = Arc::new(FakeRecorder::recording(NOW_MS - 5_025_000));
    let mut h = open(init_with_recorder(&home, Arc::clone(&rec)), (1280.0, 720.0), false);
    let mut seen = Vec::new();
    for (age, words) in [(500, "saved just now"), (3_000, "saved 3 s ago"), (12_000, "saved 12 s ago")] {
        let RecorderStatus::Recording { session, started_ms, bytes, .. } = rec.status() else { panic!("a recording") };
        rec.set_status(RecorderStatus::Recording { session, started_ms, bytes, last_saved_ms: Some(NOW_MS - age) });
        h.state_mut().app.as_mut().expect("app").services.recorder.poll_once();
        h.run_steps(3);
        h.get_by_label_contains(words);
        seen.push(button(&h, "Stop all"));
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "Stop all moved: {seen:?}");
}

#[test]
fn the_top_bar_has_as_much_room_below_as_above_when_a_banner_follows() {
    for size in [(480.0, 480.0), (800.0, 600.0), (1280.0, 720.0)] {
        let home = Home::new(true);
        let (init, _) = demo_init(&home);
        let h = open(init, size, false);
        let (menu, range) = (button(&h, "Menu"), h.get_by_label_contains("range: ").rect());
        let banner = button(&h, "Dismiss");
        let bar_end = menu.max.y.max(range.max.y);
        // margin of the bar, outline and margin of the banner
        let gap = banner.min.y - bar_end;
        assert!(gap <= menu.min.y + 9.0, "{size:?}: {gap} below the controls, {} above", menu.min.y);
    }
}

/// The pixel at `p` (points) of a picture.
fn pixel(img: &image::RgbaImage, p: egui::Pos2) -> [u8; 4] {
    img.get_pixel(p.x as u32, p.y as u32).0
}

#[test]
fn a_rail_item_shows_the_pointer_and_the_keyboard() {
    let home = Home::new(true);
    let (init, _) = demo_init(&home);
    let mut h = open(init, (1280.0, 720.0), true);
    let r = button(&h, "Hardware");
    let (inside, edge) = (pos2(r.max.x - 40.0, r.center().y), pos2(r.center().x + 40.0, r.min.y + 0.5));
    let rest = h.render().expect("render");
    h.hover_at(r.center());
    h.run_steps(3);
    let hovered = h.render().expect("render");
    assert_ne!(pixel(&rest, inside), pixel(&hovered, inside), "the pointer leaves no mark");
    h.hover_at(pos2(700.0, 400.0));
    h.get_by_role_and_label(Role::Button, "Hardware").focus();
    h.run_steps(3);
    let focused = h.render().expect("render");
    assert_eq!(pixel(&rest, inside), pixel(&focused, inside), "focus is an outline, not a selection");
    let [r, g, b, _] = pixel(&focused, edge);
    let accent = Theme::of(ThemeKind::Dark).tokens.accent;
    let near = |a: u8, b: u8| a.abs_diff(b) < 60;
    assert!(near(r, accent.r()) && near(g, accent.g()) && near(b, accent.b()), "no focus ring: {r} {g} {b}");
}

/// The last row of pixels with text in it, in the part `r` (points) of a picture.
fn baseline(img: &image::RgbaImage, r: Rect, scale: f32) -> Option<u32> {
    let bright = |x: u32, y: u32| img.get_pixel(x, y).0[..3].iter().map(|c| u32::from(*c)).sum::<u32>() > 380;
    let (xs, ys) =
        ((r.min.x * scale) as u32..(r.max.x * scale) as u32, (r.min.y * scale) as u32..(r.max.y * scale) as u32);
    ys.rev().find(|y| xs.clone().any(|x| bright(x, *y)))
}

#[test]
fn words_numbers_buttons_and_fields_of_a_row_stand_on_one_line() {
    for scale in [1.0, 1.5, 2.0] {
        let rects = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let (seen, mut ready, mut text) = (std::rc::Rc::clone(&rects), false, "HHH".to_owned());
        let mut h = Harness::builder()
            .with_size(vec2(400.0, 40.0))
            .with_pixels_per_point(scale)
            .wgpu_setup(software_setup())
            .build_ui(move |ui| {
                if !std::mem::replace(&mut ready, true) {
                    install_fonts(ui.ctx());
                    Theme::dark().apply(ui.ctx());
                }
                ui.set_style(ui.ctx().global_style());
                ui.horizontal(|ui| {
                    ui.set_min_height(24.0);
                    let mono = RichText::new("HHH").font(FontId::new(12.5, FontFamily::Monospace));
                    let mut row = vec![ui.label("HHH").rect, ui.label(mono).rect, ui.button("HHH").rect.shrink(3.0)];
                    let field = ui.add(egui::TextEdit::singleline(&mut text).desired_width(60.0));
                    ui.ctx().accesskit_node_builder(field.id, |n| n.set_label("field"));
                    row.push(field.rect.shrink(3.0));
                    *seen.borrow_mut() = row;
                });
            });
        h.run_steps(4);
        let img = h.render().expect("render");
        let lines: Vec<_> = rects.borrow().iter().map(|r| baseline(&img, *r, scale)).collect();
        let first = lines[0].expect("text");
        // a pixel of rounding is allowed where a pixel is half a point
        let slack = u32::from(scale > 1.0);
        assert!(lines.iter().all(|l| l.is_some_and(|l| l.abs_diff(first) <= slack)), "at {scale}: {lines:?}");
    }
}

/// Saves the picture of a state when `HYPSICARE_FRAME_PICS` names a folder.
fn picture(h: &mut H, name: &str) {
    if let Some(dir) = std::env::var_os("HYPSICARE_FRAME_PICS").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).expect("mkdir");
        h.render().expect("render").save(dir.join(name)).expect("save");
    }
}

#[test]
fn a_drop_down_list_shows_its_entries_whole() {
    for size in [(1280.0, 800.0), (800.0, 600.0), (480.0, 480.0)] {
        let home = Home::new(true);
        let (mut init, _) = demo_init(&home);
        init.view = Some(ViewId::Results);
        let mut h = open(init, size, true);
        h.query_all_by_role(Role::ComboBox).next().expect("the verdict filter").click();
        h.run_steps(6);
        // (all of an entry, the part that is not cut off)
        let entry = |name: &str| {
            let r = h.query_all_by_label(name).last().unwrap_or_else(|| panic!("{size:?}: no {name}")).rect();
            let shown = h.ctx.viewport(|v| {
                let all = v.prev_pass.widgets.layers().flat_map(|(_, l)| l.iter()).collect::<Vec<_>>();
                all.iter().find(|w| w.rect == r && w.sense.senses_click()).map(|w| w.interact_rect)
            });
            (r, shown.unwrap_or_else(|| panic!("{size:?}: {name} is not a control")))
        };
        let (_, first_shown) = entry("All verdicts");
        let (last, last_shown) = entry("Unsupported");
        let window = Rect::from_min_size(pos2(0.0, 0.0), size.into());
        assert!(window.contains_rect(first_shown), "{size:?}: the list leaves the window: {first_shown:?}");
        assert_eq!(last.height(), last_shown.height(), "{size:?}: the last entry is cut");
        assert!(window.contains_rect(last), "{size:?}: {last:?}");
        picture(&mut h, &format!("combo__{}x{}__dark.png", size.0, size.1));
    }
}

fn request(destructive: bool) -> ConfirmRequest {
    ConfirmRequest {
        id: "pic".into(),
        title: "Restart demo-indexer.service?".into(),
        summary: "Stops the unit and starts it again. Programs that use it lose their connection for a moment.".into(),
        command: Some("systemctl restart demo-indexer.service".into()),
        password: PasswordPrompt::Polkit,
        confirm_label: if destructive { "Delete" } else { "Restart unit" }.into(),
        destructive,
    }
}

#[test]
fn menus_dialogs_and_messages_open_at_every_size() {
    let pics = std::env::var_os("HYPSICARE_FRAME_PICS").is_some();
    let sizes: &[(f32, f32)] = &[(480.0, 480.0), (800.0, 600.0), (1280.0, 800.0)];
    for (kind, size) in ThemeKind::ALL.into_iter().flat_map(|k| sizes.iter().map(move |s| (k, *s))) {
        if kind != ThemeKind::Dark && (!pics || size.0 != 1280.0) {
            continue;
        }
        let home = Home::new(true);
        let mut init = init_with_recorder(&home, Arc::new(FakeRecorder::recording(NOW_MS - 5_025_000)));
        init.view = Some(ViewId::Services);
        init.theme = Some(kind);
        let mut h = open(init, size, pics);
        let save =
            |h: &mut H, what: &str| picture(h, &format!("{what}__{}x{}__{kind:?}.png", size.0, size.1).to_lowercase());
        let fits = |h: &H, name: &str| {
            let r = h.get_by_role_and_label(Role::Button, name).rect();
            assert!(Rect::from_min_size(pos2(0.0, 0.0), size.into()).contains_rect(r), "{size:?}: {name} at {r:?}");
        };
        let pill =
            |h: &H| h.get_by(|n| n.role() == Role::Button && n.label().is_some_and(|l| l.contains("01:23:45"))).rect();
        let at = pill(&h).center();
        h.hover_at(at);
        h.run_steps(2);
        h.get_by(|n| n.role() == Role::Button && n.label().is_some_and(|l| l.contains("01:23:45"))).click();
        h.run_steps(4);
        fits(&h, "Recorder settings");
        save(&mut h, "menu-recorder");
        h.key_press(Key::Escape);
        h.run_steps(3);
        if let Some(chip) =
            h.query_by(|n| n.role() == Role::Button && n.label().is_some_and(|l| l.starts_with("2 tests")))
        {
            chip.click();
            h.run_steps(4);
            fits(&h, "Stop all (Ctrl+.)");
            save(&mut h, "menu-tests");
            h.key_press(Key::Escape);
            h.run_steps(3);
        }
        if size.0 >= 600.0 {
            h.get_by_role_and_label(Role::Button, "UI scale: 100 % (automatic)").click();
            h.run_steps(4);
            fits(&h, "200 %");
            save(&mut h, "menu-scale");
            h.key_press(Key::Escape);
            h.run_steps(3);
        }
        for (what, destructive) in [("dialog", false), ("dialog-destructive", true)] {
            h.state_mut().app.as_mut().expect("app").state.confirm.request(request(destructive));
            h.run_steps(4);
            fits(&h, "Cancel");
            fits(&h, if destructive { "Delete" } else { "Restart unit" });
            if destructive {
                h.get_by_role_and_label(Role::Button, "Delete").focus();
                h.run_steps(2);
            }
            save(&mut h, what);
            h.key_press(Key::Escape);
            h.run_steps(3);
        }
        h.state_mut().app.as_mut().expect("app").state.note_draft = Some("the fan got loud".to_owned());
        h.run_steps(4);
        fits(&h, "Add note");
        save(&mut h, "dialog-note");
        h.key_press(Key::Escape);
        h.run_steps(3);
        let toasts = &mut h.state_mut().app.as_mut().expect("app").state.toasts;
        toasts.push(ToastLevel::Info, "The recorder is starting.");
        toasts.push(ToastLevel::Ok, "Note added to the timeline.");
        toasts.push(ToastLevel::Warn, "Test finished: CPU stress. Problems detected \u{2014} 2.");
        toasts.push(ToastLevel::Error, "Starting the recording failed: the recorder refused, because the disk that holds the recordings has less than 1 GiB left.");
        h.run_steps(3);
        let over =
            h.query_all_by_label_contains("Note added to the timeline.").next().expect("the message").rect().center();
        h.hover_at(over);
        // the tooltip waits half a second, and the first message goes after five
        h.run_steps(6);
        assert!(
            h.query_all_by_label_contains("Click to dismiss").count() > 0,
            "{size:?}: nothing says that a click dismisses it"
        );
        save(&mut h, "toasts");
        h.event(egui::Event::PointerButton {
            pos: over,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        });
        h.event(egui::Event::PointerButton {
            pos: over,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        });
        h.run_steps(3);
        assert_eq!(
            h.query_all_by_label_contains("Note added to the timeline.").count(),
            0,
            "{size:?}: a click dismisses it"
        );
    }
}

/// 480x480 at 150 %: the smallest room a dialog gets.
#[test]
fn a_dialog_fits_the_smallest_window_when_zoomed() {
    let home = Home::new(true);
    let (mut init, _) = demo_init(&home);
    init.view = Some(ViewId::Overview);
    let size = (320.0, 320.0);
    let mut h = open(init, size, true);
    let window = Rect::from_min_size(pos2(0.0, 0.0), size.into());
    h.state_mut().app.as_mut().expect("app").state.confirm.request(request(true));
    h.run_steps(4);
    for name in ["Delete", "Cancel"] {
        assert!(window.contains_rect(button(&h, name)), "{name} at {:?}", button(&h, name));
    }
    // the last line of the text stands clear of the buttons, not cut off above them
    let notice = h.get_by_label_contains("Hypsicare never sees the password.").rect();
    assert!(notice.max.y + 4.0 <= button(&h, "Cancel").min.y, "{notice:?}");
    picture(&mut h, "dialog__320x320__dark.png");
    h.key_press(Key::Escape);
    h.run_steps(3);
    h.state_mut().app.as_mut().expect("app").state.note_draft = Some("the fan got loud".to_owned());
    h.run_steps(4);
    for name in ["Add note", "Cancel"] {
        assert!(window.contains_rect(button(&h, name)), "{name} at {:?}", button(&h, name));
    }
    picture(&mut h, "dialog-note__320x320__dark.png");
}
