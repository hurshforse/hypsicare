//! Self-test requests (executed by the app through the privileged helper), progress polling and history.

use super::access::HelperInvocation;
use super::health::{DriveHealth, DriveProtocol, SelfTestInfo};
pub use super::health::{SelfTestEntry, SelfTestKind, SelfTestResult, SelfTestState};
use super::smartctl::parse_self_test_info;
use crate::util::valid_device_name;
use hypsicare_core::{CancelToken, CommandRunner, CommandSpec, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Why a self-test request was refused before anything ran.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SelfTestRequestError {
    /// The device name is not a plausible kernel block-device name.
    #[error("{0:?} is not a valid block device name")]
    InvalidDevice(String),
    /// The device is not a whole disk listed in `/sys/block`.
    #[error("{0} is not a block device listed in /sys/block")]
    UnknownDevice(String),
    /// Only short, extended and abort exist as helper verbs.
    #[error("self-test kind is not supported by the helper")]
    UnsupportedKind,
}

/// A request to start (or abort) a drive self-test. It is only data: the app executes
/// [`SelfTestRequest::helper_invocation`] after the user approved this single action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawSelfTestRequest")]
pub struct SelfTestRequest {
    device: String,
    kind: SelfTestKind,
}

/// Unvalidated wire form of [`SelfTestRequest`]; deserialisation goes through [`SelfTestRequest::new`].
#[derive(Deserialize)]
struct RawSelfTestRequest {
    device: String,
    kind: SelfTestKind,
}

impl TryFrom<RawSelfTestRequest> for SelfTestRequest {
    type Error = SelfTestRequestError;

    fn try_from(r: RawSelfTestRequest) -> Result<Self, Self::Error> {
        Self::new(&r.device, r.kind)
    }
}

impl SelfTestRequest {
    /// Builds a request for kernel device name `device` (for example `sda`, `nvme0n1`).
    ///
    /// # Errors
    /// [`SelfTestRequestError::InvalidDevice`] for names outside the safe charset, and
    /// [`SelfTestRequestError::UnsupportedKind`] for [`SelfTestKind::Other`].
    pub fn new(device: &str, kind: SelfTestKind) -> Result<Self, SelfTestRequestError> {
        if !valid_device_name(device) {
            return Err(SelfTestRequestError::InvalidDevice(device.to_string()));
        }
        if kind == SelfTestKind::Other {
            return Err(SelfTestRequestError::UnsupportedKind);
        }
        Ok(Self { device: device.to_string(), kind })
    }

    /// Additionally checks that the device exists as a whole disk under `/sys/block`.
    ///
    /// # Errors
    /// [`SelfTestRequestError::UnknownDevice`].
    pub fn validate_against(&self, root: &SysRoot) -> Result<(), SelfTestRequestError> {
        if root.is_dir(format!("/sys/block/{}", self.device)) {
            Ok(())
        } else {
            Err(SelfTestRequestError::UnknownDevice(self.device.clone()))
        }
    }

    /// Kernel device name.
    #[must_use]
    pub fn device(&self) -> &str {
        &self.device
    }

    /// Requested kind.
    #[must_use]
    pub fn kind(&self) -> SelfTestKind {
        self.kind
    }

    /// The argv the app should run (after approval): `pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-selftest smart-selftest <dev> <kind>`.
    #[must_use]
    pub fn helper_invocation(&self) -> HelperInvocation {
        // `new` rejected `Other`, so this is always `Some`.
        HelperInvocation::smart_selftest(&self.device, self.kind)
            .unwrap_or_else(|| HelperInvocation { argv: Vec::new() })
    }

    /// What the helper runs as root (documentation and audit display only; this crate never runs it).
    #[must_use]
    pub fn privileged_tool_argv(&self) -> Vec<String> {
        let dev = format!("/dev/{}", self.device);
        match self.kind {
            SelfTestKind::Short => vec!["smartctl".into(), "-t".into(), "short".into(), dev],
            SelfTestKind::Extended => vec!["smartctl".into(), "-t".into(), "long".into(), dev],
            SelfTestKind::Abort | SelfTestKind::Other => vec!["smartctl".into(), "-X".into(), dev],
        }
    }

    /// Estimated duration in minutes from a health record (`polling_minutes`); abort has none.
    #[must_use]
    pub fn estimated_minutes(&self, health: &DriveHealth) -> Reading<u64> {
        match self.kind {
            SelfTestKind::Short => health.self_tests.short_minutes.clone(),
            SelfTestKind::Extended => health.self_tests.extended_minutes.clone(),
            SelfTestKind::Abort | SelfTestKind::Other => {
                Reading::Unavailable(Missing::not_present("an abort has no duration"))
            }
        }
    }
}

/// `smartctl` argv for polling self-test progress and history (capabilities + self-test log; no scan started).
#[must_use]
pub fn progress_argv(dev: &str) -> Vec<String> {
    ["smartctl", "--json", "-c", "-l", "selftest", "-n", "standby", &format!("/dev/{dev}")]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

impl SelfTestInfo {
    /// Percent still to do when a test is running, `None` otherwise (or when the state is unknown).
    #[must_use]
    pub fn remaining_percent(&self) -> Option<u8> {
        match self.state.value() {
            Some(SelfTestState::InProgress { remaining_percent, .. }) => Some(*remaining_percent),
            _ => None,
        }
    }

    /// Entries of the history whose result is [`SelfTestResult::Failed`].
    #[must_use]
    pub fn failed_entries(&self) -> Vec<&SelfTestEntry> {
        self.history
            .value()
            .map(|h| h.iter().filter(|e| matches!(e.result, SelfTestResult::Failed(_))).collect())
            .unwrap_or_default()
    }
}

/// Parses smartctl JSON that includes the self-test section (`-a`, or `-c -l selftest`, or helper output)
/// into the state, duration estimates and result history.
#[must_use]
pub fn parse_selftest_progress(text: &str) -> Reading<SelfTestInfo> {
    let v: serde_json::Value = match serde_json::from_str(text.trim()) {
        Ok(v) => v,
        Err(e) => return Reading::Unavailable(Missing::error(format!("smartctl: output is not valid JSON ({e})"))),
    };
    if !v.is_object() {
        return Reading::Unavailable(Missing::error("smartctl: JSON output is not an object"));
    }
    let nvme = v.get("nvme_self_test_log").is_some()
        || v.pointer("/device/protocol")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|p| p.eq_ignore_ascii_case("nvme"));
    let mut warnings = Vec::new();
    let info = parse_self_test_info(&v, nvme, &mut warnings);
    if info.state.is_unavailable() && info.history.is_unavailable() {
        // Nothing about self-tests in the output: explain why when smartctl said so.
        let msgs: Vec<super::smartctl::SmartctlMessage> = v
            .pointer("/smartctl/messages")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        Some(super::smartctl::SmartctlMessage {
                            text: crate::util::clean_text(m.get("string")?.as_str()?),
                            severity: String::new(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Reading::Unavailable(
            super::smartctl::failure_from_messages(&msgs, None)
                .unwrap_or_else(|| Missing::unsupported("the drive reports no self-test information")),
        );
    }
    Reading::Value(info)
}

/// Polls progress through the runner (unprivileged). `Unavailable(PermissionDenied)` means the app should
/// run [`HelperInvocation::smart_read`] and pass its output to [`parse_selftest_progress`].
#[must_use]
pub fn poll_selftest(
    runner: &dyn CommandRunner,
    root: &SysRoot,
    dev: &str,
    cancel: &CancelToken,
) -> Reading<SelfTestInfo> {
    if !valid_device_name(dev) {
        return Reading::Unavailable(Missing::error(format!("{dev:?} is not a valid block device name")));
    }
    if !root.is_dir(format!("/sys/block/{dev}")) {
        return Reading::Unavailable(Missing::not_present(format!("/sys/block/{dev}")));
    }
    let argv = progress_argv(dev);
    let spec = CommandSpec::new(argv[0].clone(), argv[1..].to_vec())
        .timeout(Duration::from_secs(20))
        .with_cancel(cancel.clone());
    match runner.run(&spec) {
        Err(m) => Reading::Unavailable(m),
        Ok(o) if o.timed_out || o.cancelled => {
            Reading::Unavailable(Missing::error("self-test poll timed out or was cancelled"))
        }
        Ok(o) => parse_selftest_progress(&o.stdout_lossy()),
    }
}

/// Which protocol decides the layout; exposed for UI code that wants to label a drive's test capabilities.
#[must_use]
pub fn supports_self_test(protocol: DriveProtocol) -> Reading<bool> {
    match protocol {
        DriveProtocol::Ata | DriveProtocol::Nvme => Reading::Value(true),
        DriveProtocol::Scsi => Reading::Unavailable(Missing::with_detail(
            Unavailable::Unsupported,
            "SCSI self-test (SEND DIAGNOSTIC) is not driven by hypsicare",
        )),
        DriveProtocol::Unknown => Reading::Unavailable(Missing::unsupported("unknown protocol")),
    }
}
