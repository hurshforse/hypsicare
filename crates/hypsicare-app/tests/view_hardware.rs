//! The Hardware view, headless: demo inventory, the vocabulary of the data states, the degraded PCIe link, the
//! driver block, the unlock explanation and its confirmation (against a fake: nothing is ever run), saving
//! snapshots, compare mode, empty and error states, and the real collector over a fixture tree.

mod common;

use common::{Home, NOW_MS};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::{ServiceParts, Services};
use hypsicare_app::state::{AppState, Settings};
use hypsicare_app::theme::{Theme, ThemeKind};
use hypsicare_app::views::{HardwareView, View, ViewCtx};
use hypsicare_app::widgets::confirm_dialog;
use hypsicare_core::{Missing, SysRoot};
use std::time::Duration;

const DMI_COMMAND: &str = "pkexec /usr/libexec/hypsicare/hypsicare-helper-dmi-read dmi-read";

struct World {
    view: HardwareView,
    state: AppState,
    services: Services,
    _home: Home,
}

fn world(view: HardwareView, theme: ThemeKind, synthetic: bool) -> World {
    let home = Home::new(true);
    let mut settings = Settings::load(&home.paths).settings;
    settings.theme = theme.into();
    let loaded = hypsicare_app::state::LoadedSettings { settings, first_run: false, warning: None };
    let mut state = AppState::new(home.paths.clone(), loaded);
    state.synthetic = synthetic;
    let clock = ManualClock::new(NOW_MS);
    let services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
    let mut w = World { view, state, services, _home: home };
    let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
    w.view.on_show(&mut ctx);
    w
}

fn harness(view: HardwareView) -> Harness<'static, World> {
    harness_with(view, (1280.0, 2600.0), ThemeKind::Dark, true)
}

fn harness_with(view: HardwareView, size: (f32, f32), theme: ThemeKind, synthetic: bool) -> Harness<'static, World> {
    let mut h = Harness::builder()
        .with_size(egui::vec2(size.0, size.1))
        .with_context_setup(move |ctx| Theme::of(theme).apply(ctx))
        .build_ui_state(
            |ui, w: &mut World| {
                w.state.theme.apply(ui.ctx());
                // the root ui took its style before the theme was applied (this is racy otherwise)
                ui.set_style(ui.ctx().global_style());
                if !ui.ctx().global_style().text_styles.contains_key(&hypsicare_app::theme::section_style()) {
                    // the harness swaps the active theme after set-up: draw once its style is in place
                    ui.ctx().request_repaint();
                    return;
                }
                {
                    let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
                    w.view.ui(ui, &mut ctx);
                }
                confirm_dialog(ui.ctx(), &mut w.state.confirm);
            },
            world(view, theme, synthetic),
        );
    pump(&mut h, |w| w.view.scans() > 0 || w.view.scan_error().is_some());
    pump(&mut h, |w| w.view.stored_loaded());
    h
}

