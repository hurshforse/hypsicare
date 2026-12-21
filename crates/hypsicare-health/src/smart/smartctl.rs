//! Parser for `smartctl --json -a` output.
//!
//! Each field is extracted independently from a [`serde_json::Value`]: one wrongly typed field becomes
//! `Unavailable(Error)` for that field only and never fails the whole drive. Text from the tool is
//! untrusted and is stripped of control characters.

use super::exit_status::SmartctlExitStatus;
use super::health::{
    AtaAttribute, DriveHealth, DriveProtocol, HealthSource, SelfTestEntry, SelfTestInfo, SelfTestKind, SelfTestResult,
    SelfTestState, SmartAssessment,
};
use super::nvme::{TempUnit, assessment_from_passed, fill_from_nvme_log, parse_nvme_log_value};
use crate::util::{absent, bool_at, clean_text, dig, f64_at, string_at, u64_any, u64_at, value_as_u64};
use hypsicare_core::{Missing, Reading, Unavailable};
use serde_json::Value;

/// One `smartctl.messages[]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartctlMessage {
    /// Text (untrusted).
    pub text: String,
    /// `information`, `warning`, `error`, ... as printed.
    pub severity: String,
}

fn messages(v: &Value) -> Vec<SmartctlMessage> {
    dig(v, &["smartctl", "messages"])
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let text = clean_text(m.get("string")?.as_str()?);
                    let severity = m.get("severity").and_then(Value::as_str).map_or_else(String::new, clean_text);
                    Some(SmartctlMessage { text, severity })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn exit_status_of(v: &Value, process_exit: Option<i32>) -> Option<SmartctlExitStatus> {
    dig(v, &["smartctl", "exit_status"])
        .and_then(value_as_u64)
        .and_then(|n| i64::try_from(n).ok())
        .and_then(SmartctlExitStatus::from_code)
        .or_else(|| process_exit.and_then(|c| SmartctlExitStatus::from_code(i64::from(c))))
}

/// Does the JSON carry any health data at all (as opposed to only identity / an error)?
fn has_health_data(v: &Value) -> bool {
    ["ata_smart_attributes", "nvme_smart_health_information_log", "smart_status", "scsi_grown_defect_list"]
        .iter()
        .any(|k| dig(v, &[k]).is_some())
        || dig(v, &["temperature", "current"]).is_some()
        || dig(v, &["power_on_time", "hours"]).is_some()
}

/// Maps tool messages to the reason there is no data, `None` if no known failure text is present.
#[must_use]
pub fn failure_from_messages(msgs: &[SmartctlMessage], exit: Option<SmartctlExitStatus>) -> Option<Missing> {
    let lower: Vec<(String, &SmartctlMessage)> = msgs.iter().map(|m| (m.text.to_lowercase(), m)).collect();
    let find = |needles: &[&str]| lower.iter().find(|(t, _)| needles.iter().any(|n| t.contains(n))).map(|(_, m)| m);
    if let Some(m) = find(&["permission denied", "operation not permitted"]) {
        return Some(Missing::permission_denied(m.text.clone()));
    }
    if let Some(m) = find(&["standby", "sleep mode", "idle mode"])
        && (find(&["in standby", "in sleep", "in idle"]).is_some() || m.text.to_lowercase().contains("exit("))
    {
        return Some(Missing::with_detail(Unavailable::Asleep, format!("drive in standby; not woken ({})", m.text)));
    }
    if let Some(m) = find(&["no such device", "no such file", "device not found"]) {
        return Some(Missing::not_present(m.text.clone()));
    }
    if let Some(m) = find(&[
        "unknown usb bridge",
        "unsupported usb bridge",
        "please specify device type",
        "unable to detect device type",
        "smart support is: unavailable",
        "device lacks smart capability",
        "does not support smart",
        "smart command failed",
        "illegal request",
    ]) {
        return Some(Missing::unsupported(format!(
            "{} (the drive or its USB bridge exposes no SMART data to the OS; hypsicare does not guess a bridge type)",
            m.text
        )));
    }
    if exit.is_some_and(|e| e.has(super::exit_status::SmartctlExitFlag::DeviceOpenFailed)) {
        let detail = lower
            .iter()
            .find(|(_, m)| m.severity == "error")
            .map_or_else(|| "device open failed".to_string(), |(_, m)| m.text.clone());
        return Some(Missing::error(detail));
    }
    None
}

fn ata_attr_raw(a: &Value) -> (Reading<u64>, Reading<String>) {
    let raw_value = u64_at(a, &["raw", "value"]);
    let raw_string = string_at(a, &["raw", "string"]);
    (raw_value, raw_string)
}

fn parse_attribute(a: &Value) -> Result<AtaAttribute, String> {
    let id = a
        .get("id")
        .and_then(value_as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .ok_or_else(|| "attribute without a valid id".to_string())?;
    let name = a
        .get("name")
        .and_then(Value::as_str)
        .map(clean_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("Attribute_{id}"));
    let when_failed = a
        .get("when_failed")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "-")
        .map(str::to_string);
    let (raw_value, raw_string) = ata_attr_raw(a);
    Ok(AtaAttribute {
        id,
        name,
        value: u64_at(a, &["value"]),
        worst: u64_at(a, &["worst"]),
        threshold: u64_at(a, &["thresh"]),
        when_failed,
        prefailure: bool_at(a, &["flags", "prefailure"]),
        raw_value,
        raw_string,
    })
}

/// Leading integer of smartctl's formatted raw string (`"0"`, `"40 (0 2)"`, `"12345h+23m"`), else the numeric raw value.
/// Some vendors pack extra counters into the upper bytes of the 48-bit raw value; the formatted string
/// then still starts with the plain count.
fn counter(attrs: &[AtaAttribute], id: u8) -> Reading<u64> {
    let Some(a) = attrs.iter().find(|a| a.id == id) else {
        return Reading::Unavailable(Missing::unsupported(format!("drive reports no ATA attribute {id}")));
    };
    if let Reading::Value(s) = &a.raw_string {
        let digits: String = s.trim_start().chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty()
            && let Ok(n) = digits.parse::<u64>()
        {
            return Reading::Value(n);
        }
    }
    a.raw_value.clone()
}

fn first_attr_by_name<'a>(attrs: &'a [AtaAttribute], names: &[&str]) -> Option<&'a AtaAttribute> {
    names.iter().find_map(|n| attrs.iter().find(|a| a.name.eq_ignore_ascii_case(n)))
}

