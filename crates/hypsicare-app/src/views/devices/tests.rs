use super::demo::{DemoDevices, data};
use super::*;
use crate::views::services::ui::testkit::{H, NOW_MS, harness, texts, wait};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};

const SIZE: (f32, f32) = (1100.0, 1000.0);

fn loaded(view: DevicesView) -> H<DevicesView> {
    let mut h = harness(view, SIZE);
    wait(&mut h, "the device list", |v, _| v.loaded_once && !v.load.is_loading());
    h
}

fn has(h: &H<DevicesView>, needle: &str) -> bool {
    texts(h).iter().any(|t| t.contains(needle))
}

fn row<'a>(v: &'a DevicesView, key: &str) -> &'a Row {
    v.rows.iter().find(|r| r.key == key).unwrap_or_else(|| panic!("no row {key}"))
}

fn select(h: &mut H<DevicesView>, label: &str, key: &str) {
    h.get_by_label(label).click();
    h.run_steps(4);
    assert_eq!(h.state().0.selected_key(), Some(key));
}

#[test]
fn findings_are_linked_to_the_device_module_or_package_they_are_about() {
    let rows = build_rows(&data(NOW_MS));
    let by = |k: &str| rows.iter().find(|r| r.key == k).unwrap_or_else(|| panic!("no row {k}"));
    assert_eq!(by("pci:0000:03:00.0").issues, [DeviceIssueKind::FirmwareLoadFailed, DeviceIssueKind::UpdateAvailable]);
    assert_eq!(by("pci:0000:01:00.0").issues, [DeviceIssueKind::SuspectedConflict]);
    assert_eq!(by("pci:0000:06:00.0").issues, [DeviceIssueKind::NoDriver]);
    assert_eq!(by("usb:1-4").issues, [DeviceIssueKind::FirmwareLoadFailed]);
    assert!(by("pci:0000:04:00.0").issues.is_empty());
    // a module failure and the kernel taint belong to no device and get rows of their own
    assert_eq!(rows.iter().filter(|r| r.device_index.is_none()).count(), 2);
    assert_eq!(rows.len(), 13 + 2);
    // every finding is linked somewhere
    let linked: usize = rows.iter().map(|r| r.findings.len()).sum();
    assert_eq!(linked, data(NOW_MS).analysis.findings.len());
}

#[test]
fn the_demo_machine_shows_every_data_state_in_the_design_words() {
    let h = loaded(DevicesView::demo());
    for needle in [
        "No driver bound (3)",
        "Load failures (3)",
        "Suspected conflicts (1)",
        "Updates available (1)",
        "Demo Wi-Fi 6E adapter",
        "pci:0000:03:00.0",
        "rtw89_8852be",
        "none bound",
    ] {
        assert!(has(&h, needle), "missing {needle:?}");
    }
    for words in ["not present", "unsupported", "read failed"] {
        assert!(has(&h, words), "no cell shows {words:?}");
    }
    // the sleeping GPU and the unreadable modalias are in the detail panel of their rows
    let (v, _) = h.state();
    let gpu = row(v, "pci:0000:01:00.0");
    let d = &v.load.value().expect("data").snapshot.devices[gpu.device_index.expect("device")];
    assert!(matches!(&d.modalias, Reading::Unavailable(m) if m.kind == hypsicare_core::Unavailable::Asleep));
}

