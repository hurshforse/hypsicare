//! Access model for drive health: unprivileged first; on a permission failure the result carries the
//! exact `pkexec /usr/libexec/hypsicare/hypsicare-helper-<class> ...` argv that would unlock it. This module never runs `pkexec`.

use super::health::SelfTestKind;
use super::health::{DriveHealth, HealthSource};
use super::nvme::{
    NvmeHwmonTemps, merge_id_ctrl, nvme_controller_of, nvme_controllers_of, parse_nvme_id_ctrl, parse_nvme_smart_log,
    read_nvme_hwmon,
};
use super::smartctl::parse_smartctl_json;
use crate::util::valid_device_name;
use hypsicare_core::{CancelToken, CommandOutput, CommandRunner, CommandSpec, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Program that elevates (never executed by this crate; the app runs it after the user approves).
pub const PKEXEC: &str = "pkexec";
/// The installed helper for read-only drive health (`smart-read`, `nvme-log`). Packaging installs one
/// executable per polkit action under `/usr/libexec/hypsicare/`, and polkit picks the action from this exact
/// path (see `hypsicare-helper`'s `Class::EXE_NAMES`), so the argv must name it, not a bare program name.
pub const HELPER_DRIVE_READ: &str = "/usr/libexec/hypsicare/hypsicare-helper-drive-read";
/// The installed helper for drive self-tests (`smart-selftest`).
pub const HELPER_DRIVE_SELFTEST: &str = "/usr/libexec/hypsicare/hypsicare-helper-drive-selftest";

/// `true` when `program` is one of the helper executables this crate builds invocations for.
#[must_use]
pub fn is_helper_program(program: &str) -> bool {
    program == HELPER_DRIVE_READ || program == HELPER_DRIVE_SELFTEST
}

/// An argv the *app* may execute (after explicit user approval) to unlock a privileged action.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HelperInvocation {
    /// Complete argv, program first (`["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-drive-read", "smart-read", "sda"]`).
    pub argv: Vec<String>,
}

impl HelperInvocation {
    fn new(program: &str, verb: &[&str], dev: &str) -> Self {
        let mut argv = vec![PKEXEC.to_string(), program.to_string()];
        argv.extend(verb.iter().map(|s| (*s).to_string()));
        argv.push(dev.to_string());
        Self { argv }
    }

    /// `pkexec <drive-read helper> smart-read <dev>`: prints smartctl JSON for the drive.
    #[must_use]
    pub fn smart_read(dev: &str) -> Self {
        Self::new(HELPER_DRIVE_READ, &["smart-read"], dev)
    }

    /// `pkexec <drive-read helper> nvme-log <dev>`: prints the NVMe SMART log as JSON.
    #[must_use]
    pub fn nvme_log(dev: &str) -> Self {
        Self::new(HELPER_DRIVE_READ, &["nvme-log"], dev)
    }

    /// `pkexec <drive-selftest helper> smart-selftest <dev> short|extended|abort`.
    #[must_use]
    pub fn smart_selftest(dev: &str, kind: SelfTestKind) -> Option<Self> {
        let k = match kind {
            SelfTestKind::Short => "short",
            SelfTestKind::Extended => "extended",
            SelfTestKind::Abort => "abort",
            SelfTestKind::Other => return None,
        };
        let mut s = Self::new(HELPER_DRIVE_SELFTEST, &["smart-selftest"], dev);
        s.argv.push(k.to_string());
        Some(s)
    }

    /// A display string for the UI (for humans; arguments are plain tokens so no quoting is needed).
    #[must_use]
    pub fn display(&self) -> String {
        self.argv.join(" ")
    }
}

/// One external command attempt, for transparency in the UI ("what was tried").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAttempt {
    /// argv that was run.
    pub argv: Vec<String>,
    /// Short outcome text.
    pub outcome: String,
}

/// Everything the reader learned about one drive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthReport {
    /// Kernel name.
    pub device: String,
    /// The health record or the reason there is none.
    pub health: Reading<DriveHealth>,
    /// When `health` is `PermissionDenied`: the helper invocation that would unlock it.
    pub unlock: Option<HelperInvocation>,
    /// NVMe temperature straight from hwmon (no tool, no privilege); `NotPresent` for non-NVMe.
    pub hwmon: Reading<NvmeHwmonTemps>,
    /// Best available temperature: the drive log if there is one, else hwmon.
    pub temperature_c: Reading<f64>,
    /// What was tried and how each attempt ended.
    pub attempts: Vec<ToolAttempt>,
}

/// `smartctl` argv for reading health: JSON, everything, never wake a sleeping drive. This does **not**
/// start any self-test or scan.
#[must_use]
pub fn smartctl_argv(dev: &str) -> Vec<String> {
    ["smartctl", "--json", "-a", "-n", "standby", &format!("/dev/{dev}")].iter().map(|s| (*s).to_string()).collect()
}

/// `nvme smart-log` argv.
#[must_use]
pub fn nvme_smart_log_argv(dev: &str) -> Vec<String> {
    ["nvme", "smart-log", &format!("/dev/{dev}"), "-o", "json"].iter().map(|s| (*s).to_string()).collect()
}