fn self_test_kind(text: &str) -> SelfTestKind {
    let t = text.to_lowercase();
    if t.contains("short") {
        SelfTestKind::Short
    } else if t.contains("extended") || t.contains("long") {
        SelfTestKind::Extended
    } else if t.contains("abort") {
        SelfTestKind::Abort
    } else {
        SelfTestKind::Other
    }
}

/// Decodes an ATA self-test execution status byte (high nibble = status, low nibble = remaining/10).
pub(crate) fn ata_status_result(value: Option<u64>, passed: Option<bool>, text: &str) -> SelfTestResult {
    if let Some(v) = value {
        match (v >> 4) & 0xF {
            0 => return SelfTestResult::Passed,
            1 => {
                return SelfTestResult::Aborted(if text.is_empty() {
                    "aborted by host".into()
                } else {
                    text.to_string()
                });
            }
            2 => {
                return SelfTestResult::Aborted(if text.is_empty() {
                    "interrupted by reset".into()
                } else {
                    text.to_string()
                });
            }
            0xF => return SelfTestResult::InProgress,
            _ => {
                return SelfTestResult::Failed(if text.is_empty() {
                    format!("failure status 0x{v:02x}")
                } else {
                    text.to_string()
                });
            }
        }
    }
    match passed {
        Some(true) => SelfTestResult::Passed,
        Some(false) => SelfTestResult::Failed(text.to_string()),
        None => SelfTestResult::Unknown(text.to_string()),
    }
}

