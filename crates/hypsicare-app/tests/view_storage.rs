//! The Storage view inside the whole application, demo data, no window. The confirmation dialog is the
//! shell's own. Interactions that must prove which argv reached the helper live in the view's unit tests,
//! where the demo helper's log is reachable.

mod common;

use common::{Home, all_texts, demo_init};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_app::headless::{Shell, harness, settle};
use hypsicare_app::nav::ViewId;
use hypsicare_app::theme::ThemeKind;
use std::time::{Duration, Instant};

const FOOTER: &str = "Hypsicare never writes to raw devices, edits partitions, or repairs filesystems.";

fn open_storage_sized(size: (f32, f32), render: bool, theme: Option<ThemeKind>) -> (Harness<'static, Shell>, Home) {
    let home = Home::new(true);
    let (mut init, _clock) = demo_init(&home);
    init.view = Some(ViewId::Storage);
    init.theme = theme;
    let mut h = harness(init, size, render);
    settle(&mut h, Duration::from_secs(10));
    wait_for(&mut h, "Drive reports: passed");
    (h, home)
}

fn open_storage() -> (Harness<'static, Shell>, Home) {
    open_storage_sized((1280.0, 2800.0), false, None)
}

fn has(h: &Harness<'static, Shell>, text: &str) -> bool {
    h.query_all_by_label_contains(text).count() > 0
}

