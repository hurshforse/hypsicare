//! Firmware devices known to fwupd, read through `fwupdmgr get-devices --json`.
//!
//! `fwupdmgr` talks to the fwupd daemon over D-Bus and would *activate* the service if it were not
//! running. The inventory never starts services, so the command is run only when a `fwupd` process is
//! already present; otherwise the section reports `ServiceAbsent`.

use crate::util::run_tool;
use hypsicare_core::{CancelToken, Cancelled, CommandRunner, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};

/// A device fwupd manages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirmwareDevice {
    /// fwupd device id (stable hash; the diff key).
    pub device_id: String,
    /// Device name.
    pub name: Reading<String>,
    /// Vendor.
    pub vendor: Reading<String>,
    /// Installed firmware version.
    pub version: Reading<String>,
    /// fwupd plugin handling it.
    pub plugin: Reading<String>,
    /// Hardware GUIDs.
    pub guids: Vec<String>,
    /// Whether fwupd can update it.
    pub updatable: Reading<bool>,
}

/// Arguments for the fwupd query: read-only, non-interactive, no metadata refresh prompts.
pub const FWUPDMGR_ARGS: [&str; 6] =
    ["get-devices", "--json", "--no-unreported-check", "--no-metadata-check", "--no-remote-check", "--no-history"];

/// `true` when a process named `name` is running (scans `/proc/<pid>/comm`).
pub(crate) fn process_running(root: &SysRoot, name: &str, cancel: &CancelToken) -> Result<Reading<bool>, Cancelled> {
    let entries = match root.list_dir("/proc") {
        Reading::Value(e) => e,
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    };
    for pid in entries.iter().filter(|e| !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit())) {
        cancel.check()?;
        if let Reading::Value(c) = root.read_trimmed(format!("/proc/{pid}/comm"))
            && c == name
        {
            return Ok(Reading::Value(true));
        }
    }
    Ok(Reading::Value(false))
}

/// Parses the JSON printed by `fwupdmgr get-devices --json`. Missing optional keys become
/// `Unavailable(NotPresent)`; a document that is not the expected shape is an error.
///
/// # Errors
/// A [`Missing`] describing why the text is not usable.
pub fn parse_fwupd_devices(text: &str) -> Result<Vec<FirmwareDevice>, Missing> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| Missing::error(format!("fwupdmgr output is not JSON: {e}")))?;
    let devices = v
        .get("Devices")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| Missing::error("fwupdmgr JSON has no Devices array"))?;
    let mut out = Vec::new();
    for d in devices {
        let Some(obj) = d.as_object() else { continue };
        let s = |k: &str| match obj.get(k).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) {
            Some(v) => Reading::Value(crate::util::clip(v, 160)),
            None => Reading::missing_with(Unavailable::NotPresent, format!("fwupd lists no {k}")),
        };
        let Some(id) = obj.get("DeviceId").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut guids: Vec<String> = obj
            .get("Guid")
            .and_then(serde_json::Value::as_array)
            .map(|a| a.iter().filter_map(|g| g.as_str()).map(|g| crate::util::clip(g, 64)).collect())
            .unwrap_or_default();
        guids.sort();
        let updatable = match obj.get("Flags").and_then(serde_json::Value::as_array) {
            Some(f) => Reading::Value(f.iter().any(|x| x.as_str() == Some("updatable"))),
            None => Reading::missing_with(Unavailable::NotPresent, "fwupd lists no Flags"),
        };
        out.push(FirmwareDevice {
            device_id: crate::util::clip(id, 64),
            name: s("Name"),
            vendor: s("Vendor"),
            version: s("Version"),
            plugin: s("Plugin"),
            guids,
            updatable,
        });
    }
    out.sort_by(|a, b| a.device_id.cmp(&b.device_id));
    Ok(out)
}

/// Collects firmware devices when fwupd is already running.
///
/// # Errors
/// [`Cancelled`] when `cancel` fires.
pub fn collect(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    enabled: bool,
    cancel: &CancelToken,
) -> Result<Reading<Vec<FirmwareDevice>>, Cancelled> {
    if !enabled {
        return Ok(Reading::missing_with(Unavailable::NotSampled, "fwupd query disabled by configuration"));
    }
    match process_running(root, "fwupd", cancel)? {
        Reading::Value(true) => {}
        Reading::Value(false) => {
            return Ok(Reading::missing_with(
                Unavailable::ServiceAbsent,
                "fwupd daemon is not running; the inventory will not start it (it would be D-Bus activated)",
            ));
        }
        Reading::Unavailable(m) => return Ok(Reading::Unavailable(m)),
    }
    Ok(match run_tool(runner, cancel, "fwupdmgr", &FWUPDMGR_ARGS) {
        Err(m) => Reading::Unavailable(m),
        Ok(out) => {
            let stdout = out.stdout_lossy();
            if stdout.trim().is_empty() {
                let err = out.stderr_lossy().to_ascii_lowercase();
                if err.contains("no hardware") || err.contains("no devices") {
                    Reading::missing_with(
                        Unavailable::NotPresent,
                        "fwupd reports no devices with firmware update support",
                    )
                } else if err.contains("failed to connect") || err.contains("daemon") {
                    Reading::missing_with(Unavailable::ServiceAbsent, "fwupd daemon is not reachable over D-Bus")
                } else {
                    Reading::Unavailable(crate::util::classify_failure("fwupdmgr", &out))
                }
            } else {
                match parse_fwupd_devices(&stdout) {
                    Ok(d) => Reading::Value(d),
                    Err(m) => Reading::Unavailable(m),
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_devices() {
        let j = r#"{"Devices":[{"Name":"UEFI dbx","DeviceId":"362301da643102b9f38477387e2193e57abaa590","Guid":["b","a"],"Plugin":"uefi_dbx","Flags":["internal","updatable"],"Vendor":"UEFI:Microsoft","Version":"371"},{"Name":"No id"},{"DeviceId":"zz","Flags":[]},7]}"#;
        let d = parse_fwupd_devices(j).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].guids, vec!["a", "b"]);
        assert_eq!(d[1].updatable, Reading::Value(false));
        assert_eq!(d[0].version, Reading::Value("371".into()));
    }

    #[test]
    fn parse_errors() {
        assert!(parse_fwupd_devices("not json").is_err());
        assert!(parse_fwupd_devices("{}").is_err());
        assert!(parse_fwupd_devices("[1,2]").is_err());
        assert_eq!(parse_fwupd_devices(r#"{"Devices":[]}"#).unwrap().len(), 0);
    }
}
