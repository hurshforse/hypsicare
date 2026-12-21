//! Identifiers in exports and clipboard snippets: metric ids written by earlier builds hold mount points and
//! interface names in spellings no text rule knows. Content, file names and anchors must be free of them.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::incident::{IncidentRequest, build_incident};
use hypsicare_analyze::query::Query;
use hypsicare_core::{CancelToken, RedactionContext, Redactor, Unit};
use hypsicare_report::{Layout, RedactionPolicy, export, snippet};

const OLD_IDS: [&str; 6] = [
    "fs.run_media_plantuser_3f1d2c4b_1111_2222_3333_444455556666.used_pct",
    "fs.home_plantuser.used_pct",
    "fs.mnt_plantedwifinet_snplant12345x.used_pct",
    "net.enxaabbccddee77.rx_bps",
    "disk.ata_samsung_ssd_860_evo_1tb_s3z9nb0k123456x.util",
    "hwmon.hid_a4c138abcdef_battery.temp1",
];

const FRAGMENTS: [&str; 14] = [
    "plantuser",
    "plantedwifinet",
    "snplant",
    "3f1d2c4b",
    "444455556666",
    "1111_2222",
    "run_media",
    "aabbccddee77",
    "0013ef",
    "samsung",
    "s3z9nb",
    "a4c138",
    "abcdef",
    "mnt_planted",
];

fn context() -> RedactionContext {
    RedactionContext::new().with_username("plantuser").with_ssid("PlantedWifiNet").with_serial("SNPLANT12345X")
}

fn record(e: &Env) -> hypsicare_core::SessionId {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let mut decl: Vec<(&str, Unit)> = vec![("cpu.total.util", Unit::Percent)];
    decl.extend(OLD_IDS.iter().map(|i| (*i, Unit::Percent)));
    r.declare(&decl);
    for i in 0..600_i64 {
        let v = if i >= 540 { 97.0 } else { 40.0 + (i % 3) as f64 };
        let mut vals: Vec<(&str, f64)> = vec![("cpu.total.util", 10.0)];
        vals.extend(OLD_IDS.iter().map(|id| (*id, v)));
        r.sample(T0 + i * 5 * SEC, &vals);
    }
    r.abandon()
}

fn leak(bytes: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(bytes).to_lowercase().replace('\\', "");
    FRAGMENTS.iter().copied().find(|f| text.contains(f))
}

#[test]
fn old_style_metric_ids_do_not_reach_either_export_layout_content_or_file_names() {
    for layout in [Layout::SingleFile, Layout::Directory] {
        let e = env();
        record(&e);
        let mut req = pure_everything();
        req.options.layout = layout;
        req.redaction = RedactionPolicy { context: context(), ..RedactionPolicy::default() };
        let dest = e.tmp.path().join("out");
        export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
        // contents and relative paths (file names and anchors) of everything written
        let bytes = all_bytes(&dest);
        assert_eq!(leak(&bytes), None, "{layout:?}: {}", String::from_utf8_lossy(&bytes));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("fs.m"), "{layout:?}: the filesystem series is still exported under an opaque id");
        assert!(text.contains("cpu.total.util"));
    }
}

#[test]
fn old_style_metric_ids_do_not_reach_the_copy_as_markdown_snippets() {
    let e = env();
    let id = record(&e);
    let q = Query::new(&e.store, Scope::All);
    let report = build_incident(&q, &IncidentRequest::new(id)).unwrap();
    assert!(
        report.what_changed.metric_shifts.iter().any(|s| s.metric.as_str().starts_with("fs.run_media")),
        "the shift of the filesystem must be in the report: {:?}",
        report.what_changed.metric_shifts
    );
    let red = Redactor::with_context(&context());
    let md = snippet::incident_to_markdown(&report, Some(&red));
    assert_eq!(leak(md.as_bytes()), None, "{md}");
    assert!(md.contains("fs.m"), "{md}");
    // without any context the structure of the id still keeps the mount point out
    let bare = Redactor::new();
    let md = snippet::incident_to_markdown(&report, Some(&bare));
    for f in ["plantuser", "run_media", "3f1d2c4b", "samsung"] {
        assert!(!md.to_lowercase().replace('\\', "").contains(f), "{f}: {md}");
    }
}

