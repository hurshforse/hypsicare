//! smartctl / nvme-cli JSON corpus: parsing, access model, self-tests, findings.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_core::{
    CancelToken, Confidence, Finding, Novelty, Reading, ScriptedCommandRunner, Severity, Unavailable,
};
use hypsicare_health::smart::selftest::{
    SelfTestKind, SelfTestRequest, SelfTestRequestError, SelfTestResult, SelfTestState, progress_argv,
};
use hypsicare_health::smart::{
    CriticalWarningBit, DriveHealth, DriveProtocol, FindingContext, HealthReader, HealthSource, HelperInvocation,
    SmartAssessment, SmartctlExitFlag, assess_drive, parse_helper_output, parse_nvme_id_ctrl, parse_nvme_smart_log,
    parse_selftest_progress, parse_smartctl_json, poll_selftest,
};

fn health(file: &str, dev: &str) -> DriveHealth {
    parse_smartctl_json(&fixture(file), Some(dev), None)
        .into_value()
        .unwrap_or_else(|| panic!("{file} should parse to a value"))
}

fn kind(r: &Reading<DriveHealth>) -> Unavailable {
    r.missing_reason().expect("unavailable").kind
}

fn ids(f: &[Finding]) -> Vec<String> {
    f.iter().map(|f| f.id.rsplit('.').next().unwrap().to_string()).collect()
}

fn assert_evidence_wording(findings: &[Finding]) {
    let banned = [
        "drive is failing",
        "drive is bad",
        "drive has failed",
        "is dying",
        "will fail",
        "replace the drive now",
        "healthy drive",
        "drive is dead",
    ];
    for f in findings {
        assert_ne!(f.confidence, Confidence::Verified, "{}: a drive-reported number is never Verified", f.id);
        assert_ne!(f.confidence, Confidence::Unknown);
        let text = format!("{} {}", f.title, f.summary).to_lowercase();
        for b in banned {
            assert!(!text.contains(b), "{}: banned verdict wording {b:?} in {text}", f.id);
        }
        assert!(f.summary.contains("evidence worth investigating"), "{}: summary lacks the evidence framing", f.id);
        assert!(!f.evidence.is_empty() && !f.evidence[0].description.is_empty(), "{}: no evidence", f.id);
    }
}

#[test]
fn healthy_sata_ssd() {
    let h = health("smartctl/sata_ssd_healthy.json", "sda");
    assert_eq!(h.identity.protocol, DriveProtocol::Ata);
    assert!(matches!(h.source, HealthSource::Smartctl { .. }));
    assert_eq!(h.identity.model.value().map(String::as_str), Some("CT1000MX500SSD1"));
    assert_eq!(h.identity.rotation_rpm, Reading::Value(0));
    assert_eq!(h.identity.capacity_bytes, Reading::Value(1_000_204_886_016));
    assert_eq!(h.assessment, Reading::Value(SmartAssessment::ReportsPassed));
    assert_eq!(h.temperature_c, Reading::Value(31.0));
    assert_eq!(h.power_on_hours, Reading::Value(21934));
    assert_eq!(h.power_cycles, Reading::Value(1210));
    assert_eq!(h.unsafe_shutdowns, Reading::Value(57));
    assert_eq!(h.reallocated_sectors, Reading::Value(0));
    assert_eq!(h.pending_sectors, Reading::Value(0));
    assert_eq!(h.offline_uncorrectable, Reading::Value(0));
    assert_eq!(h.crc_errors, Reading::Value(0));
    assert_eq!(h.error_log_count, Reading::Value(0));
    assert_eq!(h.wear.ata_life_remaining_pct, Reading::Value(98.0));
    assert_eq!(h.wear.ata_wear_attribute.value().map(String::as_str), Some("Percent_Lifetime_Remain"));
    assert_eq!(h.wear.bytes_written, Reading::Value(41_234_567_890 * 512));
    assert_eq!(h.ata_attributes.value().map(Vec::len), Some(12));
    assert_eq!(h.attribute(199).and_then(|a| a.raw_value.value().copied()), Some(0));
    assert_eq!(h.self_tests.short_minutes, Reading::Value(2));
    assert_eq!(h.self_tests.extended_minutes, Reading::Value(30));
    assert_eq!(h.self_tests.state, Reading::Value(SelfTestState::Idle));
    let hist = h.self_tests.history.value().unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].result, SelfTestResult::Passed);
    assert_eq!(hist[0].kind, SelfTestKind::Short);
    // Fields this SATA drive does not have stay unavailable, never zero.
    assert!(h.media_errors.is_unavailable());
    assert!(h.critical_warning.is_unavailable());
    assert!(h.nvme_log.is_unavailable());
    assert_eq!(h.wear.percentage_used.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
    assert!(assess_drive(&h, &FindingContext::default()).is_empty(), "a healthy reading yields no findings");
    // JSON round trip (recorder persistence).
    let j = serde_json::to_string(&h).unwrap();
    assert_eq!(serde_json::from_str::<DriveHealth>(&j).unwrap(), h);
}

