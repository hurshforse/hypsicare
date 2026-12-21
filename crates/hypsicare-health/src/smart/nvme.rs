//! NVMe: parsing `nvme smart-log -o json` / `nvme id-ctrl -o json` (current and old nvme-cli field
//! names), the SMART/Health log object that `smartctl` prints for NVMe, and the tool-free temperature
//! from hwmon.

use super::health::{
    DriveHealth, DriveProtocol, HealthSource, NvmeIdCtrl, NvmeSmartLog, SmartAssessment, TemperatureLimits,
};
use crate::util::{absent, clean_text, dig, f64_at, string_at, u64_any, value_as_f64, value_as_u64};
use hypsicare_core::{Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How the tool prints composite temperatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TempUnit {
    /// Plain degrees Celsius (`smartctl`).
    Celsius,
    /// `nvme-cli`: Kelvin, but some versions print Celsius; values below 200 are taken as Celsius (a
    /// reading of 200 degrees Celsius cannot occur, and -73 degrees Celsius cannot be a Kelvin reading).
    KelvinAuto,
}

pub(crate) fn temp_reading(v: Option<&Value>, unit: TempUnit, what: &str) -> Reading<f64> {
    let Some(v) = v else { return Reading::Unavailable(absent(what)) };
    let Some(f) = value_as_f64(v) else {
        return Reading::Unavailable(Missing::error(format!("{what}: not a number")));
    };
    match unit {
        TempUnit::Celsius => Reading::finite(f),
        TempUnit::KelvinAuto => {
            if f == 0.0 {
                Reading::Unavailable(Missing::unsupported(format!("{what}: controller reports 0 (not implemented)")))
            } else if f >= 200.0 {
                Reading::finite(f - 273.15)
            } else {
                Reading::finite(f)
            }
        }
    }
}

fn get<'a>(obj: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names.iter().find_map(|n| dig(obj, &[n]))
}

fn u64_names(obj: &Value, names: &[&str]) -> Reading<u64> {
    let paths: Vec<[&str; 1]> = names.iter().map(|n| [*n]).collect();
    let refs: Vec<&[&str]> = paths.iter().map(|p| p.as_slice()).collect();
    u64_any(obj, &refs)
}

fn pct_names(obj: &Value, names: &[&str]) -> Reading<f64> {
    match get(obj, names) {
        None => Reading::Unavailable(absent(names.first().copied().unwrap_or(""))),
        Some(v) => value_as_f64(v).map_or_else(
            || Reading::Unavailable(Missing::error(format!("{}: not a number", names[0]))),
            Reading::finite,
        ),
    }
}

