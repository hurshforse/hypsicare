//! `hypsicare-helper`: the tiny privileged helper, the only code in the suite that ever runs as root
//! (through `pkexec`, with the polkit policy shipped in `data/org.hypsicare.helper.policy`).
//!
//! Every argument is attacker-controlled. The design:
//!
//! * [`args::parse_args`] turns raw `argv` into a typed [`args::Invocation`] (strict grammar, caps on count and length).
//! * [`plan::validate_request`] checks devices against `/sys` and `/dev` through the injectable
//!   [`probe::DeviceProbe`]; [`plan::plan_command`] builds a [`plan::CommandPlan`] (absolute program from a fixed
//!   directory list, explicit argv, fixed environment). No shell, no `PATH`, no paths accepted from the caller.
//! * [`exec::Executor`] runs the plan with a timeout and an output cap; [`exec::ProcessExecutor`] is the real one.
//! * [`output::Envelope`] is the single JSON document printed on stdout; diagnostics go to stderr.
//!
//! [`run`] wires these together behind a [`Runtime`] whose every external effect is injectable, so the whole
//! flow is tested without root.
//!
//! # Protocol for callers (GUI, `hypsicare-health`)
//!
//! * Invoke through pkexec with the *per-class* executable, never the bare name, because polkit selects the
//!   action from the exact path: `pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda`
//!   (see [`args::Class::exe_name`] and [`args::Class::LIBEXEC_DIR`]; `drive-read`: `smart-read`, `nvme-log`;
//!   `drive-selftest`: `smart-selftest`; `dmi-read`: `dmi-read`). `--version` and
//!   `capabilities` work for every name and without root.
//! * stdout is exactly one JSON line, the [`output::Envelope`]: `{ok, verb, data?, error?{code,message,usage?},
//!   tool, exit_status, helper_version}`. `data` is the tool's JSON document (`smart-read`, `smart-selftest`,
//!   `nvme-log`), the `dmidecode -t memory` text as a string (`dmi-read`);
//!   it may accompany `ok: false`. Callers parse `data`, not stdout as raw tool output.
//! * `smart-selftest ... extended` runs `smartctl -t long`. For `smart-selftest`, smartctl status bits 0-2 mean
//!   the action did not happen (`ok: false`); for `smart-read`, only bits 0-1 do.
//! * Exit codes are distinct per failure class and equal the JSON `error.code`: 0 ok, 1 `tool_failed`, 2 `usage`,
//!   3 `invalid_device_name`, 4 `not_privileged`, 5 `device_rejected`, 6 `tool_missing`,
//!   7 `timeout`, 8 `output_too_large`, 9 `verb_not_allowed`, 10 `spawn_failed`, 11 `internal`,
//!   12 `bad_tool_output`.
//!
//! The helper never writes files and never reads stdin. Authorisation is polkit's job (the policy names each
//! action); asking the user is the GUI's job. This crate accepts every *validated* request. There is deliberately no verb that controls services or
//! units: the helper only reads drive and firmware data and starts or aborts drive self-tests.

#![forbid(unsafe_code)]

pub mod args;
pub mod audit;
pub mod error;
pub mod exec;
pub mod harden;
pub mod names;
pub mod output;
pub mod plan;
pub mod probe;

use serde_json::json;

use crate::args::{Allowed, Invocation, USAGE, Verb, parse_args};
use crate::audit::{AuditSink, audit_line};
use crate::error::{HelperError, escape_for_log};
use crate::exec::Executor;
use crate::output::{Envelope, conclude};
use crate::plan::{TOOL_DIRS, Tool, ToolLocator, plan_command, validate_request};
use crate::probe::DeviceProbe;

/// Everything the helper touches, injectable.
pub struct Runtime<'a> {
    /// Effective uid of the process (0 required for privileged verbs).
    pub euid: u32,
    /// What this installation may do (from the executable name).
    pub allowed: Allowed,
    /// The invoking user (`PKEXEC_UID`, sanitised), for the audit line only.
    pub invoking_uid: String,
    /// Device verification backend.
    pub probe: &'a dyn DeviceProbe,
    /// Tool lookup.
    pub tools: &'a dyn ToolLocator,
    /// Child execution.
    pub exec: &'a dyn Executor,
    /// Audit log.
    pub audit: &'a dyn AuditSink,
}

/// Result of one invocation: what to print and how to exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The single JSON document for stdout (no trailing newline).
    pub json: String,
    /// Process exit code (all distinct per failure class, mirroring the JSON `error.code`): 0 success, 1
    /// `tool_failed`, 2 `usage`, 3 `invalid_device_name`, 4 `not_privileged`, 5
    /// `device_rejected`, 6 `tool_missing`, 7 `timeout`, 8 `output_too_large`, 9 `verb_not_allowed`, 10
    /// `spawn_failed`, 11 `internal`, 12 `bad_tool_output`.
    pub exit_code: u8,
    /// One-line diagnostic for stderr on failure.
    pub diagnostic: Option<String>,
}

fn failed(verb: Option<&str>, err: &HelperError, usage: bool) -> Outcome {
    let env = Envelope::failure(verb, err, usage.then_some(USAGE));
    Outcome {
        json: env.to_json(),
        exit_code: err.exit_code(),
        diagnostic: Some(format!("error: {} ({})", err, err.code())),
    }
}

fn allowed_name(a: Allowed) -> &'static str {
    match a {
        Allowed::All => "all",
        Allowed::Nothing => "none",
        Allowed::Only(c) => args::Class::EXE_NAMES.iter().find(|(_, k)| *k == c).map_or("none", |(n, _)| n),
    }
}

