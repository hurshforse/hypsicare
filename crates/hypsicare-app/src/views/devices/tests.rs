use super::demo::{DemoDevices, data};
use super::*;
use crate::views::services::ui::testkit::{H, NOW_MS, harness, texts, wait};
use egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};

const SIZE: (f32, f32) = (1100.0, 1000.0);

/// The graphics card of the demo, with the suspected conflict.
const GPU: &str = "Demo Discrete GPU";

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
    // wide enough for every column
    let mut h = loaded(DevicesView::demo());
    h.set_size(egui::vec2(1920.0, 900.0));
    h.run_steps(4);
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
fn the_list_starts_with_the_problems_and_ends_with_the_objects_of_the_firmware() {
    let mut d = data(NOW_MS);
    for (bus, name) in [("acpi", "LNXTHERM:00"), ("platform", "PNP0C0C:00"), ("usb", "9-9"), ("pci", "0000:ff:00.0")] {
        let mut x = d.snapshot.devices[0].clone();
        (x.bus, x.name, x.description) = (bus.into(), name.into(), None);
        x.binding = DriverBinding::Unbound { candidates: Vec::new(), candidates_known: true };
        d.snapshot.devices.insert(0, x);
    }
    let rows = build_rows(&d);
    let ranks: Vec<u8> = rows.iter().map(|r| r.issues.first().map_or(u8::MAX, |k| issue_rank(*k))).collect();
    assert!(ranks.is_sorted(), "{ranks:?}");
    let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
    assert_eq!(keys[keys.len() - 2..], ["acpi:LNXTHERM:00", "platform:PNP0C0C:00"]);
    let at = |k: &str| keys.iter().position(|x| *x == k).expect("row");
    assert!(at("pci:0000:ff:00.0") < at("usb:9-9"));
    // the module that claims a device is loaded or not, as the evidence says
    let mut d = data(NOW_MS);
    let capture = d.snapshot.devices.iter_mut().find(|x| x.name == "0000:06:00.0").expect("device");
    if let DriverBinding::Unbound { candidates, .. } = &mut capture.binding {
        candidates[0].loaded = true;
    }
    let loaded = build_rows(&d).into_iter().find(|r| r.key == "pci:0000:06:00.0").expect("row");
    assert_eq!(loaded.module, Reading::Value("demo_capture (loaded)".to_string()));
    // an object that needs no driver is no warning
    assert!(!rows[at("acpi:LNXTHERM:00")].issues.contains(&DeviceIssueKind::NoDriver));
}

#[test]
fn a_device_is_classed_in_words_before_the_names_of_the_kernel() {
    let d = data(NOW_MS);
    let mut x = d.snapshot.devices.iter().find(|d| d.bus == "pci" && !d.class_devices.is_empty()).expect("pci").clone();
    let device = x.class_devices[0].clone();
    let of = |class: &str| {
        let mut c = device.clone();
        c.class = class.into();
        c
    };
    x.class_code = Some(0x06_04_00);
    x.class_devices = vec![of("wakeup"), of("pci_bus")];
    assert_eq!(class_name(&x), "Bridge");
    x.class_devices.push(of("net"));
    assert_eq!(class_name(&x), "Network");
    (x.bus, x.class_code) = ("i2c".into(), None);
    x.class_devices = vec![of("wakeup"), of("i2c-dev")];
    assert_eq!(class_name(&x), "i2c-dev");
    x.class_devices.truncate(1);
    assert_eq!(class_name(&x), "i2c");
}