/// Parses an NVMe SMART/Health log object (nvme-cli or smartctl field names, current or old).
pub(crate) fn parse_nvme_log_value(v: &Value, unit: TempUnit) -> NvmeSmartLog {
    let critical_warning = match get(v, &["critical_warning", "Critical Warning"]) {
        None => Reading::Unavailable(absent("critical_warning")),
        Some(x) => match value_as_u64(x).and_then(|n| u8::try_from(n).ok()) {
            Some(b) => Reading::Value(b),
            None => Reading::Unavailable(Missing::error("critical_warning: not a byte")),
        },
    };
    let mut sensors = Vec::new();
    // smartctl: "temperature_sensors": [..]
    if let Some(Value::Array(a)) = dig(v, &["temperature_sensors"]) {
        for (i, s) in a.iter().take(8).enumerate() {
            sensors.push((i as u8 + 1, temp_reading(Some(s), unit, "temperature_sensors")));
        }
    }
    // nvme-cli: "temperature_sensor_N" or "Temperature Sensor N"
    if sensors.is_empty() {
        for i in 1..=8u8 {
            let a = format!("temperature_sensor_{i}");
            let b = format!("Temperature Sensor {i}");
            if let Some(x) = dig(v, &[&a]).or_else(|| dig(v, &[&b])) {
                // A sensor reading of 0 means "not implemented", not 0 K / 0 C.
                sensors.push((i, temp_reading(Some(x), TempUnit::KelvinAuto, &a)));
            }
        }
    }
    NvmeSmartLog {
        critical_warning,
        temperature_c: temp_reading(get(v, &["temperature", "Temperature"]), unit, "temperature"),
        available_spare: pct_names(v, &["available_spare", "avail_spare", "Available Spare"]),
        available_spare_threshold: pct_names(
            v,
            &["available_spare_threshold", "spare_thresh", "Available Spare Threshold"],
        ),
        percentage_used: pct_names(v, &["percentage_used", "percent_used", "Percentage Used"]),
        endurance_group_critical_warning: u64_names(
            v,
            &["endurance_grp_critical_warning_summary", "endurance_group_critical_warning_summary"],
        ),
        data_units_read: u64_names(v, &["data_units_read", "Data Units Read"]),
        data_units_written: u64_names(v, &["data_units_written", "Data Units Written"]),
        host_reads: u64_names(v, &["host_reads", "host_read_commands", "Host Read Commands"]),
        host_writes: u64_names(v, &["host_writes", "host_write_commands", "Host Write Commands"]),
        controller_busy_time_min: u64_names(v, &["controller_busy_time", "Controller Busy Time"]),
        power_cycles: u64_names(v, &["power_cycles", "Power Cycles"]),
        power_on_hours: u64_names(v, &["power_on_hours", "Power On Hours"]),
        unsafe_shutdowns: u64_names(v, &["unsafe_shutdowns", "Unsafe Shutdowns"]),
        media_errors: u64_names(v, &["media_errors", "Media and Data Integrity Errors", "Media Errors"]),
        num_err_log_entries: u64_names(v, &["num_err_log_entries", "Number of Error Information Log Entries"]),
        warning_temp_time_min: u64_names(v, &["warning_temp_time", "Warning Temperature Time"]),
        critical_comp_time_min: u64_names(v, &["critical_comp_time", "Critical Composite Temperature Time"]),
        temperature_sensors_c: sensors,
        thm_temp1_trans_count: u64_names(v, &["thm_temp1_trans_count", "Thermal Management T1 Trans Count"]),
        thm_temp2_trans_count: u64_names(v, &["thm_temp2_trans_count", "Thermal Management T2 Trans Count"]),
        thm_temp1_total_time_s: u64_names(v, &["thm_temp1_total_time", "Thermal Management T1 Total Time"]),
        thm_temp2_total_time_s: u64_names(v, &["thm_temp2_total_time", "Thermal Management T2 Total Time"]),
    }
}

/// Copies the headline figures of an NVMe log into the generic [`DriveHealth`] fields.
pub(crate) fn fill_from_nvme_log(h: &mut DriveHealth, log: NvmeSmartLog) {
    const DATA_UNIT: u64 = 512_000; // NVMe data unit = 1000 x 512 bytes
    h.temperature_c = log.temperature_c.clone();
    h.power_on_hours = log.power_on_hours.clone();
    h.power_cycles = log.power_cycles.clone();
    h.unsafe_shutdowns = log.unsafe_shutdowns.clone();
    h.media_errors = log.media_errors.clone();
    h.error_log_count = log.num_err_log_entries.clone();
    h.critical_warning = log.critical_warning.clone();
    h.wear.percentage_used = log.percentage_used.clone();
    h.wear.available_spare_pct = log.available_spare.clone();
    h.wear.spare_threshold_pct = log.available_spare_threshold.clone();
    let bytes = |r: &Reading<u64>| {
        r.clone().and_then(|u| {
            u.checked_mul(DATA_UNIT)
                .map_or_else(|| Reading::Unavailable(Missing::error("data units overflow u64 bytes")), Reading::Value)
        })
    };
    h.wear.bytes_written = bytes(&log.data_units_written);
    h.wear.bytes_read = bytes(&log.data_units_read);
    // NVMe has no overall pass/fail bit; the closest thing the drive reports is critical_warning.
    // `assessment` stays unavailable unless smartctl printed `smart_status`.
    h.nvme_log = Reading::Value(log);
}

