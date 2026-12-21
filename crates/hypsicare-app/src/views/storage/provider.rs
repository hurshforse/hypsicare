//! Data access of the Storage view: the provider trait, the real implementation and the shared data types.
//!
//! The view never reads `/sys` or runs a tool itself. It starts a job that calls a [`StorageProvider`]
//! method. The real provider reads sysfs, `/proc/self/mountinfo` and `statvfs` through
//! [`hypsicare_health::storage`], drive health through [`hypsicare_health::smart`] (unprivileged first),
//! kernel events through the journal, and runs the privileged helper only for an action the user confirmed.
//! The demo provider (`demo.rs`) returns synthetic, clearly labelled data and never runs anything.

use hypsicare_core::{
    CancelToken, CommandOutput, CommandRunner, CommandSpec, Event, Finding, Missing, Reading, RealCommandRunner,
    Severity, SysRoot, Timestamp,
};
use hypsicare_health::events::{DeviceEventIdentity, MatchReason};
use hypsicare_health::smart::access::{PKEXEC, ToolAttempt, is_helper_program};
use hypsicare_health::smart::{
    DriveHealth, FindingContext, HealthReader, HealthReport, HelperInvocation, SelfTestInfo, SelfTestRequest,
    assess_drive, parse_helper_output, poll_selftest,
};
use hypsicare_health::storage::{FsUsageProvider, StatvfsProvider, StorageMap, scan_storage};
use hypsicare_sysmgmt::events::{BootSelector, EventQuery, JournalReader, KmsgReader, UnifiedEvents};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the kernel events are reused between two device reads.
const EVENT_CACHE: Duration = Duration::from_secs(60);

/// Most kernel events considered when looking for the ones that concern a drive.
const EVENT_LIMIT: usize = 5000;

/// How long the privileged helper may take, including the time the user needs to type a password.
const HELPER_TIMEOUT: Duration = Duration::from_secs(180);

/// Exit status of `pkexec` when the user dismissed the dialog or is not authorized.
const PKEXEC_NOT_AUTHORIZED: i32 = 127;

/// Exit status of `pkexec` when the authentication dialog was dismissed.
const PKEXEC_DISMISSED: i32 = 126;

/// One storage scan.
#[derive(Debug, Clone)]
pub(crate) struct Scan {
    /// Devices, filesystems, mounts and the warnings the scan produced.
    pub(crate) map: StorageMap,
    /// When the scan was taken (unix ms).
    pub(crate) taken_ms: i64,
}

/// A kernel event judged relevant to one drive, with the reason.
#[derive(Debug, Clone)]
pub(crate) struct RelatedEvent {
    /// The event as the log delivered it (untrusted text).
    pub(crate) event: Event,
    /// Why it was linked to the drive.
    pub(crate) reason: MatchReason,
}

/// Everything the detail panels show about one physical device.
#[derive(Debug, Clone)]
pub(crate) struct DeviceDetail {
    /// Whole-disk kernel name (`sda`, `nvme0n1`).
    pub(crate) device: String,
    /// The health read, the unlock invocation when it needs permission, the hwmon fallback, the attempts.
    pub(crate) report: HealthReport,
    /// Evidence-framed findings derived from the health.
    pub(crate) findings: Vec<Finding>,
    /// Kernel events that concern the drive, newest first, or why they are unknown.
    pub(crate) events: Reading<Vec<RelatedEvent>>,
    /// When the read was taken (unix ms).
    pub(crate) taken_ms: i64,
}

impl DeviceDetail {
    /// The drive health when the read produced one.
    pub(crate) fn health(&self) -> Option<&DriveHealth> {
        self.report.health.value()
    }
}

/// Where the Storage view gets its data and how it runs the actions the user confirmed. Methods block and
/// are only called from job threads.
pub(crate) trait StorageProvider: Send + Sync {
    /// `true` for synthetic data (the view says so).
    fn synthetic(&self) -> bool;

    /// Seconds between two self-test progress polls.
    fn poll_secs(&self) -> f64 {
        10.0
    }