/// Everything the details draw stays inside the panel, for every device of the demo.
#[test]
fn the_details_are_never_wider_than_their_panel() {
    for size in [(480.0, 2400.0), (1000.0, 2400.0), (1280.0, 2400.0), (1920.0, 2400.0)] {
        let mut h = harness(DevicesView::demo(), size);
        wait(&mut h, "the device list", |v, _| v.loaded_once && !v.load.is_loading());
        let keys: Vec<String> = h.state().0.rows.iter().map(|r| r.key.clone()).collect();
        for key in keys {
            let v = &mut h.state_mut().0;
            v.selected = Some(key.clone());
            v.sync_selection_index();
            h.run_steps(3);
            if let Some(n) = h.query_by_label_contains("Show details") {
                n.click();
                h.run_steps(3);
            }
            // the page ends where its header does; beside the list the details have a frame with a margin of 10
            let page = h.get_by_role_and_label(Role::Button, "Refresh").rect().max.x;
            let beside = h.query_by_label("Back to the list").is_none();
            let edge = page - if beside { 10.0 } else { 0.0 };
            // the details start at their title, the last text with the name of the device
            let name = row(&h.state().0, &key).device.clone();
            let title = h.query_all_by_label(&name).map(|n| n.rect()).max_by(|a, b| a.min.x.total_cmp(&b.min.x));
            let title = title.expect("a title").min;
            let inside: Vec<_> = h
                .query_all(egui_kittest::kittest::By::new())
                .filter(|n| n.accesskit_node().bounding_box().is_some())
                .map(|n| (n.rect(), n.accesskit_node().label().or(n.accesskit_node().value()).unwrap_or_default()))
                .filter(|(r, l)| !l.is_empty() && r.min.x >= title.x - 1.0 && r.min.y >= title.y - 1.0)
                .collect();
            assert!(inside.len() > 2, "{key} at {size:?}: no details");
            let wide: Vec<_> = inside.iter().filter(|(r, _)| r.max.x > edge + 0.5).collect();
            assert!(wide.is_empty(), "{key} at {size:?}: {wide:?}");
            // a link is a word on one line, not a strip of letters
            for n in h.query_all_by_label("Open event (evidence link)") {
                assert!(n.rect().height() < 30.0 && n.rect().width() > 60.0, "{key} at {size:?}: {:?}", n.rect());
            }
        }
    }
}

#[test]
fn a_device_that_the_filter_hides_is_said_to_be_hidden_and_nothing_matching_offers_a_way_back() {
    let mut h = loaded(DevicesView::demo());
    select(&mut h, GPU, "pci:0000:01:00.0");
    assert!(!has(&h, "Not in the filtered list"));
    h.get_by_label_contains("Load failures").click();
    h.run_steps(3);
    assert!(has(&h, "Not in the filtered list"), "{:?}", texts(&h));
    h.state_mut().0.search = "no such device".into();
    h.state_mut().0.rows_dirty = true;
    h.run_steps(3);
    assert!(has(&h, "No device matches"));
    h.get_by_role_and_label(Role::Button, "Clear search and filters").click();
    h.run_steps(3);
    assert_eq!(h.state().0.table.len(), 15);
    assert!(!has(&h, "Not in the filtered list"));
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
    // the module that failed to load has the worst issue, so it is the first row
    let first = h.state().0.table.row(0).expect("a row");
    assert_eq!(
        (first.device.as_str(), first.issues.first()),
        ("demo_vboxlike", Some(&DeviceIssueKind::ModuleLoadFailed))
    );
    assert_eq!(h.state().0.selected_key(), Some(first.key.as_str()));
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
    assert!(h.query_all_by_label_contains("Event 1 (evidence link)").count() >= 1);
    // every proposed command can be copied
    assert!(h.query_all_by_role_and_label(Role::Button, "Copy").count() >= 2);
}

#[test]
fn apply_goes_through_the_confirm_dialog_and_calls_the_provider_with_the_exact_command() {
    let mut h = loaded(DevicesView::demo_applying());
    select(&mut h, GPU, "pci:0000:01:00.0");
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
    select(&mut h, GPU, "pci:0000:01:00.0");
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
    select(&mut h, GPU, "pci:0000:01:00.0");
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
    let mut h = loaded(DevicesView::demo_scan_error());
    assert!(has(&h, "read failed"));
    // nothing was read, so nothing is counted and there is nothing to filter
    assert!(!has(&h, "(0)"), "{:?}", texts(&h));
    assert!(h.get_by_label("No driver bound").accesskit_node().is_disabled());
    h.get_by_role_and_label(Role::Button, "Try again").click();
    h.step();
    wait(&mut h, "the second scan", |v, _| !v.load.is_loading());
    assert!(has(&h, "Input/output error"));
    assert_eq!(h.state().0.rows.len(), 0);
}