/// `nvme id-ctrl` argv.
#[must_use]
pub fn nvme_id_ctrl_argv(dev: &str) -> Vec<String> {
    ["nvme", "id-ctrl", &format!("/dev/{dev}"), "-o", "json"].iter().map(|s| (*s).to_string()).collect()
}

/// Parses output relayed by `hypsicare-helper` (`smart-read` prints smartctl JSON, `nvme-log` prints the
/// nvme-cli SMART log JSON). The source is marked [`HealthSource::Helper`].
#[must_use]
pub fn parse_helper_output(device: &str, stdout: &str) -> Reading<DriveHealth> {
    // The helper wraps what it relays in an envelope (`{"ok":true,"verb":...,"data":{...}}`); unwrap it.
    let unwrapped;
    let stdout = match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        Ok(serde_json::Value::Object(o)) if o.get("ok").is_some_and(serde_json::Value::is_boolean) => {
            match o.get("data").filter(|d| d.is_object()) {
                Some(d) => {
                    unwrapped = d.to_string();
                    unwrapped.as_str()
                }
                None => return Reading::Unavailable(Missing::error("the helper returned no drive data")),
            }
        }
        _ => stdout,
    };
    let mut r = parse_smartctl_json(stdout, Some(device), None);
    if r.is_unavailable() && !stdout.contains("\"smartctl\"") && stdout.contains("critical_warning") {
        r = parse_nvme_smart_log(stdout, Some(device));
    }
    r.map(|mut h| {
        h.source = HealthSource::Helper;
        h
    })
}

/// Reads drive health through a [`CommandRunner`] and a [`SysRoot`].
pub struct HealthReader<'a> {
    root: &'a SysRoot,
    runner: &'a dyn CommandRunner,
    timeout: Duration,
}

fn classify_text(text: &str) -> Option<Missing> {
    let l = text.to_lowercase();
    if l.contains("permission denied") || l.contains("operation not permitted") || l.contains("eacces") {
        Some(Missing::permission_denied(first_line(text)))
    } else if l.contains("no such file") || l.contains("no such device") {
        Some(Missing::not_present(first_line(text)))
    } else {
        None
    }
}

fn first_line(s: &str) -> String {
    crate::util::clean_text(s.lines().find(|l| !l.trim().is_empty()).unwrap_or(""))
}

fn outcome_text(r: &Result<CommandOutput, Missing>) -> String {
    match r {
        Err(m) => format!("not run: {m}"),
        Ok(o) if o.timed_out => "timed out".into(),
        Ok(o) if o.cancelled => "cancelled".into(),
        Ok(o) => format!("exit {:?}{}", o.exit.code, if o.stdout_truncated { ", output truncated" } else { "" }),
    }
}

impl<'a> HealthReader<'a> {
    /// A reader with a 20 s per-command timeout.
    #[must_use]
    pub fn new(root: &'a SysRoot, runner: &'a dyn CommandRunner) -> Self {
        Self { root, runner, timeout: Duration::from_secs(20) }
    }