fn parse_ata_self_test_log(v: &Value, warnings: &mut Vec<String>) -> Reading<Vec<SelfTestEntry>> {
    let Some(table) = dig(v, &["ata_smart_self_test_log", "standard", "table"])
        .or_else(|| dig(v, &["ata_smart_self_test_log", "extended", "table"]))
    else {
        return if dig(v, &["ata_smart_self_test_log"]).is_some() {
            // The log exists and has no table: an empty history, not a missing one.
            Reading::Value(Vec::new())
        } else {
            Reading::Unavailable(absent("ata_smart_self_test_log"))
        };
    };
    let Some(arr) = table.as_array() else {
        return Reading::Unavailable(Missing::error("ata_smart_self_test_log table is not an array"));
    };
    let mut out = Vec::new();
    for (i, e) in arr.iter().enumerate() {
        if !e.is_object() {
            warnings.push(format!("self-test log entry {i}: not an object"));
            continue;
        }
        let kind_text = string_at(e, &["type", "string"]).into_value().unwrap_or_default();
        let status_text = string_at(e, &["status", "string"]).into_value().unwrap_or_default();
        let value = dig(e, &["status", "value"]).and_then(value_as_u64);
        let passed = dig(e, &["status", "passed"]).and_then(Value::as_bool);
        out.push(SelfTestEntry {
            kind: self_test_kind(&kind_text),
            kind_text,
            result: ata_status_result(value, passed, &status_text),
            lifetime_hours: u64_at(e, &["lifetime_hours"]),
            failing_lba: u64_at(e, &["lba"]),
        });
    }
    Reading::Value(out)
}

fn nvme_selftest_result(v: u64, text: &str) -> Option<SelfTestResult> {
    let t = |d: &str| if text.is_empty() { d.to_string() } else { text.to_string() };
    match v {
        0 => Some(SelfTestResult::Passed),
        // 1 host abort, 2 controller reset, 3 namespace removed, 4 Format NVM, 8 unknown reason, 9 sanitize:
        // the test did not run to completion, which says nothing about the media.
        1..=4 | 8 | 9 => Some(SelfTestResult::Aborted(t("aborted"))),
        // 5 fatal/unknown error, 6 unknown segment failed, 7 one or more segments failed.
        5..=7 => Some(SelfTestResult::Failed(t("self-test failed"))),
        0xF => None, // unused log slot
        // 0xA-0xE are reserved by the NVMe specification.
        _ => Some(SelfTestResult::Unknown(t(&format!("reserved self-test result 0x{v:x}")))),
    }
}

fn parse_nvme_self_test(
    v: &Value,
    warnings: &mut Vec<String>,
) -> (Reading<SelfTestState>, Reading<Vec<SelfTestEntry>>) {
    let Some(log) = dig(v, &["nvme_self_test_log"]) else {
        return (
            Reading::Unavailable(absent("nvme_self_test_log")),
            Reading::Unavailable(absent("nvme_self_test_log")),
        );
    };
    let state = match dig(log, &["current_self_test_operation", "value"]).and_then(value_as_u64) {
        None => Reading::Unavailable(absent("current_self_test_operation")),
        Some(0) => Reading::Value(SelfTestState::Idle),
        Some(op) => {
            let done = dig(log, &["current_self_test_completion_percent"]).and_then(value_as_u64).unwrap_or(0).min(100);
            Reading::Value(SelfTestState::InProgress {
                remaining_percent: u8::try_from(100 - done).unwrap_or(100),
                kind: Some(match op {
                    1 => SelfTestKind::Short,
                    2 => SelfTestKind::Extended,
                    _ => SelfTestKind::Other,
                }),
            })
        }
    };
    let history = match dig(log, &["table"]).and_then(Value::as_array) {
        None => Reading::Value(Vec::new()),
        Some(arr) => {
            let mut out = Vec::new();
            for (i, e) in arr.iter().enumerate() {
                let Some(rv) = dig(e, &["self_test_result", "value"]).and_then(value_as_u64) else {
                    warnings.push(format!("nvme self-test log entry {i}: no result value"));
                    continue;
                };
                let rtext = string_at(e, &["self_test_result", "string"]).into_value().unwrap_or_default();
                let Some(result) = nvme_selftest_result(rv, &rtext) else { continue };
                let code = dig(e, &["self_test_code", "value"]).and_then(value_as_u64).unwrap_or(0);
                let kind_text = string_at(e, &["self_test_code", "string"]).into_value().unwrap_or_default();
                out.push(SelfTestEntry {
                    kind: match code {
                        1 => SelfTestKind::Short,
                        2 => SelfTestKind::Extended,
                        0xF => SelfTestKind::Abort,
                        _ => self_test_kind(&kind_text),
                    },
                    kind_text,
                    result,
                    lifetime_hours: u64_at(e, &["power_on_hours"]),
                    failing_lba: u64_at(e, &["lba"]),
                });
            }
            Reading::Value(out)
        }
    };
    (state, history)
}

