//! Drive-to-event mapping from sysfs fixtures, and property tests: hostile input never panics.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_core::{Event, EventOrigin, EventSource, Severity, Timestamp};
use hypsicare_health::board::{parse_aer_counters, parse_interrupts_mce};
use hypsicare_health::events::{DeviceEventIdentity, MatchReason};
use hypsicare_health::smart::{parse_nvme_id_ctrl, parse_nvme_smart_log, parse_selftest_progress, parse_smartctl_json};
use hypsicare_health::storage::mountinfo::{parse_mountinfo, unescape_octal};
use hypsicare_health::storage::scan::udev_signature_from_text;
use proptest::prelude::*;

fn ev(msg: &str) -> Event {
    Event::new(Timestamp::new(1, 1), Severity::Error, EventSource::Kernel, msg, EventOrigin::new("kmsg", "t"))
}

#[test]
fn identity_from_sysfs_selects_only_this_drives_events() {
    let fx = Fx::new();
    let p = "/sys/devices/pci0000:00/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0/block/sda";
    add_disk(
        &fx,
        &Disk {
            name: "sda",
            path: p,
            dev: (8, 0),
            sectors: 100,
            rotational: 0,
            removable: 0,
            device_attrs: vec![("model", "X")],
            device_link: "../..",
        },
    );
    add_part(&fx, p, "sda1", 1, 1, 50, (8, 1));
    let q = "/sys/devices/pci0000:00/0000:00:1f.2/ata10/host9/target9:0:0/9:0:0:0/block/sdj";
    add_disk(
        &fx,
        &Disk {
            name: "sdj",
            path: q,
            dev: (8, 144),
            sectors: 100,
            rotational: 0,
            removable: 0,
            device_attrs: vec![],
            device_link: "../..",
        },
    );
    let n = "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0/nvme0n1";
    add_disk(
        &fx,
        &Disk {
            name: "nvme0n1",
            path: n,
            dev: (259, 0),
            sectors: 100,
            rotational: 0,
            removable: 0,
            device_attrs: vec![],
            device_link: "..",
        },
    );

    let sda = DeviceEventIdentity::from_sysfs(&fx.root, "sda").into_value().unwrap();
    assert_eq!(sda.ata_port, Some(1));
    assert_eq!(sda.scsi_address.as_deref(), Some("0:0:0:0"));
    assert_eq!(sda.pci_address.as_deref(), Some("0000:00:1f.2"));
    assert_eq!(sda.partitions, vec!["sda1"]);
    let sdj = DeviceEventIdentity::from_sysfs(&fx.root, "sdj").into_value().unwrap();
    assert_eq!(sdj.ata_port, Some(10));
    let nvme = DeviceEventIdentity::from_sysfs(&fx.root, "nvme0n1").into_value().unwrap();
    assert_eq!(nvme.nvme_controller.as_deref(), Some("nvme0"));
    assert_eq!(nvme.pci_address.as_deref(), Some("0000:01:00.0"));
    assert!(DeviceEventIdentity::from_sysfs(&fx.root, "nope").is_unavailable());
    assert!(DeviceEventIdentity::from_sysfs(&fx.root, "../x").is_unavailable());

    let events = vec![
        ev("ata1.00: exception Emask 0x0 SAct 0x0 SErr 0x0 action 0x6 frozen"),
        ev("ata10.00: exception Emask 0x0 SAct 0x0 SErr 0x0 action 0x6 frozen"),
        ev("blk_update_request: I/O error, dev sda, sector 4096 op 0x0:(READ) flags 0x80700 phys_seg 1 prio class 2"),
        ev("EXT4-fs error (device sda1): ext4_journal_check_start:84: comm kworker: Detected aborted journal"),
        ev("nvme nvme0: I/O 5 QID 2 timeout, aborting"),
        ev("sd 9:0:0:0: [sdj] Synchronizing SCSI cache"),
        ev("pcieport 0000:00:1f.2: AER: something"),
        ev("unrelated message"),
    ];
    let m = sda.select(&events);
    assert_eq!(m.iter().map(|x| x.index).collect::<Vec<_>>(), vec![0, 2, 3, 6]);
    assert_eq!(m[0].reason, MatchReason::AtaPort);
    assert_eq!(m[1].reason, MatchReason::KernelName);
    assert_eq!(m[3].reason, MatchReason::PciController);
    assert_eq!(sdj.select(&events).iter().map(|x| x.index).collect::<Vec<_>>(), vec![1, 5, 6]);
    assert_eq!(nvme.select(&events).iter().map(|x| x.index).collect::<Vec<_>>(), vec![4]);
}

/// Every `*.json` file under `tests/fixtures`, so new fixtures are fuzzed automatically.
fn corpus_files() -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|e| e == "json") {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures"), &mut out);
    out
}

fn corpus() -> Vec<String> {
    corpus_files().iter().map(|p| std::fs::read_to_string(p).unwrap()).collect()
}