#[test]
fn unavailable_readings_are_never_printed_as_values() {
    let h = loaded(DevicesView::demo());
    let bad: Vec<_> =
        texts(&h).into_iter().filter(|t| matches!(t.as_str(), "0" | "0 B" | "n/a" | "-" | "unknown")).collect();
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn the_first_problem_is_selected_and_the_filter_chips_narrow_the_table() {
    let mut h = loaded(DevicesView::demo());
    assert_eq!(h.state().0.selected_key(), Some("pci:0000:01:00.0"));
    let total = h.state().0.table.len();
    assert_eq!(total, 15);
    for (chip, expect) in
        [("No driver bound", 3), ("Load failures", 3), ("Suspected conflicts", 1), ("Updates available", 1)]
    {
        h.get_by_label_contains(chip).click();
        h.run_steps(3);
        assert_eq!(h.state().0.table.len(), expect, "{chip}");
        h.get_by_label_contains(chip).click();
        h.run_steps(3);
        assert_eq!(h.state().0.table.len(), total, "{chip} off");
    }
    // two chips narrow further (and, not or)
    h.get_by_label_contains("Load failures").click();
    h.get_by_label_contains("Updates available").click();
    h.run_steps(3);
    assert_eq!(h.state().0.table.len(), 1);
    h.get_by_label("Clear filters").click();
    h.run_steps(3);
    assert_eq!(h.state().0.table.len(), total);
}

#[test]
fn changing_a_filter_over_the_narrow_details_shows_the_list_again() {
    let mut h = harness(DevicesView::demo(), (600.0, 1000.0));
    wait(&mut h, "the device list", |v, _| v.loaded_once && !v.load.is_loading());
    h.get_by_label_contains("Show details").click();
    h.run_steps(4);
    h.get_by_label("Back to the list");
    h.get_by_label_contains("Load failures").click();
    h.run_steps(4);
    assert!(h.query_by_label("Back to the list").is_none(), "the filtered list is what changed");
    assert_eq!(h.state().0.table.len(), 3);
}

#[test]
fn searching_matches_name_class_address_and_module() {
    let mut h = loaded(DevicesView::demo());
    h.get_by_role(Role::TextInput).click();
    h.run_steps(2);
    h.get_by_role(Role::TextInput).type_text("btusb");
    h.run_steps(4);
    assert_eq!(h.state().0.table.len(), 1);
    assert_eq!(h.state().0.table.row(0).map(|r| r.key.as_str()), Some("usb:1-4"));
}

#[test]
fn sorting_by_a_column_header_orders_the_rows() {
    let mut h = loaded(DevicesView::demo());
    h.get_by_role_and_label(Role::Button, "Class").click();
    h.run_steps(3);
    let (v, _) = h.state();
    let classes: Vec<&str> = (0..v.table.visible_len())
        .filter_map(|i| v.table.row(v.table.view_indices()[i]))
        .map(|r| r.class.as_str())
        .collect();
    let mut sorted = classes.clone();
    sorted.sort_unstable();
    assert_eq!(classes, sorted);
}

#[test]
fn the_detail_panel_lists_the_evidence_events_the_finding_and_the_proposed_command() {
    let mut h = loaded(DevicesView::demo());
    select(&mut h, "Demo Wi-Fi 6E adapter", "pci:0000:03:00.0");
    for needle in [
        "Firmware rtw89/rtw8852b_fw-1.bin did not load for the Wi-Fi adapter",
        "Verified",
        "Direct firmware load for rtw89/rtw8852b_fw-1.bin failed with error -2",
        "Missing: Whether /lib/firmware holds a newer file under another name.",
        "modprobe -r rtw89_8852be",
        "dnf upgrade --refresh linux-firmware",
        "20261101-1",
    ] {
        assert!(has(&h, needle), "the detail panel lacks {needle:?}");
    }
    // evidence links point at the events
    assert!(h.query_all_by_label_contains("event 1 (evidence link)").count() >= 1);
    // every proposed command can be copied
    assert!(h.query_all_by_role_and_label(Role::Button, "Copy").count() >= 2);
}

#[test]
fn apply_goes_through_the_confirm_dialog_and_calls_the_provider_with_the_exact_command() {
    let mut h = loaded(DevicesView::demo_applying());
    // the nouveau/nvidia conflict is selected
    assert!(h.state().0.applied_commands().is_empty());
    h.get_by_role_and_label(Role::Button, "Apply\u{2026}").click();
    h.run_steps(4);
    assert_eq!(
        h.query_all_by_label("modprobe -r nouveau").count(),
        2,
        "the panel and the dialog show the same command"
    );
    assert!(h.query_all_by_label_contains("pkexec").count() >= 1, "the password prompt is announced");
    assert!(h.state().0.applied_commands().is_empty(), "nothing runs before the answer");
    h.get_by_label("Cancel").click();
    h.run_steps(4);
    assert!(h.state().0.applied_commands().is_empty());
    // confirm
    h.get_by_role_and_label(Role::Button, "Apply\u{2026}").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Apply").click();
    wait(&mut h, "the change", |v, _| v.last_outcome.is_some());
    assert_eq!(h.state().0.applied_commands(), ["modprobe -r nouveau"]);
    assert!(has(&h, "Done: modprobe -r nouveau"));
}

#[test]
fn a_failing_change_is_reported_and_leaves_the_view_usable() {
    let mut h = loaded(DevicesView::demo_failing_apply());
    h.get_by_role_and_label(Role::Button, "Apply\u{2026}").click();
    h.run_steps(4);
    h.get_by_role_and_label(Role::Button, "Apply").click();
    wait(&mut h, "the failure", |v, _| v.last_outcome.is_some());
    assert!(matches!(h.state().0.last_outcome, Some((_, Err(_)))));
    assert!(has(&h, "Failed: modprobe -r nouveau"));
    assert!(has(&h, "Operation not permitted"));
    wait(&mut h, "the rescan", |v, _| !v.load.is_loading());
    assert_eq!(h.state().0.table.len(), 15);
}

/// A provider like the real one: it shows the commands and refuses to run them.
struct CopyOnly(DemoDevices);

impl DevicesProvider for CopyOnly {
    fn load(&self, c: &CancelToken) -> Result<DevicesData, Missing> {
        self.0.load(c)
    }
    fn apply_blocker(&self) -> Option<String> {
        RealDevices.apply_blocker()
    }
    fn apply(&self, ch: &ProposedChange, c: &CancelToken) -> Result<String, String> {
        RealDevices.apply(ch, c)
    }
    fn is_demo(&self) -> bool {
        false
    }
    fn applied(&self) -> Vec<String> {
        self.0.applied()
    }
}

fn all_labels_equal(h: &H<DevicesView>, text: &str) -> bool {
    h.query_all(egui_kittest::kittest::By::new()).any(|n| n.accesskit_node().label().is_some_and(|l| l == text))
}

#[test]
fn when_changes_cannot_be_applied_the_commands_are_copy_only_and_apply_is_disabled() {
    let mut h = loaded(DevicesView::with_provider(Arc::new(CopyOnly(DemoDevices::new(NOW_MS)))));
    assert!(has(&h, "Hypsicare does not apply driver changes in this version."));
    assert!(!has(&h, "Nothing runs until you confirm"), "no wording that suggests Apply works");
    // a bare "needs root" beside a disabled button reads as "root would enable it"
    assert!(!all_labels_equal(&h, "needs root"), "the caption says whose command needs root");
    assert!(has(&h, "the command needs root"));
    assert!(h.query_all_by_role_and_label(Role::Button, "Copy").count() >= 1, "the command can be copied");
    assert!(h.get_by_role_and_label(Role::Button, "Apply\u{2026}").accesskit_node().is_disabled());
    h.get_by_role_and_label(Role::Button, "Apply\u{2026}").click();
    h.run_steps(3);
    assert!(!h.state().1.state.confirm.is_open());
    assert!(has(&h, "modprobe -r nouveau"), "the command is still shown");
    assert!(RealDevices.apply(&ProposedChange::new("x", ["true"], false), &CancelToken::new()).is_err());
}

#[test]
fn the_rail_badge_counts_problems_but_not_updates_or_taint() {
    let h = loaded(DevicesView::demo());
    assert_eq!(h.state().1.state.badges.get(&ViewId::Devices), Some(&Badge::Count(7)));
}

#[test]
fn a_failing_scan_says_why_instead_of_an_empty_table() {
    let h = loaded(DevicesView::demo_scan_error());
    assert!(has(&h, "read failed"));
    assert!(has(&h, "Input/output error"));
    assert_eq!(h.state().0.rows.len(), 0);
}

#[test]
fn a_machine_without_devices_renders_an_empty_state() {
    let h = loaded(DevicesView::demo_empty());
    assert!(has(&h, "No devices were found under /sys/bus."));
    assert!(has(&h, "Select a device to see its evidence and the changes that could help."));
}

#[test]
fn hostile_device_text_is_sanitised() {
    let mut d = data(NOW_MS);
    d.snapshot.devices[0].description = Some(format!("\u{202e}evil\u{1b}[31m {}", "x".repeat(4000)));
    struct Fixed(DevicesData);
    impl DevicesProvider for Fixed {
        fn load(&self, _c: &CancelToken) -> Result<DevicesData, Missing> {
            Ok(self.0.clone())
        }
        fn apply_blocker(&self) -> Option<String> {
            None
        }
        fn apply(&self, _c: &ProposedChange, _k: &CancelToken) -> Result<String, String> {
            Err(String::new())
        }
        fn is_demo(&self) -> bool {
            true
        }
        fn applied(&self) -> Vec<String> {
            Vec::new()
        }
    }
    let h = loaded(DevicesView::with_provider(Arc::new(Fixed(d))));
    assert!(!texts(&h).iter().any(|t| t.chars().any(|c| c == '\u{202e}' || c == '\u{1b}')));
}