fn limit_c(v: &Value, key: &str) -> Reading<f64> {
    f64_at(v, &["temperature", key])
}

/// NVMe thresholds as smartctl prints them: `nvme_composite_temperature_threshold.{warning,critical}` are the
/// controller's WCTEMP/CCTEMP; older/other builds print them as `temperature.op_limit_max` and
/// `temperature.critical_limit_max`. They are NVMe composite thresholds, not ATA "recommended operating"
/// limits, so they go to `warning_c` / `critical_c` and `operating_max_c` stays unreported.
fn apply_nvme_temperature_limits(h: &mut DriveHealth, v: &Value) {
    let pick = |a: Reading<f64>, b: Reading<f64>| if a.is_unavailable() { b } else { a };
    let unreported = |what: &str| Reading::Unavailable(absent(what));
    let warn = pick(
        f64_at(v, &["nvme_composite_temperature_threshold", "warning"]),
        pick(limit_c(v, "op_limit_max"), limit_c(v, "limit_max")),
    );
    let crit = pick(f64_at(v, &["nvme_composite_temperature_threshold", "critical"]), limit_c(v, "critical_limit_max"));
    h.temperature_limits.warning_c =
        if warn.is_unavailable() { unreported("NVMe WCTEMP (warning composite temperature threshold)") } else { warn };
    h.temperature_limits.critical_c =
        if crit.is_unavailable() { unreported("NVMe CCTEMP (critical composite temperature threshold)") } else { crit };
    h.temperature_limits.operating_max_c = unreported("ATA-only recommended operating maximum");
    // A threshold of 0 means "not implemented" in NVMe id-ctrl; never treat it as a limit.
    for r in [&mut h.temperature_limits.warning_c, &mut h.temperature_limits.critical_c] {
        if matches!(r, Reading::Value(x) if *x <= 0.0) {
            *r = Reading::Unavailable(absent("NVMe temperature threshold (0 = not implemented)"));
        }
    }
}