#[test]
fn fuzz_corpus_covers_every_fixture_file() {
    let n = corpus().len();
    assert!(n >= 17, "expected the whole fixture directory, got {n}");
}

fn run_all_parsers(s: &str) {
    let _ = parse_smartctl_json(s, Some("sda"), Some(2));
    let _ = parse_nvme_smart_log(s, None);
    let _ = parse_nvme_id_ctrl(s);
    let _ = parse_selftest_progress(s);
    let _ = parse_aer_counters(s);
    let _ = parse_mountinfo(s);
    let _ = parse_interrupts_mce(s);
    let _ = unescape_octal(s);
    let _ = udev_signature_from_text(s);
    let id = hypsicare_health::events::DeviceEventIdentity {
        kernel_name: "sda".into(),
        partitions: vec!["sda1".into()],
        scsi_address: Some("0:0:0:0".into()),
        ata_port: Some(1),
        nvme_controller: Some("nvme0".into()),
        pci_address: Some("0000:00:1f.2".into()),
        holders: vec!["dm-0".into()],
        ..Default::default()
    };
    let _ = id.match_message(s);
}

fn json_strategy() -> impl Strategy<Value = serde_json::Value> {
    let leaf = prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::Bool),
        any::<i64>().prop_map(|n| serde_json::json!(n)),
        any::<u64>().prop_map(|n| serde_json::json!(n)),
        (-1e30f64..1e30).prop_map(|f| serde_json::json!(f)),
        "[a-zA-Z0-9_ .:-]{0,12}".prop_map(serde_json::Value::String),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(serde_json::Value::Array),
            prop::collection::btree_map(
                prop_oneof![
                    Just("smart_status".to_string()),
                    Just("ata_smart_attributes".to_string()),
                    Just("table".to_string()),
                    Just("raw".to_string()),
                    Just("value".to_string()),
                    Just("temperature".to_string()),
                    Just("nvme_smart_health_information_log".to_string()),
                    Just("critical_warning".to_string()),
                    Just("smartctl".to_string()),
                    Just("messages".to_string()),
                    Just("exit_status".to_string()),
                    Just("power_on_time".to_string()),
                    Just("hours".to_string()),
                    Just("nvme_self_test_log".to_string()),
                    Just("ata_smart_self_test_log".to_string()),
                    Just("status".to_string()),
                    "[a-z_]{1,10}".prop_map(String::from),
                ],
                inner,
                0..6
            )
            .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, ..ProptestConfig::default() })]

    #[test]
    fn arbitrary_text_never_panics(s in ".{0,400}") {
        run_all_parsers(&s);
    }

    #[test]
    fn arbitrary_bytes_as_text_never_panic(b in prop::collection::vec(any::<u8>(), 0..400)) {
        run_all_parsers(&String::from_utf8_lossy(&b));
    }

    #[test]
    fn arbitrary_json_values_never_panic(v in json_strategy()) {
        let s = v.to_string();
        run_all_parsers(&s);
        // Whatever comes out must also be serializable (recorder persistence) without panicking.
        if let Some(h) = parse_smartctl_json(&s, None, None).into_value() {
            let _ = serde_json::to_string(&h).unwrap();
            let _ = hypsicare_health::smart::assess_drive(&h, &hypsicare_health::smart::FindingContext::default());
        }
        if let Some(h) = parse_nvme_smart_log(&s, None).into_value() {
            let _ = hypsicare_health::smart::assess_drive(&h, &hypsicare_health::smart::FindingContext::default());
        }
    }

    #[test]
    fn truncated_and_corrupted_corpus_never_panics(idx in 0usize..64, cut in 0usize..100, flips in prop::collection::vec((0usize..10_000, any::<u8>()), 0..8)) {
        let docs = corpus();
        let doc = &docs[idx % docs.len()];
        let mut bytes = doc.as_bytes().to_vec();
        for (pos, val) in &flips {
            let n = bytes.len();
            if n > 0 {
                bytes[pos % n] = *val;
            }
        }
        let keep = bytes.len() * cut / 100;
        bytes.truncate(keep);
        run_all_parsers(&String::from_utf8_lossy(&bytes));
    }

    #[test]
    fn event_matching_is_boundary_safe(port in 1u32..40, other in 1u32..40, name in "sd[a-z]{1,2}") {
        let id = hypsicare_health::events::DeviceEventIdentity {
            kernel_name: name.clone(), partitions: vec![format!("{name}1")], scsi_address: None,
            ata_port: Some(port), pci_address: None, ..Default::default()
        };
        let msg = format!("ata{other}.00: exception Emask");
        prop_assert_eq!(id.match_message(&msg).is_some(), port == other);
        let longer = format!("dev {name}x, sector 1");
        prop_assert!(id.match_message(&longer).is_none());
        let exact = format!("dev {name}, sector 1");
        prop_assert!(id.match_message(&exact).is_some());
    }
}

fn kernel_ev(msg: &str) -> Event {
    ev(msg)
}