/// Steps until `cond` holds (at most ~5 s), then a few frames more.
fn pump(h: &mut Harness<'static, World>, cond: impl Fn(&World) -> bool) {
    for _ in 0..500 {
        h.step();
        if cond(h.state()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    h.run_steps(3);
}

fn texts(h: &Harness<'static, World>) -> Vec<String> {
    let mut out = Vec::new();
    for n in h.query_all(egui_kittest::kittest::By::new()) {
        let a = n.accesskit_node();
        if let Some(l) = a.label() {
            out.push(l.to_string());
        }
        if let Some(v) = a.value() {
            out.push(v.to_string());
        }
    }
    out
}

fn has(h: &Harness<'static, World>, s: &str) -> bool {
    texts(h).iter().any(|t| t == s)
}

fn has_part(h: &Harness<'static, World>, s: &str) -> bool {
    texts(h).iter().any(|t| t.contains(s))
}

fn count(h: &Harness<'static, World>, s: &str) -> usize {
    texts(h).iter().filter(|t| *t == s).count()
}

fn expand_all(h: &mut Harness<'static, World>) {
    h.get_by_label("Expand all").click();
    h.run_steps(5);
}

fn compare_with_baseline(h: &mut Harness<'static, World>) {
    h.get_by_label("Compare with").click();
    h.run_steps(3);
    h.get_by_label("2026-12-18 03:00:00 UTC").click();
    pump(h, |w| w.view.is_comparing());
}

#[test]
fn the_demo_machine_shows_the_header_and_every_section_of_the_design() {
    let h = harness(HardwareView::demo());
    for s in ["Hardware", "demo data", "Save snapshot", "Compare with", "Refresh", "Expand all", "Collapse all"] {
        assert!(has(&h, s), "{s:?} is missing: {:?}", texts(&h));
    }
    assert!(has(&h, "Snapshot saved 2026-12-18 03:00:00 UTC"), "{:?}", texts(&h));
    for s in [
        "CPU & topology",
        "Caches",
        "Memory modules & timings",
        "GPU",
        "PCIe devices",
        "Motherboard",
        "BIOS/UEFI",
        "Firmware",
        "Drives",
        "Network adapters",
        "Kernel, distribution & drivers",
    ] {
        assert!(has(&h, s), "section {s:?} is missing: {:?}", texts(&h));
    }
    assert!(has_part(&h, "Nothing here changes the system"));
    assert!(has_part(&h, "Scanned 2026-12-20 03:00:00 UTC"));
}

#[test]
fn expanding_everything_lists_the_machine() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    for s in [
        "AB350M-DS3H-CF",
        "F53d",
        "American Megatrends International, LLC.",
        "Nobara Linux 44 (GNOME Edition)",
        "7.3.8-201.nobara.fc44.x86_64",
        "CT1000MX500SSD1",
        "enp4s0",
        "UEFI",
        "Wayland",
    ] {
        assert!(has(&h, s), "{s:?} is missing: {:?}", texts(&h));
    }
    assert!(has_part(&h, "Demo iGPU (synthetic)"), "the second GPU is listed");
    // an empty list is the word none, never a blank cell; the iGPU has no kernel parameters of its own
    assert!(has(&h, "none"), "{:?}", texts(&h));
}

#[test]
fn readings_that_are_missing_say_why_and_are_never_zero() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    for word in [
        "needs permission",
        "not present",
        "asleep",
        "read failed",
        "waiting",
        "unsupported",
        "vulkaninfo not available",
        "fwupd not available",
    ] {
        assert!(has(&h, word), "state {word:?} is missing: {:?}", texts(&h));
    }
    // the DIMM details are denied: no invented sizes, speeds or voltages
    for bad in ["0 B", "0 MT/s", "0.00 V", "0 Mb/s", "0 GHz", "NaN", "n/a"] {
        assert!(!has(&h, bad), "{bad:?} must not be shown");
    }
    // the iGPU memory has not been sampled yet: the row says waiting, there is no "0 B" next to Video memory
    assert!(count(&h, "waiting") >= 1);
}

#[test]
fn a_degraded_pcie_link_is_flagged_with_the_current_and_the_maximum_link() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    assert!(has(&h, "degraded"), "{:?}", texts(&h));
    assert!(count(&h, "degraded") >= 2, "in the table and beside the explanation below it");
    assert!(has(&h, "x8 @ 8000 MT/s"));
    assert!(has(&h, "x16 @ 16000 MT/s"));
    assert!(has(&h, "Link now") && has(&h, "Link max"));
    assert!(has_part(&h, "1 with a degraded link"));
    assert!(has_part(&h, "link width x8 is below the x16"));
    // healthy devices say so instead of staying silent
    assert!(has(&h, "full link"));
}

#[test]
fn the_gpu_section_has_a_driver_block_with_classification() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    assert!(has(&h, "Driver"), "{:?}", texts(&h));
    for s in [
        "Kernel driver",
        "Module version",
        "NVIDIA driver",
        "Mesa",
        "Vulkan",
        "OpenGL renderer",
        "Last driver reset",
        "Package",
        "Update available",
    ] {
        assert!(has(&h, s), "driver row {s:?} is missing");
    }
    for chip in ["out-of-tree", "in-tree", "open kernel module"] {
        assert!(has(&h, chip), "chip {chip:?} is missing: {:?}", texts(&h));
    }
    assert!(has(&h, "615.78.08"));
    assert!(has(&h, "primary display"));
    // the kernel is tainted by the out-of-tree module, and the taint is explained
    assert!(has_part(&h, "externally-built (out-of-tree) module was loaded"));
}