fn json_object(text: &str, tool: &str) -> Result<Value, Missing> {
    let v: Value = serde_json::from_str(text.trim())
        .map_err(|e| Missing::error(format!("{tool}: output is not valid JSON ({e})")))?;
    if v.is_object() { Ok(v) } else { Err(Missing::error(format!("{tool}: JSON output is not an object"))) }
}

/// Parses `nvme smart-log <dev> -o json` output into a [`DriveHealth`] (no identity, limits or self-tests).
///
/// # Errors
/// `Error` for text that is not a JSON object, `Unsupported` for an object with none of the known fields.
pub fn parse_nvme_smart_log(text: &str, device: Option<&str>) -> Reading<DriveHealth> {
    let v = match json_object(text, "nvme smart-log") {
        Ok(v) => v,
        Err(m) => return Reading::Unavailable(m),
    };
    let log = parse_nvme_log_value(&v, TempUnit::KelvinAuto);
    let recognised = log.critical_warning.is_value()
        || log.temperature_c.is_value()
        || log.power_on_hours.is_value()
        || log.percentage_used.is_value();
    if !recognised {
        return Reading::Unavailable(Missing::unsupported("nvme smart-log JSON has none of the expected fields"));
    }
    let mut h = DriveHealth::unreported(HealthSource::NvmeCli, DriveProtocol::Nvme);
    h.device = device.map(str::to_string);
    fill_from_nvme_log(&mut h, log);
    Reading::Value(h)
}

/// Parses `nvme id-ctrl <dev> -o json`.
///
/// # Errors
/// As [`parse_nvme_smart_log`].
pub fn parse_nvme_id_ctrl(text: &str) -> Reading<NvmeIdCtrl> {
    let v = match json_object(text, "nvme id-ctrl") {
        Ok(v) => v,
        Err(m) => return Reading::Unavailable(m),
    };
    let s = |names: &[&str]| -> Reading<String> {
        for n in names {
            if dig(&v, &[n]).is_some() {
                return string_at(&v, &[n]);
            }
        }
        Reading::Unavailable(absent(names[0]))
    };
    let id = NvmeIdCtrl {
        model: s(&["mn"]),
        serial: s(&["sn"]),
        firmware: s(&["fr"]),
        warning_temp_c: temp_limit(&v, "wctemp"),
        critical_temp_c: temp_limit(&v, "cctemp"),
        total_capacity_bytes: u64_names(&v, &["tnvmcap"]),
        namespaces: u64_names(&v, &["nn"]),
        oacs: u64_names(&v, &["oacs"]),
    };
    if id.model.is_unavailable() && id.firmware.is_unavailable() && id.oacs.is_unavailable() {
        return Reading::Unavailable(Missing::unsupported("nvme id-ctrl JSON has none of the expected fields"));
    }
    Reading::Value(id)
}

/// `wctemp`/`cctemp` are Kelvin; 0 means "no threshold defined".
fn temp_limit(v: &Value, key: &str) -> Reading<f64> {
    match f64_at(v, &[key]) {
        Reading::Value(0.0) => {
            Reading::Unavailable(Missing::unsupported(format!("{key}: controller defines no threshold")))
        }
        Reading::Value(k) if k >= 200.0 => Reading::finite(k - 273.15),
        Reading::Value(c) => Reading::finite(c),
        other => other,
    }
}