#[test]
fn hdd_with_pending_sectors_and_failed_selftest() {
    let h = health("smartctl/sata_hdd_pending_sectors.json", "sdb");
    assert_eq!(h.pending_sectors, Reading::Value(48));
    assert_eq!(h.offline_uncorrectable, Reading::Value(48));
    assert_eq!(h.reallocated_sectors, Reading::Value(5264));
    assert_eq!(h.crc_errors, Reading::Value(3));
    assert_eq!(h.error_log_count, Reading::Value(3));
    assert_eq!(h.identity.rotation_rpm, Reading::Value(5400));
    assert_eq!(
        h.assessment,
        Reading::Value(SmartAssessment::ReportsPassed),
        "the drive itself says PASSED; we do not override it"
    );
    assert_eq!(h.temperature_limits.operating_max_c, Reading::Value(60.0));
    assert_eq!(h.temperature_limits.lifetime_max_c, Reading::Value(48.0));
    let st = h.tool_status.unwrap();
    assert_eq!(st.raw, 192);
    assert_eq!(st.flags(), vec![SmartctlExitFlag::ErrorLogHasErrors, SmartctlExitFlag::SelfTestLogHasErrors]);
    let hist = h.self_tests.history.value().unwrap();
    assert!(matches!(hist[0].result, SelfTestResult::Failed(_)));
    assert_eq!(hist[0].failing_lba, Reading::Value(812_349_921));
    assert_eq!(hist[0].kind, SelfTestKind::Extended);
    assert!(matches!(hist[2].result, SelfTestResult::Aborted(_)), "an abort is not a failure");
    assert_eq!(h.self_tests.failed_entries().len(), 1);

    let f = assess_drive(&h, &FindingContext::default());
    let got = ids(&f);
    for want in [
        "pending_sectors",
        "offline_uncorrectable",
        "reallocated_sectors",
        "self_test_failed",
        "error_log",
        "crc_errors_present",
    ] {
        assert!(got.contains(&want.to_string()), "missing {want}: {got:?}");
    }
    assert!(!got.contains(&"smart_status".to_string()), "drive says passed");
    assert_evidence_wording(&f);
    // First observation: every finding is New and says it has no baseline where a trend matters.
    assert!(f.iter().all(|x| x.novelty == Novelty::New));
    let pending = f.iter().find(|x| x.id.ends_with("pending_sectors")).unwrap();
    assert_eq!(pending.severity, Severity::Warning);
    assert!(pending.missing.iter().any(|m| m.contains("earlier reading")));
    assert!(pending.evidence[0].description.contains("48"));
    // Sorted most severe first.
    assert!(f.windows(2).all(|w| w[0].severity.as_syslog() <= w[1].severity.as_syslog()));
}

#[test]
fn trends_need_a_previous_reading() {
    let now = health("smartctl/sata_hdd_pending_sectors.json", "sdb");
    let mut before = now.clone();
    before.crc_errors = Reading::Value(1);
    before.reallocated_sectors = Reading::Value(5000);
    before.pending_sectors = Reading::Value(48);
    let f = assess_drive(&now, &FindingContext { previous: Some(&before), hwmon: None });
    let by = |s: &str| f.iter().find(|x| x.id.ends_with(s));
    let crc = by("crc_errors_rising").expect("crc rose 1 -> 3");
    assert_eq!(crc.severity, Severity::Warning);
    assert!(crc.evidence[0].description.contains("1 -> 3"));
    assert!(by("crc_errors_present").is_none());
    let re = by("reallocated_sectors").unwrap();
    assert_eq!(re.severity, Severity::Warning, "grown since previous");
    assert_eq!(re.novelty, Novelty::Repeated, "the rule already fired on the previous reading");
    assert_eq!(
        by("crc_errors_rising").unwrap().novelty,
        Novelty::New,
        "crc rule did not fire before (count 1 without baseline is only 'present' info)"
    );
}

#[test]
fn failed_overall_status_is_reported_as_the_drives_claim() {
    let h = health("smartctl/sata_failed_status.json", "sdd");
    assert_eq!(h.assessment, Reading::Value(SmartAssessment::ReportsFailed));
    assert_eq!(h.attribute(5).unwrap().when_failed.as_deref(), Some("FAILING_NOW"));
    // exit_status 8|16|64 in the JSON
    let st = h.tool_status.unwrap();
    assert!(
        st.has(SmartctlExitFlag::DiskFailing)
            && st.has(SmartctlExitFlag::PrefailAttributeNow)
            && st.has(SmartctlExitFlag::ErrorLogHasErrors)
    );
    let f = assess_drive(&h, &FindingContext::default());
    let s = f.iter().find(|x| x.id.ends_with("smart_status")).expect("status finding");
    assert_eq!(s.severity, Severity::Error);
    assert_eq!(s.confidence, Confidence::Suspected, "never Verified, even when smartctl says FAILED");
    assert!(s.title.contains("reports") && s.title.contains("evidence worth investigating"));
    assert!(ids(&f).contains(&"attribute_failing_now".to_string()));
    assert_evidence_wording(&f);
}