#[test]
fn the_unlock_explanation_shows_the_exact_helper_command_and_runs_nothing_by_itself() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    assert!(has(&h, "Memory module details need permission"), "{:?}", texts(&h));
    assert!(has(&h, DMI_COMMAND));
    assert!(has(&h, "Unlock\u{2026}"));
    assert!(!h.get_by_label("Unlock\u{2026}").accesskit_node().is_disabled(), "the demo's fake can run it");
    assert!(has(&h, "Copy command"));
    assert!(h.state().view.unlock_calls().is_empty());
    assert!(!h.state().state.confirm.is_open(), "nothing is asked until the button is pressed");
    // board serials have no helper verb: the view says so and offers no command for them
    assert!(has_part(&h, "has no command for them yet"));
}

#[test]
fn without_the_helper_the_block_names_a_command_that_works_and_offers_no_dead_button() {
    let h = harness(HardwareView::demo_without_helper());
    assert!(has(&h, "Memory module details need permission"), "{:?}", texts(&h));
    assert!(has_part(&h, "is not installed") && has(&h, "sudo dmidecode -t memory") && has(&h, "Copy"));
    for no in ["Unlock\u{2026}", DMI_COMMAND] {
        assert!(!has(&h, no), "{no:?} cannot work here");
    }
    assert!(!has_part(&h, "You confirm") && !has_part(&h, "password"), "{:?}", texts(&h));
}

/// Readings of the memory section stand in one column, whether they could be read or not.
#[test]
fn the_memory_values_share_a_column() {
    let h = harness(HardwareView::demo());
    let right_of = |label: &str| {
        let key = h.get_by_label(label).rect();
        let beside = h
            .query_all(egui_kittest::kittest::By::new())
            .filter(|n| n.accesskit_node().bounding_box().is_some())
            .map(|n| n.rect())
            .filter(|r| r.height() < 40.0 && r.min.x >= key.max.x && (r.center().y - key.center().y).abs() < 6.0);
        beside.map(|r| r.min.x).fold(f32::INFINITY, f32::min)
    };
    let first = right_of("Installed RAM");
    for label in ["Swap", "Memory modules", "ECC error counters", "Module timings (SPD)"] {
        let x = right_of(label);
        // the words of a state come after its sign, which is 16 wide
        assert!((-1.0..20.0).contains(&(x - first)), "{label} starts at {x}, Installed RAM at {first}");
    }
}

#[test]
fn the_menu_buttons_hold_their_caret() {
    let mut h = harness(HardwareView::demo());
    for name in ["Go to section", "Compare with"] {
        let button = h.get_by_role_and_label(Role::Button, name).rect();
        // the caret is at the right end of the button, and a click on it opens the menu
        let at = egui::pos2(button.max.x - 10.0, button.center().y);
        h.hover_at(at);
        for pressed in [true, false] {
            h.event(egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
        }
        h.run_steps(3);
        let entry = if name == "Compare with" { "2026-12-18 03:00:00 UTC" } else { "Caches" };
        assert!(count(&h, entry) >= 1 && has(&h, entry), "{name}: {:?}", texts(&h));
        h.key_press(egui::Key::Escape);
        h.run_steps(3);
    }
}

/// The cells of a row stand on one line, no name runs into the next column, and the widths come to rest.
#[test]
fn the_rows_of_the_pcie_table_are_straight_at_every_width() {
    for width in [1000.0, 1100.0, 1280.0, 1600.0, 1920.0] {
        let mut h = harness(HardwareView::demo());
        h.set_size(egui::vec2(width, 2600.0));
        h.run_steps(10);
        assert!((0..5).any(|_| h.run_ok().is_some()), "{width}: the page never stops redrawing");
        let of = |n: egui_kittest::Node<'_>| n.rect();
        // the port, the network card and the sound part of the graphics card
        for (address, name) in [
            ("0000:00:01.3", "Matisse GPP Bridge"),
            ("0000:04:00.0", "RTL8111/8168/8211/8411 PCI Express Gigabit Ethernet Controller"),
            ("0000:08:00.1", "GA102 High Definition Audio Controller"),
        ] {
            let row = of(h.query_all_by_label(address).next().expect(address));
            let beside = |r: &egui::Rect| (r.center().y - row.center().y).abs() < 12.0;
            let name = h.query_all_by_label(name).map(of).find(beside).expect(name);
            assert!((name.center().y - row.center().y).abs() < 1.5, "{width}: {name:?} is not in line with {row:?}");
            if address == "0000:04:00.0" {
                let driver = h.query_all_by_label("r8169").map(of).find(beside).expect("driver");
                assert!(name.max.x < driver.min.x, "{width}: {name:?} runs into {driver:?}");
            }
        }
    }
}

#[test]
fn a_gpu_card_has_no_rows_of_another_vendor() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    // two cards: one on the NVIDIA driver, one that is not (a text is found as label and as value)
    assert_eq!((count(&h, "Video memory"), count(&h, "NVIDIA driver"), count(&h, "Mesa")), (4, 2, 2));
}