/// Merges an `id-ctrl` result into a health record (identity gaps, temperature limits).
pub fn merge_id_ctrl(h: &mut DriveHealth, id: Reading<NvmeIdCtrl>) {
    if let Reading::Value(ref i) = id {
        if h.identity.model.is_unavailable() {
            h.identity.model = i.model.clone();
        }
        if h.identity.serial.is_unavailable() {
            h.identity.serial = i.serial.clone();
        }
        if h.identity.firmware.is_unavailable() {
            h.identity.firmware = i.firmware.clone();
        }
        if h.identity.capacity_bytes.is_unavailable() {
            h.identity.capacity_bytes = i.total_capacity_bytes.clone();
        }
        // Fill gaps only: values the smartctl JSON already carried stay.
        if h.temperature_limits.warning_c.is_unavailable() {
            h.temperature_limits.warning_c = i.warning_temp_c.clone();
        }
        if h.temperature_limits.critical_c.is_unavailable() {
            h.temperature_limits.critical_c = i.critical_temp_c.clone();
        }
    }
    h.nvme_id_ctrl = id;
}

/// Maps smartctl's `smart_status.passed` for NVMe (shared with the ATA parser).
pub(crate) fn assessment_from_passed(p: bool) -> SmartAssessment {
    if p { SmartAssessment::ReportsPassed } else { SmartAssessment::ReportsFailed }
}

/// Temperature of an NVMe controller read from hwmon, without any tool or privilege.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NvmeHwmonTemps {
    /// The hwmon directory (`/sys/class/hwmon/hwmon3`), logical path.
    pub hwmon_path: String,
    /// Composite temperature (`Composite`, usually `temp1`), Celsius.
    pub composite_c: Reading<f64>,
    /// Driver-provided `temp1_max` (the drive's warning threshold, where exposed).
    pub max_c: Reading<f64>,
    /// Driver-provided `temp1_crit`.
    pub crit_c: Reading<f64>,
    /// `temp1_alarm` flag (set by the driver when the composite temperature crossed a threshold).
    pub alarm: Reading<bool>,
    /// Further sensors `(label, temperature)`.
    pub sensors_c: Vec<(String, Reading<f64>)>,
}

impl NvmeHwmonTemps {
    /// The limits as a [`TemperatureLimits`] (warning = `temp1_max`, critical = `temp1_crit`).
    #[must_use]
    pub fn limits(&self) -> TemperatureLimits {
        let mut l = TemperatureLimits::none("not exposed by the nvme hwmon driver");
        l.warning_c = self.max_c.clone();
        l.critical_c = self.crit_c.clone();
        l
    }
}

fn milli_c(root: &SysRoot, path: &str) -> Reading<f64> {
    root.read_i64(path).and_then(|m| Reading::finite(m as f64 / 1000.0))
}

/// The NVMe controller name (`nvme0`) for a namespace/block name (`nvme0n1`, `nvme0n1p2`), by name rules.
#[must_use]
pub fn nvme_controller_of(block_name: &str) -> Option<String> {
    let rest = block_name.strip_prefix("nvme")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() { None } else { Some(format!("nvme{digits}")) }
}