    /// Scans devices, partitions, filesystems and mounts.
    ///
    /// # Errors
    /// The scan could not be done at all (a missing piece is a warning inside the map, not an error).
    fn scan(&self, cancel: &CancelToken) -> Result<Scan, Missing>;

    /// Reads the health, findings and related kernel events of the whole disk `device`.
    ///
    /// # Errors
    /// The read could not be attempted (a drive that cannot be read is a state inside the detail).
    fn read_device(&self, device: &str, cancel: &CancelToken) -> Result<DeviceDetail, Missing>;

    /// Runs `invocation` (the exact argv the user confirmed) and returns the detail built from its answer.
    ///
    /// # Errors
    /// The helper was refused, dismissed, not installed or answered with an error.
    fn unlock(
        &self,
        device: &str,
        invocation: &HelperInvocation,
        cancel: &CancelToken,
    ) -> Result<DeviceDetail, Missing>;

    /// Runs `argv` (the exact argv the user confirmed for `request`) and returns the helper's message.
    ///
    /// # Errors
    /// The helper was refused, dismissed, not installed or answered with an error.
    fn start_selftest(
        &self,
        request: &SelfTestRequest,
        argv: &[String],
        cancel: &CancelToken,
    ) -> Result<String, Missing>;

    /// Polls the self-test progress and history without privileges.
    fn poll_selftest(&self, device: &str, cancel: &CancelToken) -> Reading<SelfTestInfo>;
}

/// What the helper printed, after the envelope was taken off.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HelperAnswer {
    /// The `data` member (or the whole document when the helper printed a bare tool JSON).
    pub(crate) data: Option<serde_json::Value>,
    /// Why the helper said no, when it did.
    pub(crate) error: Option<Missing>,
}

/// Takes the envelope off the helper's output: `{ok, verb, data?, error{code,message}, tool, ...}`.
/// A document without `ok` is taken as the bare tool JSON. `data` may accompany `ok: false` (a drive whose
/// SMART status failed still produces data), so both members are kept.
pub(crate) fn unwrap_envelope(stdout: &str) -> Result<HelperAnswer, Missing> {
    let text = stdout.trim();
    if text.is_empty() {
        return Err(Missing::error("the helper printed nothing"));
    }
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| Missing::error(format!("the helper's output is not valid JSON ({e})")))?;
    let Some(obj) = v.as_object() else {
        return Err(Missing::error("the helper's output is not a JSON object"));
    };
    let Some(ok) = obj.get("ok").and_then(serde_json::Value::as_bool) else {
        return Ok(HelperAnswer { data: Some(v), error: None });
    };
    let data = obj.get("data").filter(|d| !d.is_null()).cloned();
    if ok {
        return Ok(HelperAnswer { data, error: None });
    }
    let code = v.pointer("/error/code").and_then(serde_json::Value::as_str).unwrap_or("error");
    let message = v.pointer("/error/message").and_then(serde_json::Value::as_str).unwrap_or("the helper refused");
    let tool = obj.get("tool").and_then(serde_json::Value::as_str).unwrap_or("tool");
    let lower = code.to_ascii_lowercase();
    let missing = if lower.contains("permission") || lower.contains("denied") || lower.contains("auth") {
        Missing::permission_denied(message)
    } else if lower.contains("not_installed") || lower.contains("tool_absent") || lower.contains("missing_tool") {
        Missing::service_absent(format!("{tool}: {message}"))
    } else {
        Missing::error(format!("{code}: {message}"))
    };
    Ok(HelperAnswer { data, error: Some(missing) })
}

/// Maps the end of a `pkexec` run to a `Missing` when it did not produce output the helper owns.
pub(crate) fn pkexec_failure(o: &CommandOutput) -> Option<Missing> {
    if o.timed_out {
        return Some(Missing::error("timed out waiting for the helper (was the password prompt left open?)"));
    }
    if o.cancelled {
        return Some(Missing::error("cancelled"));
    }
    let empty = o.stdout.iter().all(u8::is_ascii_whitespace);
    match o.exit.code {
        Some(PKEXEC_DISMISSED) if empty => Some(Missing::permission_denied(
            "the authorization dialog was dismissed (pkexec exit 126); nothing was run",
        )),
        Some(PKEXEC_NOT_AUTHORIZED) if empty => Some(Missing::permission_denied(
            "authorization failed or is not permitted (pkexec exit 127); nothing was run",
        )),
        _ => None,
    }
}