#[test]
fn unlock_asks_for_confirmation_with_the_command_and_calls_the_fake_with_that_exact_argv() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    h.get_by_label("Unlock\u{2026}").click();
    h.run_steps(4);
    assert!(h.state().state.confirm.is_open());
    // the dialog repeats the command and the password notice
    assert!(count(&h, DMI_COMMAND) >= 2, "the dialog shows the command too: {:?}", texts(&h));
    assert!(has(&h, "A system password prompt (pkexec) will follow. Hypsicare never sees the password."));
    assert!(has(&h, "Unlock memory module details"));
    assert!(h.state().view.unlock_calls().is_empty(), "nothing runs before the answer");
    h.get_by_label("Run helper").click();
    pump(&mut h, |w| !w.view.unlock_calls().is_empty());
    let calls = h.state().view.unlock_calls();
    assert_eq!(
        calls,
        vec![vec![
            "pkexec".to_string(),
            "/usr/libexec/hypsicare/hypsicare-helper-dmi-read".to_string(),
            "dmi-read".to_string()
        ]]
    );
    // the demo fake refuses to run it and the view says so; the details stay locked
    pump(&mut h, |w| w.state.toasts.iter().any(|t| t.text.contains("not unlocked")));
    assert!(h.state().state.toasts.iter().any(|t| t.text.contains("not unlocked")));
    assert!(has(&h, "needs permission"));
}

#[test]
fn cancelling_the_confirmation_calls_nothing() {
    let mut h = harness(HardwareView::demo());
    expand_all(&mut h);
    h.get_by_label("Unlock\u{2026}").click();
    h.run_steps(4);
    h.get_by_label("Cancel").click();
    h.run_steps(6);
    assert!(!h.state().state.confirm.is_open());
    assert!(h.state().view.unlock_calls().is_empty());
    assert!(!h.state().state.toasts.iter().any(|t| t.text.contains("unlocked")));
}

#[test]
fn saving_a_snapshot_adds_it_to_the_store_and_the_header_shows_its_date() {
    let mut h = harness(HardwareView::demo());
    assert_eq!(h.state().view.stored_count(), 2);
    h.get_by_label("Save snapshot").click();
    pump(&mut h, |w| w.view.stored_count() == 3);
    assert_eq!(h.state().view.stored_count(), 3);
    assert!(has(&h, "Snapshot saved 2026-12-20 03:00:00 UTC"), "{:?}", texts(&h));
    assert!(h.state().state.toasts.iter().any(|t| t.text.starts_with("Snapshot saved (2026-12-20 03:00:00 UTC)")));
    // the list shows it, and the unreadable file as read failed
    h.get_by_label_contains("Saved snapshots (3)").click();
    h.run_steps(4);
    assert!(has(&h, "20251101T080000Z-0badf00d"), "{:?}", texts(&h));
    assert!(has(&h, "read failed"));
}

#[test]
fn a_failing_save_tells_the_user_and_keeps_the_view_usable() {
    let mut h = harness(HardwareView::demo_save_fails(Missing::permission_denied(
        "/home/demo/.local/share/hypsicare is read-only",
    )));
    h.get_by_label("Save snapshot").click();
    pump(&mut h, |w| w.state.toasts.iter().any(|t| t.text.contains("Could not save")));
    assert!(
        h.state()
            .state
            .toasts
            .iter()
            .any(|t| t.text.contains("Could not save the snapshot: /home/demo/.local/share/hypsicare is read-only"))
    );
    assert_eq!(h.state().view.stored_count(), 2);
    assert!(has(&h, "Save snapshot"));
}