#[test]
fn events_from_userspace_sources_are_not_selected() {
    let id = DeviceEventIdentity { kernel_name: "sda".into(), partitions: vec!["sda1".into()], ..Default::default() };
    let mut journal = ev("backup.service: finished copying /mnt/sda to the archive (sda)");
    journal.source = EventSource::Journal;
    let mut svc = ev("sda is mentioned");
    svc.source = EventSource::Service;
    let mut kernel_via_journal = ev("Buffer I/O error on dev sda1, logical block 7");
    kernel_via_journal.source = EventSource::Journal;
    kernel_via_journal.component = Some("kernel".into());
    let mut hw = ev("sda: hardware error report");
    hw.source = EventSource::Hardware;
    let events =
        vec![journal, svc, kernel_via_journal, kernel_ev("blk_update_request: I/O error, dev sda, sector 5"), hw];
    let got: Vec<usize> = id.select(&events).iter().map(|m| m.index).collect();
    assert_eq!(got, vec![2, 3, 4]);
}

#[test]
fn stacked_holders_link_dm_errors_with_lower_confidence() {
    let fx = Fx::new();
    let p = "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0/nvme0n1";
    add_disk(
        &fx,
        &Disk {
            name: "nvme0n1",
            path: p,
            dev: (259, 0),
            sectors: 100,
            rotational: 0,
            removable: 0,
            device_attrs: vec![],
            device_link: "..",
        },
    );
    add_part(&fx, p, "nvme0n1p3", 3, 1, 50, (259, 3));
    add_holder(&fx, &format!("{p}/nvme0n1p3"), "dm-0");
    // dm-0 (LUKS) has dm-1 (LVM) on top: transitive.
    fx.put("/sys/devices/virtual/block/dm-0/holders/dm-1/x", "");
    fx.link_to("/sys/block/dm-0", "/sys/devices/virtual/block/dm-0");
    let id = DeviceEventIdentity::from_sysfs(&fx.root, "nvme0n1").into_value().unwrap();
    assert_eq!(id.holders, vec!["dm-0".to_string(), "dm-1".to_string()]);
    let m = id.match_message("BTRFS error (device dm-0): bdev /dev/mapper/luks-x errs: wr 1, rd 0");
    assert_eq!(m, Some(MatchReason::Holder));
    assert_eq!(MatchReason::Holder.confidence(), hypsicare_core::Confidence::Suspected);
    assert_eq!(id.match_message("Buffer I/O error on dev dm-1, logical block 3"), Some(MatchReason::Holder));
    assert_eq!(id.match_message("Buffer I/O error on dev dm-10, logical block 3"), None);
    // The disk's own name still wins.
    assert_eq!(id.match_message("nvme0n1: dm-0 trouble"), Some(MatchReason::KernelName));
}

#[test]
fn nvme_multipath_head_resolves_controllers_from_sysfs_not_from_the_name() {
    let fx = Fx::new();
    // Native multipath: the visible namespace nvme0n1 is a head node of subsystem 0 whose controllers are
    // nvme3 and nvme5. The name-based guess ("nvme0") would be wrong.
    let sub = "/sys/devices/virtual/nvme-subsystem/nvme-subsys0";
    let head = format!("{sub}/nvme0n1");
    add_disk(
        &fx,
        &Disk {
            name: "nvme0n1",
            path: &head,
            dev: (259, 0),
            sectors: 100,
            rotational: 0,
            removable: 0,
            device_attrs: vec![("model", "Enterprise NVMe")],
            device_link: "..",
        },
    );
    fx.mkdir(&format!("{sub}/nvme3"));
    fx.mkdir(&format!("{sub}/nvme5"));
    fx.mkdir(&format!("{sub}/power"));
    assert_eq!(hypsicare_health::smart::nvme_controllers_of(&fx.root, "nvme0n1"), vec!["nvme3", "nvme5"]);
    let id = DeviceEventIdentity::from_sysfs(&fx.root, "nvme0n1").into_value().unwrap();
    assert_eq!(id.nvme_controller.as_deref(), Some("nvme3"));
    assert_eq!(id.nvme_controllers, vec!["nvme3", "nvme5"]);
    assert_eq!(id.match_message("nvme nvme5: I/O 12 QID 3 timeout, aborting"), Some(MatchReason::NvmeController));
    assert_eq!(id.match_message("nvme nvme0: controller is down"), None, "nvme0 is not a controller here");
    // PCI layout still resolves from the path.
    let fx = Fx::new();
    let n = "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme7/nvme0n1";
    add_disk(
        &fx,
        &Disk {
            name: "nvme0n1",
            path: n,
            dev: (259, 0),
            sectors: 100,
            rotational: 0,
            removable: 0,
            device_attrs: vec![],
            device_link: "..",
        },
    );
    assert_eq!(hypsicare_health::smart::nvme_controllers_of(&fx.root, "nvme0n1"), vec!["nvme7"]);
}