#[test]
fn usb_bridge_standby_and_permission_cases() {
    let r = parse_smartctl_json(&fixture("smartctl/usb_bridge_unsupported.json"), Some("sdc"), Some(1));
    assert_eq!(kind(&r), Unavailable::Unsupported);
    assert!(r.missing_reason().unwrap().detail.contains("USB bridge"));
    assert!(r.missing_reason().unwrap().detail.contains("does not guess"));

    let r = parse_smartctl_json(&fixture("smartctl/drive_in_standby.json"), Some("sdb"), Some(2));
    assert_eq!(kind(&r), Unavailable::Asleep);
    assert!(r.missing_reason().unwrap().detail.contains("standby"));

    let r = parse_smartctl_json(&fixture("smartctl/permission_denied_real.json"), Some("sda"), Some(2));
    assert_eq!(kind(&r), Unavailable::PermissionDenied);

    let r = parse_smartctl_json(&fixture("smartctl/usb_stick_no_smart.json"), Some("sde"), Some(4));
    assert_eq!(kind(&r), Unavailable::Unsupported);

    // Not JSON at all, empty, truncated.
    for bad in
        ["", "smartctl: command not found", "{", "[1,2,3]", "null", &fixture("smartctl/sata_ssd_healthy.json")[..300]]
    {
        assert_eq!(kind(&parse_smartctl_json(bad, None, None)), Unavailable::Error, "{bad:?}");
    }
}

#[test]
fn exit_status_bits_decoded_from_process_code_when_json_lacks_them() {
    let mut v: serde_json::Value = serde_json::from_str(&fixture("smartctl/sata_ssd_healthy.json")).unwrap();
    v["smartctl"].as_object_mut().unwrap().remove("exit_status");
    let h = parse_smartctl_json(&v.to_string(), Some("sda"), Some(32 | 64)).into_value().unwrap();
    assert_eq!(
        h.tool_status.unwrap().flags(),
        vec![SmartctlExitFlag::AttributeFailedInPast, SmartctlExitFlag::ErrorLogHasErrors]
    );
    let h = parse_smartctl_json(&v.to_string(), Some("sda"), None).into_value().unwrap();
    assert!(h.tool_status.is_none(), "no status known: not assumed 0");
}