#[test]
fn compare_mode_shows_only_the_changes_old_to_new_with_notable_ones_highlighted() {
    let mut h = harness(HardwareView::demo());
    compare_with_baseline(&mut h);
    let (total, notable) = h.state().view.compare_counts().expect("comparing");
    assert!(total >= 8 && notable >= 4, "{total} changes, {notable} notable");
    assert!(has(&h, "Compare mode") && has(&h, "Exit compare") && has(&h, "Notable only"));
    assert!(has_part(&h, "notable"), "{:?}", texts(&h));
    assert!(has_part(&h, "Snapshot of 2026-12-18 03:00:00 UTC against the current scan"));
    // old and new values, with the class of each notable change
    for s in [
        "F52",
        "F53d",
        "0x8701030",
        "0x8701034",
        "7.3.5-200.nobara.fc44.x86_64",
        "615.70.01",
        "615.78.08",
        "022",
        "023",
    ] {
        assert!(has(&h, s), "{s:?} is missing from the changes: {:?}", texts(&h));
    }
    for class in ["BIOS", "microcode", "kernel", "GPU driver", "drive firmware"] {
        assert!(has(&h, class), "class chip {class:?} is missing");
    }
    // in the words of the sections, never the names of the inventory's fields
    for t in texts(&h) {
        let raw = ["=", "_", "OpenKernelModule"].iter().any(|r| t.contains(r))
            && !t.contains("x86_64")
            && t != "nvidia, nvidia_drm";
        assert!(!raw, "an internal name: {t:?}");
    }
    assert_eq!(count(&h, "615.78.08"), 4, "one line for the GPU and one for its modules: {:?}", texts(&h));
    assert!(has(&h, "Module version, NVIDIA driver, NVIDIA library (NVML)"), "{:?}", texts(&h));
    assert!(!has(&h, "Expand all") && !has(&h, "Collapse all"), "there is nothing to expand");
    // sections are replaced by the list of changes: unchanged facts are not repeated
    assert!(!has(&h, "Caches") && !has(&h, "Motherboard"));
    assert!(!has(&h, "CT1000MX500SSD1"), "an unchanged drive model is not listed");
    // the filter keeps only the notable ones
    h.get_by_label("Notable only").click();
    h.run_steps(4);
    assert!(!has(&h, "other"));
    // leaving compare mode brings the sections back
    h.get_by_label("Exit compare").click();
    h.run_steps(4);
    assert!(!h.state().view.is_comparing());
    assert!(has(&h, "Caches") && has(&h, "Motherboard"));
}

#[test]
fn comparing_with_an_identical_snapshot_says_nothing_differs() {
    let mut h = harness(HardwareView::demo());
    h.get_by_label("Save snapshot").click();
    pump(&mut h, |w| w.view.stored_count() == 3);
    h.get_by_label("Compare with").click();
    h.run_steps(3);
    h.get_by_label("2026-12-20 03:00:00 UTC").click();
    pump(&mut h, |w| w.view.is_comparing());
    assert_eq!(h.state().view.compare_counts(), Some((0, 0)));
    assert!(has(&h, "No changes"), "{:?}", texts(&h));
    assert!(has(&h, "Nothing differs from that snapshot."));
    assert!(!has(&h, "Notable only"), "no filter when there is nothing to filter");
}

#[test]
fn an_unreadable_snapshot_cannot_be_compared_with() {
    let mut h = harness(HardwareView::demo());
    h.get_by_label("Compare with").click();
    h.run_steps(3);
    assert!(has_part(&h, "20251101T080000Z-0badf00d (unreadable)"), "{:?}", texts(&h));
    let n = h.get_by_label_contains("(unreadable)");
    assert!(n.accesskit_node().is_disabled());
}

#[test]
fn an_empty_store_says_so_and_offers_nothing_to_compare_with() {
    let mut h = harness(HardwareView::demo_empty_store());
    assert!(has(&h, "No snapshot saved yet"), "{:?}", texts(&h));
    h.get_by_label("Compare with").click();
    h.run_steps(3);
    assert!(has(&h, "No saved snapshots"));
    assert!(!h.state().view.is_comparing());
}