fn wait_for(h: &mut Harness<'static, Shell>, text: &str) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        h.step();
        if has(h, text) {
            h.run_steps(2);
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

fn click(h: &mut Harness<'static, Shell>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(3);
}

#[test]
fn the_tree_shows_classes_usage_virtual_layers_and_the_fixed_footer() {
    let (h, _home) = open_storage();
    for class in ["NVMe", "SATA SSD", "HDD", "USB", "virtual"] {
        assert!(has(&h, class), "device class {class:?} is not on screen");
    }
    for name in ["nvme0n1", "nvme0n1p2", "dm-0", "/boot/efi", "/home", "/data", "/srv/media"] {
        assert!(has(&h, name), "{name} is not in the tree");
    }
    assert!(has(&h, "71 %") && has(&h, "88 %"), "usage bars carry their percentage");
    assert!(has(&h, "Synthetic demo data"));
    assert!(has(&h, FOOTER));
    assert!(has(&h, "Scan note: needs permission"), "a degraded scan says what it could not read");
}

#[test]
fn the_first_drive_shows_the_health_panel_with_the_exact_rows() {
    let (h, _home) = open_storage();
    for row in [
        "Overall",
        "Temperature",
        "Wear",
        "Media errors",
        "Reallocated sectors",
        "Pending sectors",
        "Power-on hours",
        "Unsafe shutdowns",
    ] {
        assert!(has(&h, row), "health row {row:?} is missing");
    }
    assert!(has(&h, "Drive reports: passed"));
    assert!(has(&h, "0 errors"), "a measured zero is shown as a measured zero");
    assert!(has(&h, "4210 h (175 days)"));
    assert!(has(&h, "Self-test") && has(&h, "Related kernel events") && has(&h, "SMART attributes"));
}

#[test]
fn every_unavailable_state_is_spelled_out_and_none_is_a_number() {
    let (mut h, _home) = open_storage();
    // NVMe: the ATA-only rows are unsupported, not zero.
    assert!(has(&h, "unsupported"));
    for (device, words) in [
        ("sda", "needs permission"),
        ("sdc", "asleep"),
        ("sdd", "unsupported"),
        ("sde", "read failed"),
        ("zram0", "not present"),
    ] {
        click(&mut h, device);
        assert!(wait_for(&mut h, words), "{device}: state {words:?} is not on screen");
        let texts = all_texts(&h);
        for t in &texts {
            let t = t.trim();
            assert!(
                !matches!(t, "0 errors" | "0 sectors" | "0 h" | "0.0 \u{b0}C"),
                "{device}: an unavailable reading is drawn as a number: {t:?}"
            );
        }
    }
    // A mount whose usage cannot be read shows the state in place of the bar.
    assert!(has(&h, "/mnt/archive"));
}

#[test]
fn a_drive_that_reports_problems_is_described_as_evidence_with_events_linked() {
    // Tall enough that the event list at the bottom of the page is inside the viewport.
    let (mut h, _home) = open_storage_sized((1280.0, 4000.0), false, None);
    click(&mut h, "sdb");
    assert!(wait_for(&mut h, "8 sectors"));
    assert!(has(&h, "2 sectors"));
    assert!(has(&h, "Drive reports: passed"), "the drive's own claim is quoted");
    assert!(has(&h, "evidence worth investigating"));
    assert!(has(&h, "Problems detected"), "a failed drive self-test is worded as detected problems");
    assert!(has(&h, "the drive reported: read failure"));
    assert!(has(&h, "Interrupted"));
    assert!(!has(&h, "Healthy") && !has(&h, "PASS") && !has(&h, "Errors verified"));
    assert!(has(&h, "I/O error, dev sdb"), "related kernel events are listed");
    let link = h.query_all_by_role_and_label(Role::Link, "Open event (evidence link)").next().expect("a link");
    link.click();
    h.run_steps(4);
    assert_eq!(h.state().app.as_ref().expect("app").current_view(), ViewId::Events);
}

#[test]
fn the_attribute_table_filters_and_sorts() {
    // tall enough that the table at the end of the page is inside the viewport
    let (mut h, _home) = open_storage_sized((1280.0, 4000.0), false, None);
    click(&mut h, "sdb");
    assert!(wait_for(&mut h, "Reallocated_Sector_Ct"));
    assert!(has(&h, "11 of 11 shown"));
    let input = h.query_all_by_role(Role::TextInput).last().expect("the filter field");
    input.click();
    input.type_text("pending");
    h.run_steps(4);
    assert!(has(&h, "1 of 11 shown"), "the filter narrows the table");
    assert!(has(&h, "Current_Pending_Sector"));
    assert!(!has(&h, "Raw_Read_Error_Rate"));
    click(&mut h, "Clear");
    assert!(has(&h, "11 of 11 shown"));
    click(&mut h, "Attribute");
    assert!(has(&h, "Attribute (asc)"), "a click on a header sorts by it");
}

#[test]
fn the_attribute_table_shows_every_row_without_scrolling() {
    for (device, last, width) in [
        ("nvme0n1", "Temperature sensor 2", 1280.0),
        ("sdb", "UDMA_CRC_Error_Count", 1280.0),
        ("sdb", "UDMA_CRC_Error_Count", 480.0),
    ] {
        let (mut h, _home) = open_storage_sized((width, 6000.0), false, None);
        pick(&mut h, device);
        assert!(wait_for(&mut h, last), "{device} at {width}");
        h.run_steps(3);
        let row = h.get_by_label(last).rect();
        let next = h.get_by_label("Self-test").rect();
        // the padding of both cards and the gap between them, and no hole
        let below = next.top() - row.bottom();
        assert!((40.0..56.0).contains(&below), "{device} at {width}: {below} below the last row");
    }
}

#[test]
fn the_unlock_flow_shows_the_exact_command_before_anything_runs() {
    let (mut h, _home) = open_storage();
    click(&mut h, "sda");
    assert!(wait_for(&mut h, "Unlock SMART read\u{2026}"));
    assert!(has(&h, "Command: pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda"));
    click(&mut h, "Unlock SMART read\u{2026}");
    assert!(
        has(&h, "pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda"),
        "the dialog shows the command"
    );
    assert!(has(&h, "A system password prompt (pkexec) will follow."));
    click(&mut h, "Cancel");
    assert!(has(&h, "needs permission"), "cancelling leaves the drive locked");
    click(&mut h, "Unlock SMART read\u{2026}");
    click(&mut h, "Unlock SMART read");
    assert!(wait_for(&mut h, "life remaining"), "the unlocked health is shown");
    assert!(has(&h, "Wear_Leveling_Count"));
}

#[test]
fn self_tests_go_through_the_dialog_and_progress_is_shown() {
    let (mut h, _home) = open_storage();
    let abort = h.get_by_label("Abort");
    assert!(abort.accesskit_node().is_disabled(), "there is nothing to abort while no test runs");
    click(&mut h, "Extended");
    assert!(has(&h, "pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-selftest smart-selftest nvme0n1 extended"));
    assert!(has(&h, "about 40 min"), "the dialog says how long the drive says it takes");
    click(&mut h, "Start extended self-test");
    assert!(wait_for(&mut h, "extended self-test running"));
    assert!(!h.get_by_label("Abort").accesskit_node().is_disabled(), "abort is available while a test runs");
    click(&mut h, "Abort");
    assert!(has(&h, "pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-selftest smart-selftest nvme0n1 abort"));
    click(&mut h, "Abort self-test");
    assert!(wait_for(&mut h, "Interrupted"), "the aborted test is in the history");
}

#[test]
fn a_virtual_device_names_the_drives_behind_it_and_links_to_them() {
    let (mut h, _home) = open_storage();
    click(&mut h, "dm-0");
    assert!(wait_for(&mut h, "Backed by"));
    assert!(has(&h, "a virtual device has no SMART data") || has(&h, "not present"));
    assert!(!has(&h, "Drive reports"));
    let link = h.query_all_by_role_and_label(Role::Link, "nvme0n1").next().expect("a link to the backing drive");
    link.click();
    h.run_steps(4);
    assert!(wait_for(&mut h, "Drive reports: passed"));
}

/// Clicks a row that may be scrolled out of the device list or the page.
fn pick(h: &mut Harness<'static, Shell>, device: &str) {
    h.get_by_label(device).scroll_to_me();
    h.run_steps(8);
    click(h, device);
}

/// `true` when a node with `label` lies wholly inside a window of `height` points.
fn in_view(h: &Harness<'static, Shell>, label: &str, height: f32) -> bool {
    h.query_all_by_label_contains(label).any(|n| {
        let r = n.rect();
        r.top() >= 0.0 && r.bottom() <= height
    })
}

#[test]
fn a_drive_with_findings_says_so_on_the_first_screen_and_leads_to_them() {
    for (w, height) in [(1280.0, 800.0), (800.0, 600.0)] {
        let (mut h, _home) = open_storage_sized((w, height), false, None);
        pick(&mut h, "sdb");
        assert!(wait_for(&mut h, "findings, most serious:"), "{w}x{height}");
        h.run_steps(6);
        assert!(in_view(&h, "findings, most serious:", height), "{w}x{height}: the line is off screen");
        assert!(!in_view(&h, "not a certification of the drive", height), "the Findings card starts further down");
        // the short-list layout repeats the line above the list: press the one that is on screen
        let link = h
            .query_all_by_label_contains("findings, most serious:")
            .find(|n| n.rect().top() >= 0.0 && n.rect().bottom() <= height)
            .expect("the line");
        link.click();
        h.run_steps(8);
        assert!(in_view(&h, "Findings", height), "{w}x{height}: the link did not reach the findings");
    }
}

/// A long finding title wraps: it must not make the drive's cards wider than the page.
#[test]
fn the_panels_of_a_drive_with_findings_fit_a_narrow_page() {
    for width in [360.0, 480.0, 640.0] {
        let (mut h, _home) = open_storage_sized((width, 3000.0), false, None);
        pick(&mut h, "sdb");
        assert!(wait_for(&mut h, "findings, most serious:"), "{width}");
        h.run_steps(6);
        for label in ["findings, most serious:", "Firmware", "the drive's own self-assessment"] {
            for n in h.query_all_by_label_contains(label) {
                assert!(n.rect().right() <= width, "{width}: {label:?} ends at {}", n.rect().right());
            }
        }
    }
}

#[test]
fn a_short_list_layout_names_the_selected_drive_above_the_list() {
    let (mut h, _home) = open_storage_sized((800.0, 600.0), false, None);
    h.run_steps(4);
    for label in ["Selected drive", "Drive reports: passed", "Show details"] {
        assert!(in_view(&h, label, 600.0), "{label} is not on the first screen");
    }
    click(&mut h, "Show details");
    h.run_steps(8);
    assert!(in_view(&h, "Firmware", 600.0), "Show details did not scroll to the drive's panels");
}

#[test]
fn beside_the_panels_the_device_list_keeps_the_height_of_the_page() {
    for size in [(1920.0, 1080.0), (2560.0, 1440.0)] {
        let (mut h, _home) = open_storage_sized(size, false, None);
        h.run_steps(4);
        // the last rows of the list: they are out of it when the list is cut to a couple of rows
        for row in ["sde", "zram0", "/tmp"] {
            assert!(in_view(&h, row, size.1), "{size:?}: {row} is not on screen");
        }
    }
}

/// Writes screenshots of selected drives when `HYPSICARE_SHOT_DIR` names a directory; does nothing otherwise.
#[test]
fn screenshots_when_asked() {
    let Some(dir) = std::env::var_os("HYPSICARE_SHOT_DIR") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("shot dir");
    for (theme, name) in [(ThemeKind::Dark, "dark"), (ThemeKind::Light, "light"), (ThemeKind::Black, "black")] {
        for (device, size) in [
            ("sdb", (1280.0, 2400.0)),
            ("sdb", (1280.0, 800.0)),
            ("sdb", (800.0, 600.0)),
            ("sda", (800.0, 600.0)),
            ("sda", (1280.0, 1500.0)),
            ("dm-0", (1280.0, 900.0)),
            ("sdb", (480.0, 5000.0)),
            ("sda", (800.0, 3000.0)),
            ("dm-0", (640.0, 2200.0)),
        ] {
            let (mut h, _home) = open_storage_sized(size, true, Some(theme));
            pick(&mut h, device);
            wait_for(&mut h, if device == "dm-0" { "Backed by" } else { "Health" });
            h.run_steps(3);
            let img = h.render().expect("render");
            img.save(dir.join(format!("storage-{device}-{}x{}-{name}.png", size.0, size.1))).expect("save");
        }
        // A self-test in progress, narrow.
        let (mut h, _home) = open_storage_sized((480.0, 3600.0), true, Some(theme));
        click(&mut h, "Short");
        click(&mut h, "Start short self-test");
        wait_for(&mut h, "self-test running");
        h.run_steps(2);
        let img = h.render().expect("render");
        img.save(dir.join(format!("storage-running-{name}.png"))).expect("save");
    }
}