fn parse_ata_into(h: &mut DriveHealth, v: &Value) {
    // Attribute table.
    if let Some(table) = dig(v, &["ata_smart_attributes", "table"]) {
        match table.as_array() {
            None => {
                h.ata_attributes = Reading::Unavailable(Missing::error("ata_smart_attributes.table is not an array"))
            }
            Some(arr) => {
                let mut attrs = Vec::with_capacity(arr.len());
                for (i, a) in arr.iter().enumerate() {
                    match parse_attribute(a) {
                        Ok(x) => attrs.push(x),
                        Err(e) => h.parse_warnings.push(format!("attribute table entry {i}: {e}")),
                    }
                }
                h.reallocated_sectors = counter(&attrs, 5);
                h.pending_sectors = counter(&attrs, 197);
                h.offline_uncorrectable = counter(&attrs, 198);
                h.crc_errors = counter(&attrs, 199);
                if let Some(a) = attrs.iter().find(|a| {
                    a.id == 174
                        || a.name.eq_ignore_ascii_case("Unexpect_Power_Loss_Ct")
                        || a.name.eq_ignore_ascii_case("Unsafe_Shutdown_Count")
                }) {
                    h.unsafe_shutdowns = counter(&attrs, a.id);
                }
                if let Some(a) = first_attr_by_name(
                    &attrs,
                    &[
                        "SSD_Life_Left",
                        "Percent_Lifetime_Remain",
                        "Media_Wearout_Indicator",
                        "Wear_Leveling_Count",
                        "Remaining_Lifetime_Perc",
                    ],
                ) {
                    h.wear.ata_wear_attribute = Reading::Value(a.name.clone());
                    h.wear.ata_life_remaining_pct = match a.value {
                        Reading::Value(n) if n <= 100 => Reading::Value(n as f64),
                        Reading::Value(n) => Reading::Unavailable(Missing::error(format!(
                            "{}: normalised value {n} out of range",
                            a.name
                        ))),
                        ref other => other.clone().map(|n| n as f64),
                    };
                }
                if let Some(a) = first_attr_by_name(&attrs, &["Total_LBAs_Written"]) {
                    let lbs = dig(v, &["logical_block_size"]).and_then(value_as_u64).unwrap_or(512);
                    h.wear.bytes_written = counter(&attrs, a.id).and_then(|n| {
                        n.checked_mul(lbs).map_or_else(
                            || Reading::Unavailable(Missing::error("Total_LBAs_Written overflows")),
                            Reading::Value,
                        )
                    });
                }
                if let Some(a) = first_attr_by_name(&attrs, &["Total_LBAs_Read"]) {
                    let lbs = dig(v, &["logical_block_size"]).and_then(value_as_u64).unwrap_or(512);
                    h.wear.bytes_read = counter(&attrs, a.id).and_then(|n| {
                        n.checked_mul(lbs).map_or_else(
                            || Reading::Unavailable(Missing::error("Total_LBAs_Read overflows")),
                            Reading::Value,
                        )
                    });
                }
                // Temperature fallback: attribute 194/190, low byte of the raw value.
                if h.temperature_c.is_unavailable()
                    && let Some(a) = attrs.iter().find(|a| a.id == 194).or_else(|| attrs.iter().find(|a| a.id == 190))
                    && let Reading::Value(raw) = a.raw_value
                {
                    let t = raw & 0xFF;
                    if t <= 150 {
                        h.temperature_c = Reading::Value(t as f64);
                    }
                }
                h.ata_attributes = Reading::Value(attrs);
            }
        }
    }
    h.power_cycles = u64_any(v, &[&["power_cycle_count"]]);
    h.error_log_count =
        u64_any(v, &[&["ata_smart_error_log", "summary", "count"], &["ata_smart_error_log", "extended", "count"]]);

    h.self_tests = parse_self_test_info(v, false, &mut h.parse_warnings);
}

/// Extracts the self-test state, duration estimates and history from a smartctl JSON object
/// (`-a`, or `-c -l selftest`). `nvme` selects the NVMe log layout.
pub(crate) fn parse_self_test_info(v: &Value, nvme: bool, warnings: &mut Vec<String>) -> SelfTestInfo {
    if nvme {
        let (state, history) = parse_nvme_self_test(v, warnings);
        return SelfTestInfo {
            state,
            short_minutes: Reading::Unavailable(absent("short self-test duration (NVMe does not report one)")),
            extended_minutes: u64_at(v, &["nvme_controller_capabilities", "extended_self_test_minutes"]),
            history,
        };
    }
    let (short, ext) = (
        u64_at(v, &["ata_smart_data", "self_test", "polling_minutes", "short"]),
        u64_at(v, &["ata_smart_data", "self_test", "polling_minutes", "extended"]),
    );
    let state = match dig(v, &["ata_smart_data", "self_test", "status", "value"]).and_then(value_as_u64) {
        None => Reading::Unavailable(absent("ata_smart_data.self_test.status")),
        Some(val) if (val >> 4) & 0xF == 0xF => {
            let rem = dig(v, &["ata_smart_data", "self_test", "status", "remaining_percent"])
                .and_then(value_as_u64)
                .unwrap_or_else(|| (val & 0xF) * 10)
                .min(100);
            Reading::Value(SelfTestState::InProgress {
                remaining_percent: u8::try_from(rem).unwrap_or(100),
                kind: None,
            })
        }
        Some(_) => Reading::Value(SelfTestState::Idle),
    };
    let history = parse_ata_self_test_log(v, warnings);
    SelfTestInfo { state, short_minutes: short, extended_minutes: ext, history }
}