/// `true` when `argv` is a `pkexec <hypsicare helper> ...` invocation. Nothing else is ever run with privileges.
pub(crate) fn is_helper_argv(argv: &[String]) -> bool {
    argv.len() >= 3
        && argv[0] == PKEXEC
        && is_helper_program(&argv[1])
        && argv.iter().all(|a| !a.contains('\0') && !a.starts_with("--"))
}

/// Builds a detail from a health report: findings and the events that concern the drive.
pub(crate) fn detail_from(
    device: &str,
    report: HealthReport,
    events: Reading<Vec<Event>>,
    identity: &Reading<DeviceEventIdentity>,
    taken_ms: i64,
) -> DeviceDetail {
    let hwmon = report.hwmon.value();
    let findings = match report.health.value() {
        Some(h) => assess_drive(h, &FindingContext { previous: None, hwmon }),
        None => Vec::new(),
    };
    let related = match (&events, identity) {
        (Reading::Unavailable(m), _) => Reading::Unavailable(m.clone()),
        (_, Reading::Unavailable(m)) => Reading::Unavailable(m.clone()),
        (Reading::Value(list), Reading::Value(id)) => {
            let mut out: Vec<RelatedEvent> = id
                .select(list)
                .into_iter()
                .filter_map(|m| list.get(m.index).map(|e| RelatedEvent { event: e.clone(), reason: m.reason }))
                .collect();
            out.sort_by_key(|e| std::cmp::Reverse(e.event.ts.wall_ms));
            Reading::Value(out)
        }
    };
    DeviceDetail { device: device.to_string(), report, findings, events: related, taken_ms }
}

/// The real system.
pub(crate) struct LiveStorage {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    usage: Arc<dyn FsUsageProvider>,
    events: Mutex<Option<(Instant, Reading<Vec<Event>>)>>,
}

impl LiveStorage {
    /// The real machine.
    pub(crate) fn new() -> Self {
        Self::with(SysRoot::real(), Arc::new(RealCommandRunner::new()), Arc::new(StatvfsProvider))
    }

    /// A provider over an arbitrary root, command runner and usage source (tests use fixtures and fakes).
    pub(crate) fn with(root: SysRoot, runner: Arc<dyn CommandRunner>, usage: Arc<dyn FsUsageProvider>) -> Self {
        Self { root, runner, usage, events: Mutex::new(None) }
    }

    fn kernel_events(&self, cancel: &CancelToken) -> Reading<Vec<Event>> {
        if let Some((at, r)) = self.events.lock().as_ref()
            && at.elapsed() < EVENT_CACHE
        {
            return r.clone();
        }
        let unified = UnifiedEvents::new()
            .with_source(Box::new(JournalReader::new(Arc::clone(&self.runner))))
            .add_fallback(Box::new(KmsgReader::new(&self.root)));
        let query = EventQuery {
            boot: BootSelector::Current,
            min_severity: Some(Severity::Warning),
            kernel_only: true,
            limit: EVENT_LIMIT,
            ..EventQuery::default()
        };
        let result = unified.read(&query, cancel);
        let reading = if result.events.is_empty() {
            let reasons: Vec<&Missing> = result.sources.iter().filter_map(|s| s.unavailable.as_ref()).collect();
            let tried = result.sources.iter().filter(|s| !s.skipped_as_fallback).count();
            if !reasons.is_empty() && reasons.len() >= tried {
                Reading::Unavailable(reasons[0].clone())
            } else {
                Reading::Value(Vec::new())
            }
        } else {
            Reading::Value(result.events)
        };
        if !cancel.is_cancelled() {
            *self.events.lock() = Some((Instant::now(), reading.clone()));
        }
        reading
    }

