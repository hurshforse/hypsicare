//! Release-gate security findings, end to end through a Markdown export: drive serials and UUIDs in device and
//! unit names, Wi-Fi names, stable placeholders and other accounts in sudo/PAM lines.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;

use common::*;
use hypsicare_core::{CancelToken, EndReason, Severity};
use hypsicare_report::{Layout, export};

fn run_export(e: &Env, name: &str) -> Vec<u8> {
    let mut req = pure_everything();
    req.options.layout = Layout::SingleFile;
    let dest = e.tmp.path().join(name);
    export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    unescaped(&all_bytes(&dest))
}

#[test]
fn the_gates_device_unit_and_network_manager_lines_do_not_leak_into_an_export() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 5.0)]);
    // The recorded inventory knows one drive serial; the log lines mention two more in other spellings.
    r.inventory(
        T0,
        serde_json::json!({
            "schema_version": 1,
            "taken_at": {"wall_ms": T0, "boot_ns": 0},
            "sections": {"drives": {"drives": [{"name": "nvme0n1", "serial": {"Value": "ZQINVSERIAL0042"}}]}}
        }),
    );
    let lines = [
        "Error performing housekeeping for drive /org/freedesktop/UDisks2/drives/Samsung_SSD_970_EVO_Plus_1TB_S4EWNX0M999999: Error updating SMART data",
        r"Timed out waiting for device dev-disk-by\x2did-ata\x2dSamsung_SSD_860_EVO_1TB_S3Z9NB0K123456X\x2dpart1.device",
        r"Found device dev-disk-by\x2duuid-3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.device",
        r"Started systemd-cryptsetup@luks\x2d3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.service",
        "device (wlp3s0): Activation: failed for connection 'HomeNetPlanted'",
        "wlp3s0: lost carrier on HomeNetPlanted",
        "   bobbyplant : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=/usr/bin/ls",
        "New session 3 of user carolplant.",
        "session opened for user carolplant(uid=1001) by (uid=0)",
        "nvme nvme0: I/O timeout on ZQINVSERIAL0042_part1",
    ];
    for (i, l) in lines.iter().enumerate() {
        r.kernel(T0 + (2 + i as i64) * SEC, Severity::Warning, l, &[]);
    }
    r.finish(EndReason::CleanStop);
    let bytes = run_export(&e, "gate");
    for leak in [
        "S4EWNX0M999999",
        "S3Z9NB0K123456X",
        "3f1d2c4b",
        "444455556666",
        "HomeNetPlanted",
        "bobbyplant",
        "carolplant",
        "ZQINVSERIAL0042",
    ] {
        assert!(!contains(&bytes, leak), "{leak} reached the export");
    }
    for placeholder in ["<serial-1>", "<uuid-1>", "<ssid-1>", "<user-1>"] {
        assert!(contains(&bytes, placeholder), "{placeholder} missing: the values were replaced, not dropped");
    }
    assert!(contains(&bytes, "Error updating SMART data"), "the text around the redacted part is kept");
    assert!(
        contains(&bytes, "PWD=/srv") && contains(&bytes, "USER=root"),
        "root and a working directory stay readable"
    );
    // One account is one placeholder.
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let users: std::collections::BTreeSet<String> = text
        .match_indices("<user-")
        .map(|(i, _)| text[i..].chars().take_while(|c| *c != '>').collect::<String>())
        .collect();
    assert_eq!(users.len(), 2, "bobbyplant and carolplant, one placeholder each: {users:?}");
}

#[test]
fn a_long_log_line_is_redacted_before_it_is_cut() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 5.0)]);
    // The public address straddles the 2000-character display cut of a message, at every offset.
    let ip = "203.0.113.77";
    for (i, start) in (1980..=2002_usize).enumerate() {
        let msg = format!("{}-{ip}-end", "y".repeat(start));
        r.kernel(T0 + (2 + i as i64) * SEC, Severity::Warning, &msg, &[]);
    }
    r.finish(EndReason::CleanStop);
    let bytes = run_export(&e, "cut");
    for n in 5..=ip.len() {
        assert!(!contains(&bytes, &ip[..n]), "address prefix `{}` leaked through a cut", &ip[..n]);
    }
}

/// Analysis used to cut log text at 160 characters before the export redacted it, so an address straddling
/// that cut left a prefix in the previous-run section.
#[test]
fn a_planted_address_never_leaks_a_prefix_through_the_previous_run_section() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    for i in 0..60 {
        r.sample(T0 + i * SEC, &[("cpu.total.util", 5.0)]);
    }
    let ip = "198.51.100.234";
    for (i, start) in (120..=134_usize).enumerate() {
        let msg = format!("Kernel panic - not syncing: {} {ip} tail", "p".repeat(start));
        r.kernel(T0 + 61 * SEC + i as i64 * 10, Severity::Emergency, &msg, &[hypsicare_core::EventTag::Panic]);
    }
    r.abandon();
    let bytes = run_export(&e, "previous-run-cut");
    assert!(contains(&bytes, "Kernel panic"), "the previous-run section did not list the panic");
    for n in 5..=ip.len() {
        assert!(!contains(&bytes, &ip[..n]), "address prefix `{}` leaked through a cut", &ip[..n]);
    }
}

/// Unit names of service changes reach the incident section whole, so the redactor sees the escaped serial and
/// UUIDs (they used to be rewritten and cut at 64 characters first).
#[test]
fn service_change_unit_names_do_not_leak_serials_or_uuids_into_an_export() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    for i in 0..60 {
        r.sample(T0 + i * SEC, &[("cpu.total.util", 5.0)]);
    }
    for (i, u) in [
        r"systemd-fsck@dev-disk-by\x2did-ata\x2dST1000DM003_Z1D5ABCD\x2dpart1.service",
        r"systemd-fsck@dev-disk-by\x2duuid-3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.service",
    ]
    .iter()
    .enumerate()
    {
        r.service_change(T0 + 50 * SEC + i as i64 * SEC, u, "active/running", "failed/failed");
    }
    r.abandon();
    let bytes = run_export(&e, "unit-names");
    for leak in ["Z1D5ABCD", "3f1d2c4b", "444455556666"] {
        assert!(!contains(&bytes, leak), "{leak} leaked into the export");
    }
}