fn is_nvme_controller_name(c: &str) -> bool {
    c.strip_prefix("nvme").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

/// The NVMe controller(s) behind whole-disk namespace `block_name`, resolved from sysfs rather than guessed
/// from the name.
///
/// Without native multipath the namespace sits below its controller (`.../nvme/nvme0/nvme0n1`). With
/// native multipath (`CONFIG_NVME_MULTIPATH`) the visible block device is a *head* node below
/// `/sys/devices/virtual/nvme-subsystem/nvme-subsysN/`, its number is the subsystem instance, and the
/// controllers are the `nvmeM` entries of that subsystem (one or several paths). If sysfs cannot be
/// resolved the name rule of [`nvme_controller_of`] is the last resort.
#[must_use]
pub fn nvme_controllers_of(root: &SysRoot, block_name: &str) -> Vec<String> {
    if let Reading::Value(p) = root.resolve_link(format!("/sys/block/{block_name}")) {
        let comps: Vec<String> = p.iter().map(|c| c.to_string_lossy().into_owned()).collect();
        if let Some(c) = comps.iter().rev().skip(1).find(|c| is_nvme_controller_name(c)) {
            return vec![c.clone()];
        }
        if let Some(i) = comps.iter().position(|c| {
            c.strip_prefix("nvme-subsys").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        }) {
            let dir: std::path::PathBuf = std::iter::once("/".to_string()).chain(comps[..=i].iter().cloned()).collect();
            let mut ctrls: Vec<(u32, String)> = root
                .list_dir(&dir)
                .into_value()
                .unwrap_or_default()
                .into_iter()
                .filter(|n| is_nvme_controller_name(n))
                .filter_map(|n| Some((n[4..].parse().ok()?, n)))
                .collect();
            ctrls.sort();
            if !ctrls.is_empty() {
                return ctrls.into_iter().map(|(_, n)| n).collect();
            }
            // A head node whose controllers cannot be listed: the name number is the *subsystem*, so
            // the name rule would name the wrong controller. Report none rather than guess.
            return Vec::new();
        }
    }
    nvme_controller_of(block_name).into_iter().collect()
}

/// Reads the hwmon temperatures of NVMe controller `controller` (`nvme0`). Looks for a hwmon device
/// named `nvme` whose `device` link ends in the controller name.
///
/// # Errors
/// `NotPresent` when no such hwmon exists (older kernels, or a controller without the hwmon driver bound),
/// `PermissionDenied` when `/sys/class/hwmon` cannot be listed.
pub fn read_nvme_hwmon(root: &SysRoot, controller: &str) -> Reading<NvmeHwmonTemps> {
    let names = match root.list_dir("/sys/class/hwmon") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    for h in names {
        let base = format!("/sys/class/hwmon/{h}");
        if root.read_trimmed(format!("{base}/name")).value().map(String::as_str) != Some("nvme") {
            continue;
        }
        let dev_path = root.resolve_link(format!("{base}/device")).into_value();
        let matches =
            dev_path.as_ref().is_some_and(|p| p.file_name().is_some_and(|n| n.to_string_lossy() == controller));
        if !matches {
            continue;
        }
        let mut sensors = Vec::new();
        for i in 2..=8 {
            let p = format!("{base}/temp{i}_input");
            if root.exists(&p) {
                let label = root
                    .read_trimmed(format!("{base}/temp{i}_label"))
                    .into_value()
                    .map_or_else(|| format!("Sensor {i}"), |l| clean_text(&l));
                sensors.push((label, milli_c(root, &p)));
            }
        }
        return Reading::Value(NvmeHwmonTemps {
            hwmon_path: base.clone(),
            composite_c: milli_c(root, &format!("{base}/temp1_input")),
            max_c: milli_c(root, &format!("{base}/temp1_max")),
            crit_c: milli_c(root, &format!("{base}/temp1_crit")),
            alarm: root.read_u64(format!("{base}/temp1_alarm")).map(|v| v != 0),
            sensors_c: sensors,
        });
    }
    Reading::Unavailable(Missing::with_detail(Unavailable::NotPresent, format!("no hwmon device for {controller}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_names() {
        assert_eq!(nvme_controller_of("nvme0n1p2").as_deref(), Some("nvme0"));
        assert_eq!(nvme_controller_of("nvme12n3").as_deref(), Some("nvme12"));
        assert_eq!(nvme_controller_of("sda"), None);
        assert_eq!(nvme_controller_of("nvme"), None);
    }

    #[test]
    fn temperature_units() {
        let r = |v: f64| temp_reading(Some(&serde_json::json!(v)), TempUnit::KelvinAuto, "t");
        assert_eq!(r(308.0).value().map(|c| c.round()), Some(35.0));
        assert_eq!(r(35.0).value().copied(), Some(35.0));
        assert!(r(0.0).is_unavailable());
        assert!(temp_reading(Some(&serde_json::json!("hot")), TempUnit::Celsius, "t").is_unavailable());
    }
}