    fn run_helper(&self, argv: &[String], cancel: &CancelToken) -> Result<CommandOutput, Missing> {
        if !is_helper_argv(argv) {
            return Err(Missing::error("refusing to run a command that is not a hypsicare-helper invocation"));
        }
        let spec =
            CommandSpec::new(argv[0].clone(), argv[1..].to_vec()).timeout(HELPER_TIMEOUT).with_cancel(cancel.clone());
        self.runner.run(&spec)
    }
}

impl StorageProvider for LiveStorage {
    fn synthetic(&self) -> bool {
        false
    }

    fn scan(&self, cancel: &CancelToken) -> Result<Scan, Missing> {
        let map = scan_storage(&self.root, &*self.usage);
        if cancel.is_cancelled() {
            return Err(Missing::error("cancelled"));
        }
        Ok(Scan { map, taken_ms: Timestamp::now().wall_ms })
    }

    fn read_device(&self, device: &str, cancel: &CancelToken) -> Result<DeviceDetail, Missing> {
        let report = HealthReader::new(&self.root, &*self.runner).read(device, cancel);
        if cancel.is_cancelled() {
            return Err(Missing::error("cancelled"));
        }
        let identity = DeviceEventIdentity::from_sysfs(&self.root, device);
        let events = self.kernel_events(cancel);
        Ok(detail_from(device, report, events, &identity, Timestamp::now().wall_ms))
    }

    fn unlock(
        &self,
        device: &str,
        invocation: &HelperInvocation,
        cancel: &CancelToken,
    ) -> Result<DeviceDetail, Missing> {
        let out = self.run_helper(&invocation.argv, cancel)?;
        if let Some(m) = pkexec_failure(&out) {
            return Err(m);
        }
        let answer = unwrap_envelope(&out.stdout_lossy())?;
        let health = match &answer.data {
            Some(d) => parse_helper_output(device, &d.to_string()),
            None => Reading::Unavailable(Missing::error("the helper returned no drive data")),
        };
        if health.is_unavailable()
            && let Some(e) = answer.error
        {
            return Err(e);
        }
        let temperature_c = health.value().map_or_else(
            || Reading::Unavailable(Missing::not_present("no health data")),
            |h: &DriveHealth| h.temperature_c.clone(),
        );
        let report = HealthReport {
            device: device.to_string(),
            health,
            unlock: None,
            hwmon: Reading::Unavailable(Missing::not_present("not re-read after the unlock")),
            temperature_c,
            attempts: vec![ToolAttempt { argv: invocation.argv.clone(), outcome: format!("exit {:?}", out.exit.code) }],
        };
        let identity = DeviceEventIdentity::from_sysfs(&self.root, device);
        let events = self.kernel_events(cancel);
        Ok(detail_from(device, report, events, &identity, Timestamp::now().wall_ms))
    }

    fn start_selftest(
        &self,
        request: &SelfTestRequest,
        argv: &[String],
        cancel: &CancelToken,
    ) -> Result<String, Missing> {
        request.validate_against(&self.root).map_err(|e| Missing::error(e.to_string()))?;
        if argv != request.helper_invocation().argv.as_slice() {
            return Err(Missing::error("the command to run is not the one that was confirmed; nothing was run"));
        }
        let out = self.run_helper(argv, cancel)?;
        if let Some(m) = pkexec_failure(&out) {
            return Err(m);
        }
        let answer = unwrap_envelope(&out.stdout_lossy())?;
        if let Some(e) = answer.error {
            return Err(e);
        }
        let message =
            answer.data.as_ref().and_then(|d| d.pointer("/message").and_then(serde_json::Value::as_str)).map_or_else(
                || "The helper accepted the request.".to_string(),
                |m| crate::widgets::sanitize_inline(m, 200),
            );
        Ok(message)
    }

    fn poll_selftest(&self, device: &str, cancel: &CancelToken) -> Reading<SelfTestInfo> {
        poll_selftest(&*self.runner, &self.root, device, cancel)
    }
}