    /// Overrides the per-command timeout.
    #[must_use]
    pub fn with_timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }

    fn run(
        &self,
        argv: &[String],
        cancel: &CancelToken,
        attempts: &mut Vec<ToolAttempt>,
    ) -> Result<CommandOutput, Missing> {
        let spec =
            CommandSpec::new(argv[0].clone(), argv[1..].to_vec()).timeout(self.timeout).with_cancel(cancel.clone());
        let r = self.runner.run(&spec);
        attempts.push(ToolAttempt { argv: argv.to_vec(), outcome: outcome_text(&r) });
        r
    }

    fn smartctl(&self, dev: &str, cancel: &CancelToken, attempts: &mut Vec<ToolAttempt>) -> Reading<DriveHealth> {
        match self.run(&smartctl_argv(dev), cancel, attempts) {
            Err(m) => Reading::Unavailable(m),
            Ok(o) if o.timed_out => Reading::Unavailable(Missing::error("smartctl timed out")),
            Ok(o) if o.cancelled => Reading::Unavailable(Missing::error("cancelled")),
            Ok(o) => {
                if o.stdout_truncated {
                    return Reading::Unavailable(Missing::error("smartctl output exceeded the size cap"));
                }
                let stdout = o.stdout_lossy();
                if stdout.trim().is_empty() {
                    // Nothing on stdout: classify from stderr (old smartctl, or a crash).
                    let err = o.stderr_lossy();
                    return Reading::Unavailable(
                        classify_text(&err).unwrap_or_else(|| {
                            Missing::error(format!("smartctl printed no JSON: {}", first_line(&err)))
                        }),
                    );
                }
                parse_smartctl_json(&stdout, Some(dev), o.exit.code)
            }
        }
    }

    fn nvme_cli(&self, dev: &str, cancel: &CancelToken, attempts: &mut Vec<ToolAttempt>) -> Reading<DriveHealth> {
        let out = match self.run(&nvme_smart_log_argv(dev), cancel, attempts) {
            Err(m) => return Reading::Unavailable(m),
            Ok(o) if o.timed_out => return Reading::Unavailable(Missing::error("nvme smart-log timed out")),
            Ok(o) if o.cancelled => return Reading::Unavailable(Missing::error("cancelled")),
            Ok(o) => o,
        };
        let stdout = out.stdout_lossy();
        if !out.exit.success() || stdout.trim().is_empty() {
            let err = format!("{}\n{}", out.stderr_lossy(), stdout);
            return Reading::Unavailable(
                classify_text(&err)
                    .unwrap_or_else(|| Missing::error(format!("nvme smart-log failed: {}", first_line(&err)))),
            );
        }
        let mut h = parse_nvme_smart_log(&stdout, Some(dev));
        if let Reading::Value(ref mut health) = h
            && let Ok(o) = self.run(&nvme_id_ctrl_argv(dev), cancel, attempts)
        {
            if o.exit.success() {
                merge_id_ctrl(health, parse_nvme_id_ctrl(&o.stdout_lossy()));
            } else {
                health.nvme_id_ctrl = Reading::Unavailable(
                    classify_text(&o.stderr_lossy()).unwrap_or_else(|| Missing::error("nvme id-ctrl failed")),
                );
            }
        }
        h
    }

    /// Reads health for the whole disk `dev` (kernel name such as `sda` or `nvme0n1`).
    ///
    /// Order: validate the name and that it is a disk under `/sys/block`; `smartctl --json -a -n standby`;
    /// for NVMe, if that yields nothing, `nvme smart-log` + `nvme id-ctrl`. NVMe hwmon temperature is always
    /// read. A permission failure fills [`HealthReport::unlock`]. No scan or self-test is ever started.
    #[must_use]
    pub fn read(&self, dev: &str, cancel: &CancelToken) -> HealthReport {
        let mut attempts = Vec::new();
        let invalid = |m: Missing| HealthReport {
            device: dev.to_string(),
            health: Reading::Unavailable(m),
            unlock: None,
            hwmon: Reading::Unavailable(Missing::not_present("device not read")),
            temperature_c: Reading::Unavailable(Missing::not_present("device not read")),
            attempts: Vec::new(),
        };
        if !valid_device_name(dev) {
            return invalid(Missing::error(format!("{dev:?} is not a valid block device name")));
        }
        if !self.root.is_dir(format!("/sys/block/{dev}")) {
            return invalid(Missing::not_present(format!("/sys/block/{dev}")));
        }
        let is_nvme = nvme_controller_of(dev).is_some();
        let mut health = self.smartctl(dev, cancel, &mut attempts);
        let smartctl_absent = health.missing_reason().is_some_and(|m| m.kind == Unavailable::ServiceAbsent);
        let mut nvme_tried = false;
        if is_nvme && health.is_unavailable() && !cancel.is_cancelled() {
            let keep = health.missing_reason().is_some_and(|m| {
                matches!(m.kind, Unavailable::Asleep | Unavailable::NotSampled | Unavailable::NotPresent)
            });
            if !keep {
                nvme_tried = true;
                let alt = self.nvme_cli(dev, cancel, &mut attempts);
                let alt_absent = alt.missing_reason().is_some_and(|m| m.kind == Unavailable::ServiceAbsent);
                health = if alt.is_value() {
                    alt
                } else if smartctl_absent && alt_absent {
                    Reading::Unavailable(Missing::service_absent("smartctl and nvme-cli (nvme) are not installed"))
                } else if alt.missing_reason().is_some_and(|m| m.kind == Unavailable::PermissionDenied)
                    || smartctl_absent
                {
                    // A permission problem beats "tool absent"; if smartctl is missing nvme-cli's answer is all we have.
                    alt
                } else {
                    health
                };
            }
        }
        let denied = health.missing_reason().is_some_and(|m| m.kind == Unavailable::PermissionDenied);
        let unlock = denied.then(|| {
            if is_nvme && smartctl_absent && nvme_tried {
                HelperInvocation::nvme_log(dev)
            } else {
                HelperInvocation::smart_read(dev)
            }
        });

        let controllers = nvme_controllers_of(self.root, dev);
        let hwmon = if controllers.is_empty() {
            Reading::Unavailable(Missing::not_present(if is_nvme {
                "no NVMe controller could be resolved from sysfs"
            } else {
                "not an NVMe device"
            }))
        } else {
            // With several paths (multipath) the first controller that exposes hwmon temperatures wins.
            let mut last = Reading::Unavailable(Missing::not_present("no NVMe hwmon"));
            for c in &controllers {
                last = read_nvme_hwmon(self.root, c);
                if last.is_value() {
                    break;
                }
            }
            last
        };
        let temperature_c = match (&health, &hwmon) {
            (Reading::Value(h), _) if h.temperature_c.is_value() => h.temperature_c.clone(),
            (_, Reading::Value(t)) => t.composite_c.clone(),
            (Reading::Value(h), _) => h.temperature_c.clone(),
            (Reading::Unavailable(m), _) => Reading::Unavailable(m.clone()),
        };
        HealthReport { device: dev.to_string(), health, unlock, hwmon, temperature_c, attempts }
    }
}