fn capabilities(rt: &Runtime<'_>) -> Envelope {
    let tool_json = |t: Tool| {
        let path = rt.tools.locate(t);
        json!({"tool": t.binary_name(), "found": path.is_some(), "path": path.map(|p| p.display().to_string())})
    };
    let verbs: serde_json::Map<String, serde_json::Value> = Verb::ALL
        .iter()
        .map(|v| {
            let tool = match v {
                Verb::SmartRead | Verb::SmartSelftest => Tool::Smartctl,
                Verb::NvmeLog => Tool::Nvme,
                Verb::DmiRead => Tool::Dmidecode,
            };
            let found = rt.tools.locate(tool).is_some();
            let permitted = rt.allowed.permits(v.class());
            let reason = if !permitted {
                Some("not permitted for this installation")
            } else if !found {
                Some("tool not found")
            } else {
                None
            };
            (
                v.as_str().to_string(),
                json!({"usable": found && permitted, "tool": tool.binary_name(), "tool_found": found, "permitted": permitted, "reason": reason}),
            )
        })
        .collect();
    let tools: serde_json::Map<String, serde_json::Value> =
        Tool::ALL.iter().map(|t| (t.binary_name().to_string(), tool_json(*t))).collect();
    Envelope::success(
        "capabilities",
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "root": rt.euid == 0,
            "installation": allowed_name(rt.allowed),
            "tool_dirs": TOOL_DIRS,
            "tools": tools,
            "verbs": verbs,
        }),
    )
}

/// The audit line for a refused request: constants, the stable error code and an escaped, bounded copy of the
/// raw arguments (they are untrusted, hence [`escape_for_log`]).
fn rejection_line(rt: &Runtime<'_>, raw: &[std::ffi::OsString], verb: Option<&str>, err: &HelperError) -> String {
    let shown: Vec<String> =
        raw.iter().take(8).map(|a| format!("\"{}\"", escape_for_log(&a.to_string_lossy()))).collect();
    let more = if raw.len() > 8 { ",..." } else { "" };
    format!(
        "pkexec_uid={} REJECTED code={} verb={} euid={} args=[{}{more}]",
        rt.invoking_uid,
        err.code(),
        verb.unwrap_or("none"),
        rt.euid,
        shown.join(",")
    )
}

/// Records the refusal in the audit log and builds the failure outcome.
fn refuse(rt: &Runtime<'_>, raw: &[std::ffi::OsString], verb: Option<&str>, err: &HelperError, usage: bool) -> Outcome {
    rt.audit.record(&rejection_line(rt, raw, verb, err));
    failed(verb, err, usage)
}

/// Runs one invocation (`args` are the arguments after the program name).
///
/// Order: parse (pure) -> class restriction -> root check -> device verification -> plan -> audit -> device
/// re-verification -> execute.
/// Usage and name errors are reported even without root; nothing on disk is touched before the root check.
///
/// Audit: every invocation other than the read-only `--version` and `capabilities` is recorded: accepted
/// requests (validated tokens only) before the tool starts, refused ones (usage, names, class, privilege,
/// device, tool lookup, re-check) with their error code and an escaped copy of the raw arguments.
pub fn run<I, S>(rt: &Runtime<'_>, args: I) -> Outcome
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let raw: Vec<std::ffi::OsString> = args.into_iter().map(|a| a.as_ref().to_os_string()).collect();
    let request = match parse_args(raw.iter()) {
        Ok(Invocation::Version) => {
            let env = Envelope::success(
                "--version",
                json!({"name": "hypsicare-helper", "version": env!("CARGO_PKG_VERSION")}),
            );
            return Outcome { json: env.to_json(), exit_code: 0, diagnostic: None };
        }
        Ok(Invocation::Capabilities) => {
            return Outcome { json: capabilities(rt).to_json(), exit_code: 0, diagnostic: None };
        }
        Ok(Invocation::Run(r)) => r,
        Err(e) => return refuse(rt, &raw, None, &HelperError::Args(e), true),
    };
    let verb = request.verb();
    if !rt.allowed.permits(verb.class()) {
        return refuse(rt, &raw, Some(verb.as_str()), &HelperError::VerbNotAllowed, false);
    }
    if rt.euid != 0 {
        return refuse(rt, &raw, Some(verb.as_str()), &HelperError::NotPrivileged, false);
    }
    let validated = match validate_request(request, rt.probe) {
        Ok(v) => v,
        Err(e) => return refuse(rt, &raw, Some(verb.as_str()), &e, false),
    };
    let plan = match plan_command(&validated, rt.tools) {
        Ok(p) => p,
        Err(e) => return refuse(rt, &raw, Some(verb.as_str()), &e, false),
    };
    rt.audit.record(&audit_line(&rt.invoking_uid, &validated));
    // Second check right before the spawn (see the TOCTOU note in `probe`).
    if let Err(e) = validated.reverify(rt.probe) {
        return refuse(rt, &raw, Some(verb.as_str()), &e, false);
    }
    match rt.exec.run(&plan) {
        Ok(out) => {
            let (env, code) = conclude(verb, &plan, &out);
            let diagnostic = env.error.as_ref().map(|e| format!("error: {} ({})", e.message, e.code));
            Outcome { json: env.to_json(), exit_code: code, diagnostic }
        }
        Err(e) => {
            let mut env = Envelope::failure(Some(verb.as_str()), &e, None);
            env.tool = Some(plan.tool.binary_name().to_string());
            Outcome {
                json: env.to_json(),
                exit_code: e.exit_code(),
                diagnostic: Some(format!("error: {} ({})", e, e.code())),
            }
        }
    }
}

/// Renders an escaped copy of untrusted text for diagnostics (re-exported helper for the binary).
#[must_use]
pub fn escape(s: &str) -> String {
    escape_for_log(s)
}