fn parse_scsi_into(h: &mut DriveHealth, v: &Value) {
    if dig(v, &["scsi_grown_defect_list"]).is_some() {
        // Grown defects are the SCSI analogue of reallocated sectors.
        h.reallocated_sectors = u64_at(v, &["scsi_grown_defect_list"]);
    }
    h.power_cycles = u64_at(v, &["scsi_start_stop_cycle_counter", "accumulated_start_stop_cycles"]);
}

/// `true` for a field the tool simply did not print (as opposed to one it printed wrongly).
fn is_absent<T>(r: &Reading<T>) -> bool {
    r.missing_reason().is_some_and(|m| m.kind == Unavailable::Unsupported)
}

/// Parses `smartctl --json` text for the drive `device` (kernel name) into a [`DriveHealth`].
///
/// `process_exit` is the exit code of the smartctl process, used only if the JSON lacks its own `exit_status`.
///
/// The result is `Unavailable(..)` when there is no health data to show:
/// `PermissionDenied` (open failed with EACCES), `Asleep` (drive in standby, deliberately not woken),
/// `Unsupported` (USB bridge or drive without SMART), `NotPresent` (no such device) or `Error`
/// (not JSON / unexplained failure).
#[must_use]
pub fn parse_smartctl_json(text: &str, device: Option<&str>, process_exit: Option<i32>) -> Reading<DriveHealth> {
    let v: Value = match serde_json::from_str(text.trim()) {
        Ok(v) => v,
        Err(e) => {
            return Reading::Unavailable(Missing::error(format!("smartctl: output is not valid JSON ({e})")));
        }
    };
    if !v.is_object() {
        return Reading::Unavailable(Missing::error("smartctl: JSON output is not an object"));
    }
    let msgs = messages(&v);
    let exit = exit_status_of(&v, process_exit);

    if !has_health_data(&v) {
        if let Some(m) = failure_from_messages(&msgs, exit) {
            return Reading::Unavailable(m);
        }
        if dig(&v, &["smart_support", "available"]).and_then(Value::as_bool) == Some(false) {
            return Reading::Unavailable(Missing::unsupported("the device reports that it has no SMART support"));
        }
        if dig(&v, &["smart_support", "enabled"]).and_then(Value::as_bool) == Some(false) {
            return Reading::Unavailable(Missing::unsupported(
                "SMART is disabled on the drive (hypsicare does not change drive settings)",
            ));
        }
        return Reading::Unavailable(Missing::error("smartctl output contains no health data"));
    }

    let protocol =
        match dig(&v, &["device", "protocol"]).and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
            Some("ata") | Some("sata") => DriveProtocol::Ata,
            Some("nvme") => DriveProtocol::Nvme,
            Some("scsi") | Some("sas") => DriveProtocol::Scsi,
            _ => {
                if dig(&v, &["nvme_smart_health_information_log"]).is_some() {
                    DriveProtocol::Nvme
                } else if dig(&v, &["ata_smart_attributes"]).is_some() {
                    DriveProtocol::Ata
                } else {
                    DriveProtocol::Unknown
                }
            }
        };

    let version = match dig(&v, &["smartctl", "version"]).and_then(Value::as_array) {
        Some(a) => {
            let parts: Vec<String> = a.iter().filter_map(value_as_u64).map(|n| n.to_string()).collect();
            if parts.is_empty() {
                Reading::Unavailable(absent("smartctl.version"))
            } else {
                Reading::Value(parts.join("."))
            }
        }
        None => Reading::Unavailable(absent("smartctl.version")),
    };
    let mut h = DriveHealth::unreported(HealthSource::Smartctl { version }, protocol);
    h.device = device.map(str::to_string);
    h.tool_status = exit;
    h.messages = msgs.iter().map(|m| m.text.clone()).collect();

    h.identity.model = string_at(&v, &["model_name"]);
    if is_absent(&h.identity.model) {
        h.identity.model = string_at(&v, &["scsi_model_name"]);
    }
    h.identity.family = string_at(&v, &["model_family"]);
    h.identity.serial = string_at(&v, &["serial_number"]);
    h.identity.firmware = string_at(&v, &["firmware_version"]);
    if is_absent(&h.identity.firmware) {
        h.identity.firmware = string_at(&v, &["scsi_revision"]);
    }
    h.identity.capacity_bytes = match dig(&v, &["user_capacity", "bytes"]) {
        Some(_) => u64_at(&v, &["user_capacity", "bytes"]),
        None => u64_at(&v, &["nvme_total_capacity"]),
    };
    h.identity.rotation_rpm = u64_at(&v, &["rotation_rate"]);
    h.identity.device_type = string_at(&v, &["device", "type"]);

    h.assessment = match dig(&v, &["smart_status", "passed"]) {
        Some(Value::Bool(p)) => Reading::Value(assessment_from_passed(*p)),
        Some(_) => Reading::Unavailable(Missing::error("smart_status.passed is not a boolean")),
        None => match exit {
            // Bit 3 is only ever set when the drive itself says FAILING.
            Some(e) if e.has(super::exit_status::SmartctlExitFlag::DiskFailing) => {
                Reading::Value(SmartAssessment::ReportsFailed)
            }
            _ => Reading::Unavailable(absent("smart_status")),
        },
    };

    h.temperature_c = f64_at(&v, &["temperature", "current"]);
    h.temperature_limits.operating_max_c = limit_c(&v, "op_limit_max");
    h.temperature_limits.operating_min_c = limit_c(&v, "op_limit_min");
    h.temperature_limits.warning_c = limit_c(&v, "limit_max");
    h.temperature_limits.lifetime_min_c = limit_c(&v, "lifetime_min");
    h.temperature_limits.lifetime_max_c = limit_c(&v, "lifetime_max");
    h.power_on_hours = u64_at(&v, &["power_on_time", "hours"]);
    h.power_cycles = u64_at(&v, &["power_cycle_count"]);

    match protocol {
        DriveProtocol::Ata | DriveProtocol::Unknown => parse_ata_into(&mut h, &v),
        DriveProtocol::Scsi => parse_scsi_into(&mut h, &v),
        DriveProtocol::Nvme => {
            if let Some(log) = dig(&v, &["nvme_smart_health_information_log"]) {
                let parsed = parse_nvme_log_value(log, TempUnit::Celsius);
                fill_from_nvme_log(&mut h, parsed);
                // Prefer the top-level summary figures when the log omitted them.
                if h.power_on_hours.is_unavailable() {
                    h.power_on_hours = u64_at(&v, &["power_on_time", "hours"]);
                }
                if h.power_cycles.is_unavailable() {
                    h.power_cycles = u64_at(&v, &["power_cycle_count"]);
                }
                if h.temperature_c.is_unavailable() {
                    h.temperature_c = f64_at(&v, &["temperature", "current"]);
                }
            }
            h.self_tests = parse_self_test_info(&v, true, &mut h.parse_warnings);
            apply_nvme_temperature_limits(&mut h, &v);
        }
    }
    Reading::Value(h)
}