#[test]
fn wrong_types_degrade_per_field() {
    let h = health("smartctl/wrong_types.json", "sda");
    assert_eq!(h.identity.model.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    assert_eq!(h.assessment.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    assert_eq!(h.power_on_hours.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    assert_eq!(h.temperature_c.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    assert_eq!(h.identity.capacity_bytes.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    assert_eq!(h.pending_sectors, Reading::Value(7), "numeric strings are accepted");
    assert_eq!(h.error_log_count, Reading::Value(4));
    assert_eq!(h.reallocated_sectors.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    assert!(h.parse_warnings.iter().any(|w| w.contains("attribute table entry 0")), "{:?}", h.parse_warnings);
    assert!(h.parse_warnings.iter().any(|w| w.contains("entry 1")));
    // The drive that parsed partially still yields findings from what is valid.
    assert!(ids(&assess_drive(&h, &FindingContext::default())).contains(&"pending_sectors".to_string()));
}

#[test]
fn nvme_via_smartctl() {
    let h = health("smartctl/nvme_healthy.json", "nvme0n1");
    assert_eq!(h.identity.protocol, DriveProtocol::Nvme);
    assert_eq!(h.temperature_c, Reading::Value(38.0));
    assert_eq!(h.wear.percentage_used, Reading::Value(3.0));
    assert_eq!(h.wear.available_spare_pct, Reading::Value(100.0));
    assert_eq!(h.wear.spare_threshold_pct, Reading::Value(10.0));
    assert_eq!(h.unsafe_shutdowns, Reading::Value(23));
    assert_eq!(h.media_errors, Reading::Value(0));
    assert_eq!(h.power_on_hours, Reading::Value(7890));
    assert_eq!(h.wear.bytes_written, Reading::Value(23_456_789 * 512_000));
    assert_eq!(h.critical_warning, Reading::Value(0));
    assert_eq!(h.assessment, Reading::Value(SmartAssessment::ReportsPassed));
    let log = h.nvme_log.value().unwrap();
    assert_eq!(log.temperature_sensors_c.len(), 2);
    assert_eq!(h.self_tests.state, Reading::Value(SelfTestState::Idle));
    assert!(assess_drive(&h, &FindingContext::default()).is_empty());

    let h = health("smartctl/nvme_critical_warning.json", "nvme0n1");
    assert_eq!(
        h.critical_warning_bits().into_value().unwrap(),
        vec![CriticalWarningBit::SpareBelowThreshold, CriticalWarningBit::ReliabilityDegraded]
    );
    let f = assess_drive(&h, &FindingContext::default());
    let got = ids(&f);
    for want in
        ["critical_warning", "media_errors", "wear", "spare_low", "self_test_failed", "error_log", "smart_status"]
    {
        assert!(got.contains(&want.to_string()), "missing {want}: {got:?}");
    }
    let cw = f.iter().find(|x| x.id.ends_with("critical_warning")).unwrap();
    assert_eq!(cw.severity, Severity::Error, "reliability-degraded bit");
    assert!(cw.evidence[0].description.contains("0x05"));
    let el = f.iter().find(|x| x.id.ends_with("error_log")).unwrap();
    assert_eq!(el.confidence, Confidence::Uncertain, "NVMe error log entries are often benign");
    assert_evidence_wording(&f);
    // The "entry not used" log slot was skipped.
    assert_eq!(h.self_tests.history.value().unwrap().len(), 1);
}

#[test]
fn nvme_cli_json_current_and_old_field_names() {
    let h = parse_nvme_smart_log(&fixture("nvme/smart_log_healthy.json"), Some("nvme0n1")).into_value().unwrap();
    assert!(matches!(h.source, HealthSource::NvmeCli));
    assert!((h.temperature_c.value().unwrap() - 34.85).abs() < 0.01, "Kelvin converted: {:?}", h.temperature_c);
    assert_eq!(h.wear.percentage_used, Reading::Value(2.0));
    assert_eq!(h.wear.available_spare_pct, Reading::Value(100.0));
    assert_eq!(h.wear.spare_threshold_pct, Reading::Value(10.0));
    assert_eq!(h.nvme_log.value().unwrap().data_units_read, Reading::Value(12_345_678), "numeric string accepted");
    assert_eq!(h.nvme_log.value().unwrap().host_reads, Reading::Value(234_567_890));
    let sensors = &h.nvme_log.value().unwrap().temperature_sensors_c;
    assert_eq!(sensors.len(), 3);
    assert!(sensors[2].1.is_unavailable(), "sensor value 0 means not implemented, not 0 degrees");
    assert!(assess_drive(&h, &FindingContext::default()).is_empty());

    let h =
        parse_nvme_smart_log(&fixture("nvme/smart_log_old_field_names.json"), Some("nvme0n1")).into_value().unwrap();
    assert!((h.temperature_c.value().unwrap() - 36.85).abs() < 0.01);
    assert_eq!(h.wear.percentage_used, Reading::Value(0.0));
    assert_eq!(h.wear.available_spare_pct, Reading::Value(100.0));
    assert_eq!(h.power_on_hours, Reading::Value(321));
    assert_eq!(h.nvme_log.value().unwrap().host_writes, Reading::Value(22222));
    assert_eq!(h.nvme_log.value().unwrap().warning_temp_time_min, Reading::Value(0));
    assert_eq!(h.nvme_log.value().unwrap().temperature_sensors_c.len(), 2);

    let h =
        parse_nvme_smart_log(&fixture("nvme/smart_log_critical_warning.json"), Some("nvme0n1")).into_value().unwrap();
    assert_eq!(h.critical_warning, Reading::Value(5));
    assert!((h.temperature_c.value().unwrap() - 81.0).abs() < 0.2);
    assert_eq!(h.media_errors, Reading::Value(41));
    assert_eq!(
        h.wear.bytes_read.missing_reason().map(|m| m.kind),
        Some(Unavailable::Error),
        "overflowing byte count is an error, not a wrapped number"
    );
    let f = assess_drive(&h, &FindingContext::default());
    assert!(ids(&f).contains(&"critical_warning".to_string()));
    assert!(ids(&f).contains(&"warning_temp_time".to_string()));
    assert!(ids(&f).contains(&"critical_comp_time".to_string()));
    assert_evidence_wording(&f);

    assert!(parse_nvme_smart_log("{}", None).is_unavailable());
    assert!(parse_nvme_smart_log("nvme: command not found", None).is_unavailable());
}

#[test]
fn nvme_id_ctrl_limits_drive_temperature_findings() {
    let id = parse_nvme_id_ctrl(&fixture("nvme/id_ctrl.json"));
    let idv = id.value().unwrap();
    assert_eq!(idv.model.value().map(String::as_str), Some("Samsung SSD 980 PRO 1TB"));
    assert!((idv.warning_temp_c.value().unwrap() - 84.85).abs() < 0.01);
    assert_eq!(idv.oacs, Reading::Value(23));
    let mut h = parse_nvme_smart_log(&fixture("nvme/smart_log_healthy.json"), Some("nvme0n1")).into_value().unwrap();
    hypsicare_health::smart::nvme::merge_id_ctrl(&mut h, id);
    assert_eq!(h.identity.model.value().map(String::as_str), Some("Samsung SSD 980 PRO 1TB"));
    assert!(assess_drive(&h, &FindingContext::default()).is_empty());
    h.temperature_c = Reading::Value(86.0);
    let f = assess_drive(&h, &FindingContext::default());
    let t = f.iter().find(|x| x.id.ends_with("temperature_over_limit")).expect("86 C >= wctemp 84.85 C");
    assert_eq!(t.severity, Severity::Error, "this drive's critical threshold equals its warning threshold (358 K)");
    assert!(t.title.contains("drive-reported"));
}

fn reader_fixture() -> Fx {
    let fx = Fx::new();
    for n in ["sda", "nvme0n1"] {
        fx.mkdir(&format!("/sys/block/{n}"));
    }
    fx
}

fn ok_exit(r: &ScriptedCommandRunner, argv: &[String], code: i32, stdout: &str) {
    let a: Vec<&str> = argv.iter().map(String::as_str).collect();
    r.exit(a[0], &a[1..], code, stdout, "");
}

#[test]
fn reader_permission_denied_returns_helper_invocation_and_never_runs_pkexec() {
    let fx = reader_fixture();
    let runner = ScriptedCommandRunner::new();
    ok_exit(
        &runner,
        &hypsicare_health::smart::access::smartctl_argv("sda"),
        2,
        &fixture("smartctl/permission_denied_real.json"),
    );
    let rep = HealthReader::new(&fx.root, &runner).read("sda", &CancelToken::new());
    assert_eq!(kind(&rep.health), Unavailable::PermissionDenied);
    let unlock = rep.unlock.expect("unlock invocation");
    assert_eq!(unlock.argv, ["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-drive-read", "smart-read", "sda"]);
    assert_eq!(unlock, HelperInvocation::smart_read("sda"));
    assert_eq!(unlock.display(), "pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda");
    let calls = runner.calls();
    assert_eq!(calls.len(), 1, "one unprivileged attempt only: {calls:?}");
    assert!(
        calls.iter().all(|c| c[0] != "pkexec" && !c.contains(&"-t".to_string()) && !c.contains(&"-X".to_string())),
        "{calls:?}"
    );
    assert!(calls[0].contains(&"-n".to_string()) && calls[0].contains(&"standby".to_string()), "never wake a drive");
    // The helper's output, once the app ran it, parses to a record marked as relayed.
    let relayed = parse_helper_output("sda", &fixture("smartctl/sata_ssd_healthy.json")).into_value().unwrap();
    assert!(matches!(relayed.source, HealthSource::Helper));
    let relayed_nvme = parse_helper_output("nvme0n1", &fixture("nvme/smart_log_healthy.json")).into_value().unwrap();
    assert!(matches!(relayed_nvme.source, HealthSource::Helper));
    assert_eq!(relayed_nvme.identity.protocol, DriveProtocol::Nvme);
}

#[test]
fn reader_success_unsupported_standby_and_absent() {
    let fx = reader_fixture();
    let runner = ScriptedCommandRunner::new();
    ok_exit(
        &runner,
        &hypsicare_health::smart::access::smartctl_argv("sda"),
        0,
        &fixture("smartctl/sata_ssd_healthy.json"),
    );
    let rep = HealthReader::new(&fx.root, &runner).read("sda", &CancelToken::new());
    assert!(rep.health.is_value());
    assert!(rep.unlock.is_none());
    assert_eq!(rep.temperature_c, Reading::Value(31.0));

    let runner = ScriptedCommandRunner::new();
    ok_exit(
        &runner,
        &hypsicare_health::smart::access::smartctl_argv("sda"),
        1,
        &fixture("smartctl/usb_bridge_unsupported.json"),
    );
    let rep = HealthReader::new(&fx.root, &runner).read("sda", &CancelToken::new());
    assert_eq!(kind(&rep.health), Unavailable::Unsupported);
    assert_eq!(runner.calls().len(), 1, "no automatic retry with -d sat");

    let runner = ScriptedCommandRunner::new();
    ok_exit(
        &runner,
        &hypsicare_health::smart::access::smartctl_argv("sda"),
        2,
        &fixture("smartctl/drive_in_standby.json"),
    );
    assert_eq!(
        kind(&HealthReader::new(&fx.root, &runner).read("sda", &CancelToken::new()).health),
        Unavailable::Asleep
    );

    let runner = ScriptedCommandRunner::new();
    runner.absent("smartctl");
    let rep = HealthReader::new(&fx.root, &runner).read("sda", &CancelToken::new());
    assert_eq!(kind(&rep.health), Unavailable::ServiceAbsent);
    assert_eq!(rep.health.missing_reason().unwrap().detail, "smartctl");
    assert!(rep.unlock.is_none(), "absent tool is not a permission problem");

    let runner = ScriptedCommandRunner::new();
    runner.timeout(
        "smartctl",
        &hypsicare_health::smart::access::smartctl_argv("sda")[1..].iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(kind(&HealthReader::new(&fx.root, &runner).read("sda", &CancelToken::new()).health), Unavailable::Error);
}

#[test]
fn reader_rejects_unsafe_and_unknown_device_names_without_running_anything() {
    let fx = reader_fixture();
    let runner = ScriptedCommandRunner::new();
    let reader = HealthReader::new(&fx.root, &runner);
    for bad in ["", "sda; reboot", "../etc", "-rf", "sda sdb", "sda\0", "nvme0n1p1/../x", "sdz"] {
        let rep = reader.read(bad, &CancelToken::new());
        assert!(rep.health.is_unavailable(), "{bad:?}");
        assert!(rep.unlock.is_none());
    }
    assert!(runner.calls().is_empty(), "{:?}", runner.calls());
}

#[test]
fn nvme_falls_back_to_nvme_cli_and_reads_hwmon_without_tools() {
    let fx = reader_fixture();
    // hwmon for controller nvme0, no tools installed at all.
    let ctrl = "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0";
    fx.mkdir(ctrl);
    fx.put("/sys/class/hwmon/hwmon3/name", "nvme\n");
    fx.put("/sys/class/hwmon/hwmon3/temp1_input", "38850\n");
    fx.put("/sys/class/hwmon/hwmon3/temp1_max", "83850\n");
    fx.put("/sys/class/hwmon/hwmon3/temp1_crit", "87850\n");
    fx.put("/sys/class/hwmon/hwmon3/temp1_label", "Composite\n");
    fx.put("/sys/class/hwmon/hwmon3/temp2_input", "40850\n");
    fx.put("/sys/class/hwmon/hwmon3/temp2_label", "Sensor 1\n");
    fx.link_to("/sys/class/hwmon/hwmon3/device", ctrl);
    // another nvme chip for nvme1 must not be picked
    fx.put("/sys/class/hwmon/hwmon4/name", "nvme\n");
    fx.put("/sys/class/hwmon/hwmon4/temp1_input", "99000\n");
    fx.link_to("/sys/class/hwmon/hwmon4/device", "/sys/devices/pci0000:00/0000:00:01.2/0000:02:00.0/nvme/nvme1");

    let runner = ScriptedCommandRunner::new();
    runner.absent("smartctl");
    runner.absent("nvme");
    let rep = HealthReader::new(&fx.root, &runner).read("nvme0n1", &CancelToken::new());
    assert_eq!(kind(&rep.health), Unavailable::ServiceAbsent);
    let hw = rep.hwmon.value().expect("hwmon works without any tool");
    assert_eq!(hw.composite_c, Reading::Value(38.85));
    assert_eq!(hw.max_c, Reading::Value(83.85));
    assert_eq!(hw.sensors_c.len(), 1);
    assert_eq!(rep.temperature_c, Reading::Value(38.85));
    // hwmon feeds temperature findings when the drive log has none.
    let mut h = parse_nvme_smart_log(&fixture("nvme/smart_log_healthy.json"), Some("nvme0n1")).into_value().unwrap();
    h.temperature_c = Reading::Unavailable(hypsicare_core::Missing::not_sampled());
    let mut hot = hw.clone();
    hot.composite_c = Reading::Value(90.0);
    let f = assess_drive(&h, &FindingContext { previous: None, hwmon: Some(&hot) });
    assert!(ids(&f).contains(&"temperature_over_limit".to_string()));

    // smartctl absent but nvme-cli present: nvme-cli path with id-ctrl merge.
    let runner = ScriptedCommandRunner::new();
    runner.absent("smartctl");
    ok_exit(
        &runner,
        &hypsicare_health::smart::access::nvme_smart_log_argv("nvme0n1"),
        0,
        &fixture("nvme/smart_log_healthy.json"),
    );
    ok_exit(&runner, &hypsicare_health::smart::access::nvme_id_ctrl_argv("nvme0n1"), 0, &fixture("nvme/id_ctrl.json"));
    let rep = HealthReader::new(&fx.root, &runner).read("nvme0n1", &CancelToken::new());
    let h = rep.health.value().expect("nvme-cli fallback");
    assert!(matches!(h.source, HealthSource::NvmeCli));
    assert!(h.nvme_id_ctrl.is_value());
    assert!((h.temperature_limits.warning_c.value().unwrap() - 84.85).abs() < 0.01);

    // nvme-cli permission failure carries the nvme-log helper invocation (smartctl absent).
    let runner = ScriptedCommandRunner::new();
    runner.absent("smartctl");
    let argv = hypsicare_health::smart::access::nvme_smart_log_argv("nvme0n1");
    let a: Vec<&str> = argv.iter().map(String::as_str).collect();
    runner.exit(a[0], &a[1..], 1, "", "Failed to open /dev/nvme0n1: Permission denied\n");
    let rep = HealthReader::new(&fx.root, &runner).read("nvme0n1", &CancelToken::new());
    assert_eq!(kind(&rep.health), Unavailable::PermissionDenied);
    assert_eq!(
        rep.unlock.unwrap().argv,
        ["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-drive-read", "nvme-log", "nvme0n1"]
    );
    assert_eq!(rep.temperature_c, Reading::Value(38.85), "temperature still available without privilege");
}

#[test]
fn self_test_requests_and_progress() {
    for (kind, word) in
        [(SelfTestKind::Short, "short"), (SelfTestKind::Extended, "extended"), (SelfTestKind::Abort, "abort")]
    {
        let r = SelfTestRequest::new("sda", kind).unwrap();
        assert_eq!(
            r.helper_invocation().argv,
            ["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-drive-selftest", "smart-selftest", "sda", word]
        );
    }
    assert_eq!(
        SelfTestRequest::new("sda", SelfTestKind::Extended).unwrap().privileged_tool_argv(),
        ["smartctl", "-t", "long", "/dev/sda"]
    );
    assert_eq!(
        SelfTestRequest::new("sda", SelfTestKind::Abort).unwrap().privileged_tool_argv(),
        ["smartctl", "-X", "/dev/sda"]
    );
    for bad in ["", "sda;reboot", "../sda", "-x", "a b", "sda/"] {
        assert!(
            matches!(SelfTestRequest::new(bad, SelfTestKind::Short), Err(SelfTestRequestError::InvalidDevice(_))),
            "{bad:?}"
        );
    }
    assert_eq!(SelfTestRequest::new("sda", SelfTestKind::Other), Err(SelfTestRequestError::UnsupportedKind));
    let fx = reader_fixture();
    assert!(SelfTestRequest::new("sda", SelfTestKind::Short).unwrap().validate_against(&fx.root).is_ok());
    assert_eq!(
        SelfTestRequest::new("sdq", SelfTestKind::Short).unwrap().validate_against(&fx.root),
        Err(SelfTestRequestError::UnknownDevice("sdq".into()))
    );
    let h = health("smartctl/sata_ssd_healthy.json", "sda");
    assert_eq!(SelfTestRequest::new("sda", SelfTestKind::Short).unwrap().estimated_minutes(&h), Reading::Value(2));
    assert_eq!(SelfTestRequest::new("sda", SelfTestKind::Extended).unwrap().estimated_minutes(&h), Reading::Value(30));
    assert!(SelfTestRequest::new("sda", SelfTestKind::Abort).unwrap().estimated_minutes(&h).is_unavailable());

    // Progress: remaining percent from the status byte / explicit field, history alongside.
    let info = parse_selftest_progress(&fixture("smartctl/sata_selftest_in_progress.json")).into_value().unwrap();
    assert_eq!(info.remaining_percent(), Some(90));
    assert_eq!(info.history.value().unwrap().len(), 2);
    assert_eq!(info.history.value().unwrap()[0].result, SelfTestResult::InProgress);
    assert_eq!(info.history.value().unwrap()[1].result, SelfTestResult::Passed);
    // Byte decode without the helper field: 0xF4 = in progress, 4 -> 40% remaining.
    let mut v: serde_json::Value = serde_json::from_str(&fixture("smartctl/sata_selftest_in_progress.json")).unwrap();
    v["ata_smart_data"]["self_test"]["status"] = serde_json::json!({"value": 244, "string": "in progress"});
    assert_eq!(parse_selftest_progress(&v.to_string()).into_value().unwrap().remaining_percent(), Some(40));
    // NVMe: 25% complete -> 75% remaining.
    let mut n: serde_json::Value = serde_json::from_str(&fixture("smartctl/nvme_healthy.json")).unwrap();
    n["nvme_self_test_log"]["current_self_test_operation"] =
        serde_json::json!({"value": 2, "string": "Extended self-test in progress"});
    n["nvme_self_test_log"]["current_self_test_completion_percent"] = serde_json::json!(25);
    let info = parse_selftest_progress(&n.to_string()).into_value().unwrap();
    assert_eq!(
        info.state.value(),
        Some(&SelfTestState::InProgress { remaining_percent: 75, kind: Some(SelfTestKind::Extended) })
    );
    // Nothing about self tests -> unavailable, with the reason when smartctl gave one.
    assert!(parse_selftest_progress(&fixture("smartctl/permission_denied_real.json")).is_unavailable());
    assert_eq!(
        parse_selftest_progress(&fixture("smartctl/permission_denied_real.json")).missing_reason().unwrap().kind,
        Unavailable::PermissionDenied
    );
    assert!(parse_selftest_progress("garbage").is_unavailable());

    // Polling through the runner.
    let runner = ScriptedCommandRunner::new();
    ok_exit(&runner, &progress_argv("sda"), 0, &fixture("smartctl/sata_selftest_in_progress.json"));
    let info = poll_selftest(&runner, &fx.root, "sda", &CancelToken::new()).into_value().unwrap();
    assert_eq!(info.remaining_percent(), Some(90));
    assert!(runner.calls()[0].iter().all(|a| a != "-t"), "polling never starts a test");
    assert!(poll_selftest(&runner, &fx.root, "bad name", &CancelToken::new()).is_unavailable());
}

#[test]
fn health_samples_keep_missing_missing() {
    let h = health("smartctl/sata_ssd_healthy.json", "sda");
    let ts = hypsicare_core::Timestamp::new(1, 2);
    let s = hypsicare_health::smart::health_samples("sda", &h, ts);
    let get = |n: &str| s.iter().find(|x| x.metric.as_str() == format!("disk.sda.smart.{n}")).unwrap().value.clone();
    assert_eq!(get("temp"), Reading::Value(31.0));
    assert_eq!(get("pending_sectors"), Reading::Value(0.0));
    assert!(get("media_errors").is_unavailable(), "SATA drive has no NVMe media-error counter");
    assert!(s.iter().all(|x| x.metric.is_well_formed()));
    assert_eq!(hypsicare_health::smart::health_metric_descs("sda").len(), s.len());
}

#[test]
fn nvme_selftest_format_abort_is_not_a_failure_and_reserved_values_are_unknown() {
    let h = health("smartctl/nvme_selftest_format_abort_thresholds.json", "nvme0n1");
    let hist = h.self_tests.history.value().unwrap();
    assert_eq!(hist.len(), 3);
    assert!(matches!(hist[0].result, SelfTestResult::Aborted(_)), "4h = aborted by Format NVM: {:?}", hist[0].result);
    assert!(matches!(hist[1].result, SelfTestResult::Unknown(_)), "Bh is reserved: {:?}", hist[1].result);
    assert_eq!(hist[2].result, SelfTestResult::Passed);
    assert!(h.self_tests.failed_entries().is_empty());
    let f = assess_drive(&h, &FindingContext::default());
    assert!(!ids(&f).contains(&"self_test_failed".to_string()), "{:?}", ids(&f));
    // 5h, 6h and 7h are real failures.
    let h = health("smartctl/nvme_hot_over_critical.json", "nvme0n1");
    assert!(matches!(h.self_tests.history.value().unwrap()[0].result, SelfTestResult::Failed(_)));
    assert!(ids(&assess_drive(&h, &FindingContext::default())).contains(&"self_test_failed".to_string()));
}

#[test]
fn nvme_smartctl_temperature_thresholds_are_wctemp_and_cctemp() {
    let h = health("smartctl/nvme_selftest_format_abort_thresholds.json", "nvme0n1");
    assert_eq!(h.temperature_limits.warning_c, Reading::Value(84.0));
    assert_eq!(h.temperature_limits.critical_c, Reading::Value(85.0));
    assert!(h.temperature_limits.operating_max_c.is_unavailable(), "ATA-only notion, not set for NVMe");
    let h = health("smartctl/nvme_hot_over_critical.json", "nvme0n1");
    let f = assess_drive(&h, &FindingContext::default());
    let t = f.iter().find(|x| x.id.ends_with("temperature_over_limit")).expect("over-limit finding");
    assert_eq!(t.severity, Severity::Error, "critical threshold crossed");
    assert!(t.title.contains("CCTEMP"), "{}", t.title);
    assert!(!t.title.contains("recommended operating maximum"));
    // Fallback key names.
    let mut v: serde_json::Value = serde_json::from_str(&fixture("smartctl/nvme_hot_over_critical.json")).unwrap();
    v.as_object_mut().unwrap().remove("nvme_composite_temperature_threshold");
    let h = parse_smartctl_json(&v.to_string(), Some("nvme0n1"), None).into_value().unwrap();
    assert_eq!(h.temperature_limits.warning_c, Reading::Value(84.0));
    assert_eq!(h.temperature_limits.critical_c, Reading::Value(85.0));
    // A zero threshold means "not implemented" and is never a limit.
    v["nvme_composite_temperature_threshold"] = serde_json::json!({"warning": 0, "critical": 0});
    v["temperature"] = serde_json::json!({"current": 90});
    let h = parse_smartctl_json(&v.to_string(), Some("nvme0n1"), None).into_value().unwrap();
    assert!(h.temperature_limits.critical_c.is_unavailable() && h.temperature_limits.warning_c.is_unavailable());
    assert!(!ids(&assess_drive(&h, &FindingContext::default())).contains(&"temperature_over_limit".to_string()));
}

#[test]
fn self_test_request_deserialisation_is_validated() {
    let ok: SelfTestRequest = serde_json::from_str(r#"{"device":"sda","kind":"Short"}"#).unwrap();
    assert_eq!(ok, SelfTestRequest::new("sda", SelfTestKind::Short).unwrap());
    let round: SelfTestRequest = serde_json::from_str(&serde_json::to_string(&ok).unwrap()).unwrap();
    assert_eq!(round, ok);
    for bad in [
        r#"{"device":"-x","kind":"Other"}"#,
        r#"{"device":"../../etc","kind":"Short"}"#,
        r#"{"device":"sda","kind":"Other"}"#,
        r#"{"device":"sda;reboot","kind":"Abort"}"#,
    ] {
        assert!(serde_json::from_str::<SelfTestRequest>(bad).is_err(), "{bad}");
    }
}

#[test]
fn drive_names_that_identify_the_drive_never_reach_metric_ids() {
    let h = health("smartctl/sata_ssd_healthy.json", "sda");
    let ts = hypsicare_core::Timestamp::new(1, 2);
    for dev in ["/dev/disk/by-id/ata-Samsung_SSD_860_EVO_1TB_S3Z9NB0K123456X", "my-backup-disk"] {
        let s = hypsicare_health::smart::health_samples(dev, &h, ts);
        let d = hypsicare_health::smart::health_metric_descs(dev);
        assert_eq!(s.len(), d.len());
        for id in s.iter().map(|x| x.metric.as_str()).chain(d.iter().map(|x| x.id.as_str())) {
            let l = id.to_lowercase();
            assert!(
                !l.contains("samsung") && !l.contains("s3z9nb") && !l.contains("backup") && !l.contains("by_id"),
                "{id}"
            );
            assert!(id.starts_with("disk.d") && id.contains(".smart."), "{id}");
        }
        assert!(d.iter().all(|x| x.label.contains(dev)), "the readable name stays in the label");
    }
    // a plain kernel name stays readable, with or without the /dev/ prefix
    let s = hypsicare_health::smart::health_samples("/dev/nvme0n1", &h, ts);
    assert!(s.iter().all(|x| x.metric.as_str().starts_with("disk.nvme0n1.smart.")));
}