#[test]
fn a_failing_scan_does_not_read_as_no_problems_on_the_rail() {
    let mut h = harness(DevicesView::demo_scan_error(), SIZE);
    h.state_mut().1.state.set_badge(ViewId::Devices, Some(Badge::Count(3)));
    wait(&mut h, "the failed scan", |v, _| v.load_error.is_some());
    assert_eq!(h.state().1.state.badges.get(&ViewId::Devices), Some(&Badge::Count(3)));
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

/// Answers once, then fails once; a later scan runs until it is cancelled.
struct OnlyOnce(DevicesData, std::sync::atomic::AtomicUsize);

impl DevicesProvider for OnlyOnce {
    fn load(&self, c: &CancelToken) -> Result<DevicesData, Missing> {
        match self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => Ok(self.0.clone()),
            1 => Err(Missing::error("the bus went away")),
            _ => {
                while !c.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(Missing::error("cancelled"))
            }
        }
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

#[test]
fn a_failed_refresh_keeps_the_list_and_says_that_it_is_the_earlier_one() {
    let mut h = loaded(DevicesView::with_provider(Arc::new(OnlyOnce(data(NOW_MS), 0.into()))));
    let rows = h.state().0.rows.len();
    assert!(rows > 0 && !has(&h, "earlier result"));
    h.get_by_label("Refresh").click();
    wait(&mut h, "the failed scan", |v, _| v.load.error().is_some());
    assert!(has(&h, "earlier result") && has(&h, "the bus went away"), "{:#?}", texts(&h));
    assert_eq!(h.state().0.rows.len(), rows);
    assert!(has(&h, "Demo Graphics Controller"), "the list is still there");
    // the filters work on the list that is on screen, and count it
    let filter = "No driver bound (3)";
    for shown in [3, rows] {
        assert!(!h.get_by_label(filter).accesskit_node().is_disabled());
        h.get_by_label(filter).click();
        h.run_steps(3);
        assert_eq!(h.state().0.table.len(), shown);
    }
    // it stays there while it is read once more
    h.get_by_label("Refresh").click();
    wait(&mut h, "the third scan", |v, _| v.load.is_loading());
    assert!(has(&h, "Demo Graphics Controller") && !has(&h, "Reading the device list"), "{:#?}", texts(&h));
}

/// Gives this answer.
struct Always(DevicesData);

impl DevicesProvider for Always {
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

#[test]
fn a_kernel_log_that_could_not_be_read_is_not_a_log_without_failures() {
    // neither the journal nor /dev/kmsg
    let runner = hypsicare_core::ScriptedCommandRunner::new();
    runner.absent("journalctl");
    let empty = tempfile::tempdir().expect("tempdir");
    let (events, gap) = kernel_log(Arc::new(runner), &SysRoot::new(empty.path()), &CancelToken::new());
    assert!(events.is_empty());
    let gap = gap.expect("why");

    let mut d = data(NOW_MS);
    d.log_gap = Some(gap.clone());
    // what was found without the log counts
    let h = loaded(DevicesView::with_provider(Arc::new(Always(d.clone()))));
    assert!(has(&h, "the kernel log could not be read") && has(&h, "Demo Graphics Controller"), "{:#?}", texts(&h));
    assert!(matches!(h.state().1.state.badges.get(&ViewId::Devices), Some(Badge::Count(_))));
    // nothing found is not "no problems"
    d.analysis = DeviceAnalysis::default();
    let mut h = harness(DevicesView::with_provider(Arc::new(Always(d))), SIZE);
    h.state_mut().1.state.set_badge(ViewId::Devices, Some(Badge::Count(3)));
    wait(&mut h, "the device list", |v, _| v.loaded_once);
    assert_eq!(h.state().1.state.badges.get(&ViewId::Devices), Some(&Badge::Count(3)));
    assert_eq!(known_problems(0, Some(&gap)), Err(gap.clone()));
    assert_eq!((known_problems(2, Some(&gap)), known_problems(0, None)), (Ok(2), Ok(0)));
}