#[test]
fn a_failed_scan_is_explained_and_can_be_retried_without_losing_the_page() {
    let mut h = harness(HardwareView::demo_scan_fails(Missing::error("sysfs is unreadable: Input/output error")));
    assert!(h.state().view.scan_error().is_some());
    assert!(!h.state().view.has_scan());
    assert!(has(&h, "Could not read the hardware inventory"), "{:?}", texts(&h));
    assert!(has_part(&h, "sysfs is unreadable: Input/output error"));
    // nothing to save or compare, and no section is drawn from nothing
    assert!(h.get_by_label("Save snapshot").accesskit_node().is_disabled());
    assert!(!has(&h, "Caches"));
    let before = h.state().view.scans();
    h.get_by_label("Try again").click();
    pump(&mut h, |w| w.view.scan_error().is_some());
    assert_eq!(h.state().view.scans(), before);
    assert!(has(&h, "Could not read the hardware inventory"));
}

#[test]
fn rescanning_reads_again_and_keeps_compare_mode_current() {
    let mut h = harness(HardwareView::demo());
    compare_with_baseline(&mut h);
    let scans = h.state().view.scans();
    h.get_by_label("Refresh").click();
    pump(&mut h, |w| w.view.scans() > scans);
    pump(&mut h, |w| w.view.is_comparing());
    assert!(h.state().view.is_comparing());
    assert!(h.state().view.compare_counts().is_some_and(|(t, _)| t >= 8));
}

#[test]
fn the_real_collector_over_a_fixture_tree_lists_saves_and_compares_without_running_tools() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hypsicare-inventory/tests/fixtures/amd-desktop-nvidia");
    assert!(root.is_dir(), "fixture tree missing: {}", root.display());
    let home = Home::new(true);
    let snapshots_dir = home.paths.snapshots_dir();
    let view = HardwareView::over_fixture(SysRoot::new(root), home.paths.clone());
    let mut h = harness_with(view, (1280.0, 2600.0), ThemeKind::Dark, false);
    assert!(h.state().view.has_scan(), "{:?}", h.state().view.scan_error());
    assert!(!has(&h, "demo data"), "a real read is not labelled synthetic");
    assert!(has(&h, "No snapshot saved yet"));
    expand_all(&mut h);
    assert!(has(&h, "AB350M-DS3H-CF"), "{:?}", texts(&h));
    // tools were not run: tool-backed fields say so
    assert!(has_part(&h, "not available"));
    h.get_by_label("Save snapshot").click();
    pump(&mut h, |w| w.view.stored_count() == 1);
    assert_eq!(
        std::fs::read_dir(&snapshots_dir).expect("snapshots dir").count(),
        1,
        "one file in {}",
        snapshots_dir.display()
    );
    assert!(has_part(&h, "Snapshot saved 2"), "{:?}", texts(&h));
    h.get_by_label("Compare with").click();
    h.run_steps(3);
    let item = h.state().view.stored_count();
    assert_eq!(item, 1);
    let entry = texts(&h)
        .into_iter()
        .find(|t| t.ends_with(" UTC") && !t.starts_with("Snapshot") && !t.starts_with("Scanned") && t.len() == 23)
        .expect("one entry in the list");
    h.get_by_label(&entry).click();
    pump(&mut h, |w| w.view.is_comparing());
    assert_eq!(h.state().view.compare_counts(), Some((0, 0)), "the saved snapshot is the current scan");
    drop(home);
}

#[test]
fn light_theme_and_a_narrow_window_still_render_every_section() {
    let mut h = harness_with(HardwareView::demo(), (760.0, 700.0), ThemeKind::Light, true);
    expand_all(&mut h);
    assert!(has(&h, "Hardware") && has(&h, "Save snapshot"));
    assert!(has(&h, "PCIe devices") && has(&h, "x8 @ 8000 MT/s"));
}

/// Accessible nodes that reach past the sides of a `width` wide view.
fn past_the_sides(h: &Harness<'static, World>, width: f64) -> Vec<String> {
    h.query_all(egui_kittest::kittest::By::new())
        .filter_map(|n| {
            let a = n.accesskit_node();
            let b = a.bounding_box()?;
            (b.x1 > width + 1.0 || b.x0 < -9.0)
                .then(|| format!("{:?} {:?} {:.0}..{:.0}", a.label(), a.value(), b.x0, b.x1))
        })
        // egui's root reaches 8 px past every edge
        .filter(|s| !s.starts_with("None None -8.."))
        .collect()
}

