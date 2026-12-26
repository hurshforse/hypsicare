//! Unit tests of the Storage view: the confirmation flows against a recording demo helper, error and empty
//! states, the tree and table builders, the envelope parser, and the real provider over fixture roots with a
//! scripted command runner (no real sysfs, no real tool, never a real `pkexec`).

use super::demo::{DemoMachine, DemoStorageProvider};
use super::provider::{LiveStorage, StorageProvider, is_helper_argv, unwrap_envelope};
use super::*;
use crate::services::demo::ManualClock;
use crate::services::{ServiceParts, Services};
use crate::state::{AppState, Settings};
use crate::theme::Theme;
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use hypsicare_core::{CancelToken, Paths, ScriptedCommandRunner, SysRoot, Unavailable};
use hypsicare_health::storage::FixedUsage;
use std::time::{Duration, Instant};

type Log = Arc<std::sync::Mutex<Vec<Vec<String>>>>;

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

fn logged(log: &Log) -> Vec<Vec<String>> {
    log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// An isolated harness around one view, with the confirmation dialog drawn like the shell does.
struct Rig {
    h: Harness<'static, ()>,
}

fn rig(mut view: StorageView) -> Rig {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let mut state = AppState::new(paths.clone(), Settings::load(&paths));
    let clock = ManualClock::new(1_797_735_600_000);
    let mut services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
    let mut styled = false;
    let h = Harness::builder().with_size(egui::vec2(1280.0, 2600.0)).build_ui(move |ui| {
        Theme::dark().apply(ui.ctx());
        if !styled {
            // The theme takes effect on the next pass; drawing the first pass would miss the text styles.
            styled = true;
            ui.ctx().request_repaint();
            return;
        }
        services.pump();
        let mut ctx = ViewCtx::new(&mut state, &mut services);
        view.ui(ui, &mut ctx);
        crate::widgets::confirm_dialog(ui.ctx(), &mut state.confirm);
        let _ = &dir;
    });
    Rig { h }
}

impl Rig {
    /// Every accessible label of the tree (for failure messages).
    fn texts(&self) -> Vec<String> {
        self.h
            .query_all(egui_kittest::kittest::By::new())
            .filter_map(|n| n.accesskit_node().label().map(|l| l.to_string()))
            .collect()
    }

    fn has(&self, text: &str) -> bool {
        self.h.query_all_by_label_contains(text).count() > 0
    }

    /// Steps until `text` is on screen (or 10 s pass).
    fn wait_for(&mut self, text: &str) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            self.h.step();
            if self.has(text) {
                self.h.run_steps(2);
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        false
    }

    /// Steps until `f` is true (or 10 s pass).
    fn wait_until(&mut self, f: impl Fn(&Rig) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            self.h.step();
            if f(self) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        false
    }

    fn click(&mut self, label: &str) {
        self.h.get_by_label(label).click();
        self.h.run_steps(3);
    }
}

#[test]
fn a_confirmed_short_self_test_runs_exactly_the_argv_the_dialog_showed() {
    let (view, log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("No self-test is running."), "the health of the first drive never appeared");
    r.click("Short");
    let shown = "pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-selftest smart-selftest nvme0n1 short";
    assert!(r.has(shown), "the dialog must show the exact command: {:?}", r.texts());
    assert!(r.has("A system password prompt (pkexec) will follow."), "the password notice is shown");
    assert!(logged(&log).is_empty(), "nothing runs before the click on the confirm button");
    r.click("Start short self-test");
    assert!(r.wait_until(|_| !logged(&log).is_empty()));
    assert_eq!(
        logged(&log),
        vec![argv(&[
            "pkexec",
            "/usr/libexec/hypsicare/hypsicare-helper-drive-selftest",
            "smart-selftest",
            "nvme0n1",
            "short"
        ])]
    );
    assert!(r.wait_for("self-test running"), "progress appears after the helper accepted the request");
    assert!(r.wait_for("Short offline"), "the finished test is in the history");
    assert_eq!(logged(&log).len(), 1, "polling never runs the helper again");
}

#[test]
fn cancelling_the_dialog_runs_nothing() {
    let (view, log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("No self-test is running."));
    r.click("Extended");
    assert!(r.has("pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-selftest smart-selftest nvme0n1 extended"));
    r.click("Cancel");
    r.h.run_steps(10);
    assert!(logged(&log).is_empty());
    assert!(!r.has("This will run:"), "the dialog closed");
}

#[test]
fn unlock_asks_with_the_exact_command_then_shows_the_unlocked_health() {
    let (view, log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("Health"));
    r.click("sda");
    assert!(r.wait_for("needs permission"), "the permission state is spelled out");
    assert!(r.has("Command: pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda"));
    r.click(UNLOCK_LABEL);
    assert!(r.has("This will run:"));
    assert!(logged(&log).is_empty());
    r.click("Unlock SMART read");
    assert!(r.wait_for("life remaining"), "the unlocked wear attribute is shown");
    assert_eq!(
        logged(&log),
        vec![argv(&["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-drive-read", "smart-read", "sda"])]
    );
    assert!(r.has("Drive reports: passed"));
    assert!(!r.has(UNLOCK_LABEL), "once unlocked the button goes away");
}

#[test]
fn a_dismissed_password_prompt_says_so_and_changes_nothing() {
    let (view, log) = StorageView::demo_refusing();
    let mut r = rig(view);
    assert!(r.wait_for("Health"));
    r.click("sda");
    assert!(r.wait_for("needs permission"));
    r.click(UNLOCK_LABEL);
    r.click("Unlock SMART read");
    assert!(r.wait_for("dismissed"), "the refusal reason is shown");
    assert!(r.has(UNLOCK_LABEL), "the drive is still locked, so the button stays");
    assert_eq!(logged(&log).len(), 1);
}

#[test]
fn a_drive_that_reports_problems_gets_evidence_framed_findings() {
    let (view, _log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("Health"));
    r.click("sdb");
    assert!(r.wait_for("8 sectors"), "the reallocated sector count never appeared: {:?}", r.texts());
    assert!(r.has("Drive reports: passed"), "the drive's own claim is quoted, not adopted");
    assert!(r.has("Problems detected"), "the failed extended test is worded as detected problems");
    assert!(r.has("Interrupted"));
    assert!(!r.has("Healthy"));
    assert!(!r.has("PASS"));
    assert!(r.has("Open event"), "kernel events about the drive are linked");
}

#[test]
fn a_machine_without_smart_tools_says_which_tool_is_missing() {
    let mut r = rig(StorageView::demo_without_tools());
    assert!(r.wait_for("smartctl not available"));
    assert!(!r.has("Drive reports"));
    assert!(!r.has("0 sectors") && !r.has("0 errors"));
}

#[test]
fn a_machine_without_block_devices_says_so() {
    let mut r = rig(StorageView::demo_empty());
    assert!(r.wait_for("The scan found no disks"));
    assert!(r.has("not present"));
    assert!(r.has(FOOTER));
}

#[test]
fn a_failed_scan_shows_the_state_and_a_retry_button() {
    let mut r = rig(StorageView::demo_scan_failed());
    assert!(r.wait_for("read failed"));
    assert!(r.has("Try again"));
    assert!(r.has(FOOTER), "the footer is part of the page even when nothing can be shown");
}

#[test]
fn the_tree_nests_partitions_layers_and_mounts_under_their_device() {
    let map = DemoStorageProvider::new(DemoMachine::Workstation).scan(&CancelToken::new()).expect("scan").map;
    let rows = build_tree(&map);
    let at = |name: &str| rows.iter().position(|r| r.name == name).unwrap_or_else(|| panic!("no row {name}"));
    assert_eq!(rows[at("nvme0n1")].depth, 0);
    assert_eq!(rows[at("nvme0n1p2")].depth, 1);
    assert_eq!(rows[at("dm-0")].depth, 2, "the LUKS layer sits under the partition it encrypts");
    assert_eq!(rows[at("/")].depth, 3, "the root mount sits under the layer");
    assert!(at("nvme0n1") < at("nvme0n1p1") && at("nvme0n1p2") < at("dm-0") && at("dm-0") < at("/"));
    let mnt = &rows[at("/mnt/archive")];
    assert!(matches!(mnt.usage, Some(Reading::Unavailable(_))), "unreadable usage stays a state, not a bar");
    assert_eq!(rows.iter().filter(|r| r.name == "dm-0").count(), 1, "no device is listed twice");
    assert!(rows.iter().any(|r| r.kind == RowKind::Other && r.name == "/mnt/nas"));
    assert_eq!(physical_disks(&map, "dm-0"), vec!["nvme0n1".to_string()]);
    assert!(physical_disks(&map, "zram0").is_empty());
}

#[test]
fn the_kernels_own_mounts_are_counted_and_not_listed() {
    let mut map = DemoStorageProvider::new(DemoMachine::Workstation).scan(&CancelToken::new()).expect("scan").map;
    let before = build_tree(&map).len();
    let nas = map.other_mounts.iter().find(|m| m.mount_point == "/mnt/nas").expect("the network mount").clone();
    for (point, fs) in [("/proc", "proc"), ("/sys", "sysfs"), ("/dev/pts", "devpts"), ("/home/a/rclone", "fuse.rclone")]
    {
        let mut m = nas.clone();
        (m.mount_point, m.fs_type) = (point.to_string(), fs.to_string());
        map.other_mounts.push(m);
    }
    let tree = Tree::new(&map);
    assert_eq!(tree.rows.len(), before + 1, "only the mount with files of the user is added");
    for name in ["/mnt/nas", "/tmp", "/home/a/rclone"] {
        assert!(tree.rows.iter().any(|r| r.name == name), "{name} is missing");
    }
    assert_eq!(tree.hidden_text(0).as_deref(), Some("3 mounts of the kernel's own interfaces are hidden."));
    assert_eq!(
        tree.hidden_text(1).as_deref(),
        Some("1 idle virtual device and 3 mounts of the kernel's own interfaces are hidden.")
    );
    let one = Tree { rows: Vec::new(), hidden_mounts: 1 };
    assert_eq!(one.hidden_text(0).as_deref(), Some("1 mount of the kernel's own interfaces is hidden."));
    assert_eq!(Tree { rows: Vec::new(), hidden_mounts: 0 }.hidden_text(0), None);
}

#[test]
fn only_ata_drives_have_the_columns_of_normalised_values() {
    let titles = |ata: bool| -> Vec<&'static str> { attribute_columns(ata).0.iter().map(|c| c.title).collect() };
    assert_eq!(titles(true), ["ID", "Attribute", "Value", "Worst", "Threshold", "Raw", "Type"]);
    assert_eq!(titles(false), ["Attribute", "Value", "Type"]);
    for ata in [true, false] {
        let (columns, priorities, widths) = attribute_columns(ata);
        assert_eq!((columns.len(), columns.len()), (priorities.len(), widths.len()));
    }
}

#[test]
fn the_whole_row_of_a_device_selects_it() {
    let (view, _log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("No self-test is running."));
    let row = r.h.get_by_role_and_label(Role::Button, "sdb, HDD, Demo HDD 4TB, 3.6 TiB").rect();
    let name = r.h.get_by_label("sdb").rect();
    assert!(row.width() > 600.0 && row.height() >= 24.0 && row.contains_rect(name), "{row:?}");
    // far from the name, in the empty room of the row
    let at = egui::pos2(row.right() - 12.0, row.center().y);
    r.h.hover_at(at);
    r.h.run_steps(2);
    r.h.drag_at(at);
    r.h.drop_at(at);
    assert!(r.wait_for("8 sectors"), "the click did not select the drive");
}

#[test]
fn a_device_row_is_selected_with_the_keyboard() {
    let (view, _log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("No self-test is running."));
    r.h.get_by_role_and_label(Role::Button, "sdb, HDD, Demo HDD 4TB, 3.6 TiB").focus();
    r.h.run_steps(2);
    r.h.key_press(egui::Key::Enter);
    assert!(r.wait_for("8 sectors"), "Enter did not select the drive");
}

#[test]
fn a_locked_drive_is_not_a_page_of_the_same_message() {
    let (view, _log) = StorageView::demo_recording();
    let mut r = rig(view);
    assert!(r.wait_for("Health"));
    r.click("sda");
    assert!(r.wait_for("needs permission"));
    assert_eq!(r.h.query_all_by_label_contains(UNLOCK_LABEL).count(), 1, "one button to unlock it");
    for title in ["Self-test", "SMART attributes"] {
        assert_eq!(r.h.query_all_by_label(title).count(), 0, "{title} has nothing to show yet");
    }
    r.click(UNLOCK_LABEL);
    r.click("Unlock SMART read");
    assert!(r.wait_for("life remaining"));
    for title in ["Self-test", "SMART attributes"] {
        assert_eq!(r.h.query_all_by_label(title).count(), 1, "{title}");
    }
}

#[test]
fn the_attribute_table_never_turns_a_missing_value_into_a_number() {
    let provider = DemoStorageProvider::new(DemoMachine::Workstation);
    let d = provider.read_device("sdb", &CancelToken::new()).expect("detail");
    let rows = attr_rows(d.health().expect("health")).expect("rows");
    assert_eq!(rows.len(), 11);
    let temp = rows.iter().find(|r| r.id == "194").expect("temperature attribute");
    assert_eq!(temp.threshold, "unsupported");
    let realloc = rows.iter().find(|r| r.id == "5").expect("reallocated attribute");
    assert_eq!((realloc.raw.as_str(), realloc.kind.as_str()), ("8", "pre-fail"));
    let nvme = provider.read_device("nvme0n1", &CancelToken::new()).expect("detail");
    let rows = attr_rows(nvme.health().expect("health")).expect("rows");
    assert!(rows.iter().any(|r| r.name == "Media and data integrity errors" && r.value == "0"));
    assert!(rows.len() >= 17);
    let none = provider.read_device("sdd", &CancelToken::new()).expect("detail");
    assert!(none.health().is_none());
}

#[test]
fn the_envelope_is_taken_off_and_both_members_are_kept() {
    let ok = unwrap_envelope(r#"{"ok":true,"verb":"smart-read","data":{"a":1},"helper_version":"1"}"#).expect("ok");
    assert!(ok.error.is_none() && ok.data.is_some());
    let denied =
        unwrap_envelope(r#"{"ok":false,"verb":"smart-read","error":{"code":"permission_denied","message":"no"}}"#)
            .expect("parsed");
    assert_eq!(denied.error.expect("error").kind, Unavailable::PermissionDenied);
    let both = unwrap_envelope(
        r#"{"ok":false,"verb":"smart-read","data":{"smartctl":{}},"error":{"code":"tool_exit","message":"exit 4"}}"#,
    )
    .expect("parsed");
    assert!(both.data.is_some(), "data that accompanies a failure is not thrown away");
    assert_eq!(both.error.expect("error").kind, Unavailable::Error);
    let bare = unwrap_envelope(r#"{"smartctl":{"version":[7,4]}}"#).expect("bare tool JSON");
    assert!(bare.error.is_none() && bare.data.is_some());
    assert!(unwrap_envelope("").is_err());
    assert!(unwrap_envelope("not json").is_err());
    assert!(unwrap_envelope("[1,2]").is_err());
    assert!(unwrap_envelope("{\"ok\":\"yes\"}").is_ok(), "an envelope without a boolean ok is taken as bare JSON");
}

#[test]
fn only_helper_invocations_pass_the_argv_guard() {
    assert!(is_helper_argv(&argv(&[
        "pkexec",
        "/usr/libexec/hypsicare/hypsicare-helper-drive-read",
        "smart-read",
        "sda"
    ])));
    assert!(!is_helper_argv(&argv(&["pkexec", "rm", "-rf", "/"])));
    assert!(!is_helper_argv(&argv(&["pkexec", "hypsicare-helper"])));
    assert!(!is_helper_argv(&argv(&["smartctl", "-t", "short", "/dev/sda"])));
    assert!(!is_helper_argv(&argv(&[
        "pkexec",
        "/usr/libexec/hypsicare/hypsicare-helper-drive-read",
        "smart-read",
        "--user=root"
    ])));
    assert!(!is_helper_argv(&[]));
}

/// A fixture root with `/sys/block/sda` so the drive exists as far as the health crate can tell.
fn fixture_root() -> (tempfile::TempDir, SysRoot) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("sys/block/sda")).expect("mkdir");
    let root = SysRoot::new(dir.path());
    (dir, root)
}

fn live(root: SysRoot, runner: &Arc<ScriptedCommandRunner>) -> LiveStorage {
    LiveStorage::with(root, runner.clone(), Arc::new(FixedUsage::new()))
}

const SMARTCTL_SDA: &[&str] = &["smartctl", "--json", "-a", "-n", "standby", "/dev/sda"];

#[test]
fn the_real_provider_reads_unprivileged_and_offers_the_exact_unlock_command() {
    let (_dir, root) = fixture_root();
    let runner = Arc::new(ScriptedCommandRunner::new());
    runner.absent("journalctl");
    runner.exit("smartctl", &SMARTCTL_SDA[1..], 2, "", "Smartctl open device: /dev/sda failed: Permission denied");
    let p = live(root, &runner);
    let d = p.read_device("sda", &CancelToken::new()).expect("detail");
    assert_eq!(d.report.health.missing_reason().map(|m| m.kind), Some(Unavailable::PermissionDenied));
    let unlock = d.report.unlock.expect("an unlock offer");
    assert_eq!(
        unlock.argv,
        argv(&["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-drive-read", "smart-read", "sda"])
    );
    assert!(runner.calls().iter().all(|c| c[0] != "pkexec"), "reading never runs the helper");
    assert!(!p.synthetic());
}

const SMARTCTL_JSON: &str = r#"{"smartctl":{"version":[7,4],"exit_status":0},"device":{"name":"/dev/sda","type":"sat","protocol":"ATA"},"model_name":"Fixture SSD","smart_status":{"passed":true},"temperature":{"current":31}}"#;

#[test]
fn the_real_provider_unlock_runs_only_the_confirmed_argv_and_unwraps_the_envelope() {
    let (_dir, root) = fixture_root();
    let runner = Arc::new(ScriptedCommandRunner::new());
    runner.absent("journalctl");
    let envelope =
        format!(r#"{{"ok":true,"verb":"smart-read","data":{SMARTCTL_JSON},"tool":"smartctl","helper_version":"1"}}"#);
    runner.ok("pkexec", &["/usr/libexec/hypsicare/hypsicare-helper-drive-read", "smart-read", "sda"], &envelope);
    let p = live(root, &runner);
    let inv = HelperInvocation::smart_read("sda");
    let d = p.unlock("sda", &inv, &CancelToken::new()).expect("unlocked");
    assert!(d.health().is_some(), "the data member of the envelope became the drive health");
    assert!(d.report.unlock.is_none());
    let pk: Vec<Vec<String>> = runner.calls().into_iter().filter(|c| c[0] == "pkexec").collect();
    assert_eq!(pk, vec![inv.argv.clone()]);

    // Anything that is not a helper invocation is refused before a process is started.
    let evil = HelperInvocation { argv: argv(&["pkexec", "bash", "-c", "id"]) };
    let before = runner.calls().len();
    assert!(p.unlock("sda", &evil, &CancelToken::new()).is_err());
    assert_eq!(runner.calls().len(), before);
}

#[test]
fn a_dismissed_pkexec_dialog_and_a_helper_error_become_states_not_data() {
    let (_dir, root) = fixture_root();
    let runner = Arc::new(ScriptedCommandRunner::new());
    runner.absent("journalctl");
    runner.exit(
        "pkexec",
        &["/usr/libexec/hypsicare/hypsicare-helper-drive-read", "smart-read", "sda"],
        126,
        "",
        "Error executing command as another user: Not authorized",
    );
    let p = live(root, &runner);
    let inv = HelperInvocation::smart_read("sda");
    let e = p.unlock("sda", &inv, &CancelToken::new()).expect_err("dismissed");
    assert_eq!(e.kind, Unavailable::PermissionDenied);
    assert!(e.detail.contains("nothing was run"));

    let runner2 = Arc::new(ScriptedCommandRunner::new());
    runner2.absent("pkexec");
    let (_d2, root2) = fixture_root();
    let p2 = live(root2, &runner2);
    let e = p2.unlock("sda", &inv, &CancelToken::new()).expect_err("no pkexec");
    assert_eq!(e.kind, Unavailable::ServiceAbsent);
}

#[test]
fn the_real_provider_starts_a_self_test_only_with_the_confirmed_request() {
    let (dir, root) = fixture_root();
    let runner = Arc::new(ScriptedCommandRunner::new());
    runner.ok(
        "pkexec",
        &["/usr/libexec/hypsicare/hypsicare-helper-drive-selftest", "smart-selftest", "sda", "short"],
        r#"{"ok":true,"verb":"smart-selftest","data":{"message":"Test has begun"},"helper_version":"1"}"#,
    );
    let p = live(root, &runner);
    let req = SelfTestRequest::new("sda", SelfTestKind::Short).expect("request");
    // An argv that differs from the request is refused.
    let wrong = argv(&[
        "pkexec",
        "/usr/libexec/hypsicare/hypsicare-helper-drive-selftest",
        "smart-selftest",
        "sda",
        "extended",
    ]);
    assert!(p.start_selftest(&req, &wrong, &CancelToken::new()).is_err());
    assert!(runner.calls().is_empty());
    let msg = p.start_selftest(&req, &req.helper_invocation().argv, &CancelToken::new()).expect("started");
    assert_eq!(msg, "Test has begun");
    assert_eq!(
        runner.calls(),
        vec![argv(&[
            "pkexec",
            "/usr/libexec/hypsicare/hypsicare-helper-drive-selftest",
            "smart-selftest",
            "sda",
            "short"
        ])]
    );
    // A device that is not in /sys/block is refused.
    let ghost = SelfTestRequest::new("sdz", SelfTestKind::Short).expect("valid name");
    assert!(p.start_selftest(&ghost, &ghost.helper_invocation().argv, &CancelToken::new()).is_err());
    drop(dir);
}

#[test]
fn the_real_provider_scan_over_an_empty_root_is_an_empty_map_not_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runner = Arc::new(ScriptedCommandRunner::new());
    let p = live(SysRoot::new(dir.path()), &runner);
    let scan = p.scan(&CancelToken::new()).expect("a scan");
    assert!(scan.map.devices.is_empty());
    assert!(runner.calls().is_empty(), "scanning storage runs no tool");
}

#[test]
fn the_description_column_takes_what_the_fixed_columns_leave() {
    // the content width of a 1100 px window is about 830 points inside the card
    let w = super::description_width(830.0);
    assert!((90.0..=250.0).contains(&w) && w < 250.0, "{w}");
    assert_eq!(super::description_width(2000.0), 250.0);
    assert_eq!(super::description_width(10.0), 90.0, "never below a readable minimum");
    assert_eq!(super::description_width(f32::NAN), 250.0);
}

#[test]
fn a_long_mount_path_does_not_push_its_usage_out_of_the_narrow_tree() {
    let row = TreeRow {
        depth: 2,
        kind: RowKind::Mount,
        target: None,
        name: "/run/media/somebody/a-removable-disk-with-a-long-label".to_string(),
        class: None,
        description: "exfat".to_string(),
        size: Some(59 << 30),
        usage: Some(Reading::Value(FsUsage {
            total_bytes: 100 << 30,
            free_bytes: 50 << 30,
            available_bytes: 50 << 30,
            inodes_total: 0,
            inodes_free: 0,
        })),
        read_only: true,
    };
    for width in [600.0, 640.0, 760.0] {
        let row = row.clone();
        let mut h = Harness::builder().with_size(egui::vec2(width, 200.0)).build_ui(move |ui| {
            let t = theme::current(ui.ctx()).tokens;
            tree_block(ui, &t, &row, None, &mut Vec::new());
        });
        h.run_steps(3);
        let used = h.get_by_label_contains(" of 100.0 GiB").rect();
        assert!(used.right() <= width, "{width}: the usage ends at {}", used.right());
    }
}