/// Old-build ids whose units make the incident rules fire; the finding ids, the `supported by finding` and
/// `follows up finding` lines and the anchors are built from them.
const OLD_RULE_IDS: [(&str, Unit, f64, f64); 5] = [
    ("hwmon.hid_a4c138abcdef_battery.temp1", Unit::Celsius, 40.0, 99.0),
    ("hwmon.nvme_s4ewnx0m999999.in1", Unit::Volts, 12.0, 9.0),
    ("disk.dev_disk_by_id_ata_samsung_ssd_860_evo_1tb_s3z9nb0k123456x.smart.temp", Unit::Celsius, 40.0, 99.0),
    ("cpu.hwmon.k10temp.tdie_a4c138abcdef.temp", Unit::Celsius, 40.0, 99.0),
    ("hwmon.hid_aabbccddee77_fan.fan1", Unit::Rpm, 1500.0, 0.0),
];
const RULE_FRAGMENTS: [&str; 7] = ["a4c138", "abcdef", "s4ewnx", "999999", "s3z9nb", "samsung", "aabbccddee77"];

fn record_rules(e: &Env) -> hypsicare_core::SessionId {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let mut decl: Vec<(&str, Unit)> = vec![("cpu.total.util", Unit::Percent)];
    decl.extend(OLD_RULE_IDS.iter().map(|(i, u, _, _)| (*i, *u)));
    r.declare(&decl);
    for i in 0..600_i64 {
        let mut vals: Vec<(&str, f64)> = vec![("cpu.total.util", 10.0)];
        vals.extend(OLD_RULE_IDS.iter().map(|(id, u, lo, hi)| {
            let step = if *u == Unit::Rpm { i >= 300 } else { i >= 540 };
            (*id, if step { *hi } else { *lo })
        }));
        r.sample(T0 + i * 5 * SEC, &vals);
    }
    r.abandon()
}

fn rule_leak(bytes: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(bytes).to_lowercase().replace('\\', "");
    RULE_FRAGMENTS.iter().copied().find(|f| text.contains(f))
}

#[test]
fn finding_ids_from_old_thermal_voltage_and_fan_ids_are_opaque_in_exports_and_snippets() {
    for layout in [Layout::SingleFile, Layout::Directory] {
        let e = env();
        record_rules(&e);
        let mut req = pure_everything();
        req.options.layout = layout;
        req.redaction = RedactionPolicy { context: context(), ..RedactionPolicy::default() };
        let dest = e.tmp.path().join("out");
        export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
        let bytes = all_bytes(&dest);
        assert_eq!(rule_leak(&bytes), None, "{layout:?}: {}", String::from_utf8_lossy(&bytes));
        let text = String::from_utf8_lossy(&bytes);
        for prefix in ["thermal-ramp.", "voltage-sag."] {
            assert!(text.contains(prefix), "{layout:?}: no {prefix} finding exported");
        }
    }
    let e = env();
    let id = record_rules(&e);
    let q = Query::new(&e.store, Scope::All);
    let report = build_incident(&q, &IncidentRequest::new(id)).unwrap();
    assert!(report.findings.len() >= 3, "{:?}", report.findings.iter().map(|f| &f.id).collect::<Vec<_>>());
    for red in [Redactor::with_context(&context()), Redactor::new()] {
        let md = snippet::incident_to_markdown(&report, Some(&red));
        assert_eq!(rule_leak(md.as_bytes()), None, "{md}");
        for f in &report.findings {
            let one = snippet::finding_to_markdown(f, Some(&red));
            assert_eq!(rule_leak(one.as_bytes()), None, "{one}");
        }
    }
}