#[test]
fn every_section_and_the_comparison_fit_a_narrow_view_without_scrolling_sideways() {
    let mut h = harness_with(HardwareView::demo(), (448.0, 6000.0), ThemeKind::Dark, true);
    expand_all(&mut h);
    h.run_steps(20);
    let over = past_the_sides(&h, 448.0);
    assert!(over.is_empty(), "{over:?}");
    // the wide tables are now one labelled list per item
    assert!(count(&h, "Link now") > 1, "PCI devices are listed one by one: {:?}", texts(&h));
    compare_with_baseline(&mut h);
    h.run_steps(10);
    let over = past_the_sides(&h, 448.0);
    assert!(over.is_empty(), "compare: {over:?}");
}

#[test]
fn go_to_section_opens_the_section_and_brings_it_into_view() {
    let mut h = harness_with(HardwareView::demo(), (448.0, 480.0), ThemeKind::Dark, true);
    assert!(!has(&h, "Loaded drivers"), "the last section starts closed");
    h.get_by_label("Go to section").click();
    h.run_steps(4);
    // the menu's entry, not the section's own title far below the window
    h.query_all_by_label("Kernel, distribution & drivers")
        .find(|n| n.rect().max.y < 480.0)
        .expect("the menu entry is inside the window")
        .click();
    h.run_steps(60);
    let y = h.get_by_label("Kernel, distribution & drivers").rect().min.y;
    assert!((0.0..240.0).contains(&y), "the section's title is near the top: {y}");
    assert!(has(&h, "Loaded drivers"), "{:?}", texts(&h));
}

/// Renders screenshots of states the `--screenshot` command cannot reach when `HYPSICARE_SHOT_DIR` is set.
#[test]
fn screenshots_of_view_states_when_asked() {
    let Some(dir) = std::env::var_os("HYPSICARE_SHOT_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("shot dir");
    for (kind, name) in [(ThemeKind::Dark, "dark"), (ThemeKind::Light, "light"), (ThemeKind::Black, "black")] {
        for (case, tall) in [("expanded", true), ("compare", false), ("failed", false)] {
            let view = if case == "failed" {
                HardwareView::demo_scan_fails(Missing::permission_denied("/sys is hidden"))
            } else {
                HardwareView::demo()
            };
            let size = if tall { egui::vec2(1090.0, 5400.0) } else { egui::vec2(1090.0, 900.0) };
            let mut h = Harness::builder()
                .with_size(size)
                .with_context_setup(move |ctx| Theme::of(kind).apply(ctx))
                .wgpu_setup(hypsicare_app::headless::software_setup())
                .build_ui_state(
                    |ui, w: &mut World| {
                        w.state.theme.apply(ui.ctx());
                        ui.set_style(ui.ctx().global_style());
                        let bg = w.state.theme.tokens.bg_window;
                        egui::Frame::new().fill(bg).inner_margin(egui::Margin::symmetric(16, 0)).show(ui, |ui| {
                            ui.set_min_size(ui.available_size());
                            {
                                let mut ctx = ViewCtx::new(&mut w.state, &mut w.services);
                                w.view.ui(ui, &mut ctx);
                            }
                            confirm_dialog(ui.ctx(), &mut w.state.confirm);
                        });
                    },
                    world(view, kind, true),
                );
            pump(&mut h, |w| w.view.scans() > 0 || w.view.scan_error().is_some());
            pump(&mut h, |w| w.view.stored_loaded());
            if tall {
                expand_all(&mut h);
            }
            if case == "compare" {
                compare_with_baseline(&mut h);
            }
            h.run_steps(4);
            let img = h.render().expect("render");
            img.save(dir.join(format!("hardware-{case}-{name}.png"))).expect("save png");
        }
    }
}

/// Whether every node labelled `label` is drawn whole: none is scrolled out of a box inside the page.
fn all_wholly_shown(h: &Harness<'static, World>, label: &str) -> bool {
    let shown: Vec<(egui::Rect, egui::Rect)> = h.ctx.viewport(|v| {
        v.prev_pass.widgets.layers().flat_map(|(_, l)| l.iter().map(|w| (w.rect, w.interact_rect))).collect()
    });
    let mut nodes = h.query_all_by_label(label).peekable();
    nodes.peek().is_some()
        && nodes.all(|n| {
            let r = n.rect();
            shown.iter().any(|(w, s)| (w.min - r.min).length() < 1.0 && s.height() >= w.height() - 0.5)
        })
}

#[test]
fn a_short_list_is_shown_in_full_at_medium_and_narrow_widths() {
    for width in [320.0, 480.0, 640.0, 870.0] {
        let mut h = harness_with(HardwareView::demo(), (width, 9000.0), ThemeKind::Dark, true);
        expand_all(&mut h);
        h.run_steps(30);
        for address in [
            "0000:00:00.0",
            "0000:00:01.3",
            "0000:00:03.1",
            "0000:04:00.0",
            "0000:08:00.0",
            "0000:08:00.1",
            "0000:0a:00.0",
        ] {
            assert!(all_wholly_shown(&h, address), "{width}: {address} is missing or in a box");
        }
        assert!(all_wholly_shown(&h, "degraded"), "{width}");
        let over = past_the_sides(&h, f64::from(width));
        assert!(over.is_empty(), "{width}: {over:?}");
    }
}

#[test]
fn a_medium_width_keeps_the_table_and_says_which_columns_it_left_out() {
    let mut h = harness_with(HardwareView::demo(), (870.0, 3600.0), ThemeKind::Dark, true);
    expand_all(&mut h);
    h.run_steps(30);
    assert_eq!(h.query_all_by_label("Link now").count(), 1, "one table, one header");
    assert!(has_part(&h, "Hidden at this width: "), "{:?}", texts(&h));
    // the value left out is in the tooltip of the row's first value
    assert!(!has_part(&h, "VGA compatible control"));
    let address = h.query_all_by_label("0000:08:00.0").last().expect("the PCIe row").rect();
    h.hover_at(address.center());
    h.run_steps(20);
    assert!(has_part(&h, "VGA compatible control"), "{:?}", texts(&h));
}

#[test]
fn a_wide_window_uses_columns_and_keeps_running_text_narrow() {
    let mut h = harness_with(HardwareView::demo(), (2300.0, 3600.0), ThemeKind::Dark, true);
    expand_all(&mut h);
    h.run_steps(30);
    let text = h.get_by_label_contains("readable by root only. Hypsicare can read them").rect();
    assert!(text.width() < 800.0, "{text:?}");
    let mut drivers = h.query_all_by_label("PCI address").map(|n| n.rect());
    let first = drivers.next().expect("a GPU card");
    assert!(drivers.any(|r| (r.min.y - first.min.y).abs() < 1.0), "the GPU cards are side by side");
    let over = past_the_sides(&h, 2300.0);
    assert!(over.is_empty(), "{over:?}");
}

/// A real machine has far more modules than the demo: the long list scrolls in a box that says so, in the wide
/// form and in the narrow one, and nothing reaches past the sides.
#[test]
fn a_long_list_scrolls_in_a_box_that_says_so() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../hypsicare-inventory/tests/fixtures/amd-desktop-nvidia");
    for width in [320.0, 870.0, 1280.0] {
        let copy = tempfile::tempdir().expect("tempdir");
        let root = copy.path().join("root");
        let done = std::process::Command::new("cp").arg("-a").arg(&fixture).arg(&root).status().expect("cp");
        assert!(done.success());
        let extra: String = (0..150).map(|i| format!("demo_mod_{i:03} 16384 0 - Live 0x0000000000000000\n")).collect();
        let modules = root.join("proc/modules");
        let text = std::fs::read_to_string(&modules).expect("modules");
        std::fs::write(&modules, text + &extra).expect("write modules");
        let home = Home::new(true);
        let view = HardwareView::over_fixture(SysRoot::new(root), home.paths.clone());
        // so low that most of the 150 modules do not fit into the box, which is 70 % of the window high
        let mut h = harness_with(view, (width, 2400.0), ThemeKind::Dark, false);
        // only the section with the long list, or it would be below the window's edge
        h.get_by_label("Collapse all").click();
        h.run_steps(10);
        h.get_by_label("Kernel, distribution & drivers").click();
        h.run_steps(30);
        assert!(has(&h, "Scroll inside the box for more"), "{width}: {:?}", texts(&h));
        let over = past_the_sides(&h, f64::from(width));
        assert!(over.is_empty(), "{width}: {over:?}");
        // the box holds the list: the last module is not on screen until the box is scrolled
        assert!(!all_wholly_shown(&h, "demo_mod_149"), "{width}");
    }
}
