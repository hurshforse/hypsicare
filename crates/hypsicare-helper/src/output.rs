//! The single JSON document printed on stdout, and the conversion of a child's result into it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::args::Verb;
use crate::error::HelperError;
use crate::exec::ChildOutput;
use crate::plan::{CommandPlan, OutputKind, Tool};

/// `error` member of the envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Stable machine-readable code (see [`HelperError::code`]).
    pub code: String,
    /// Human-readable message.
    pub message: String,
    /// Usage text, present for usage errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<String>,
}

/// `{ok, verb, data|error, tool, exit_status}` plus `helper_version`. `data` may accompany `ok: false`
/// when the tool printed valid JSON despite failing (for example smartctl reporting a standby drive).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// True if the verb completed and the tool reported success.
    pub ok: bool,
    /// The verb, or `null` if the command line did not name a valid one.
    pub verb: Option<String>,
    /// Result payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    /// Failure description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
    /// Basename of the tool that ran, or `null`.
    pub tool: Option<String>,
    /// The tool's exit code, or `null` if none ran or it was killed by a signal.
    pub exit_status: Option<i32>,
    /// Version of this helper.
    pub helper_version: String,
}

impl Envelope {
    /// A successful envelope with no tool (version, capabilities).
    #[must_use]
    pub fn success(verb: &str, data: Value) -> Self {
        Self {
            ok: true,
            verb: Some(verb.to_string()),
            data: Some(data),
            error: None,
            tool: None,
            exit_status: None,
            helper_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// A failure before or without a child result.
    #[must_use]
    pub fn failure(verb: Option<&str>, err: &HelperError, usage: Option<&str>) -> Self {
        Self {
            ok: false,
            verb: verb.map(str::to_string),
            data: None,
            error: Some(ErrorBody {
                code: err.code().to_string(),
                message: err.to_string(),
                usage: usage.map(str::to_string),
            }),
            tool: None,
            exit_status: None,
            helper_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    /// Compact JSON followed by nothing (the caller adds the newline).
    #[must_use]
    pub fn to_json(&self) -> String {
        // Serialising plain data with string keys cannot fail; the fallback keeps the contract of "always one JSON document".
        serde_json::to_string(self).unwrap_or_else(|_| {
            "{\"ok\":false,\"verb\":null,\"error\":{\"code\":\"internal\",\"message\":\"serialisation failed\"},\"tool\":null,\"exit_status\":null,\"helper_version\":\"\"}".to_string()
        })
    }
}

/// First non-empty stderr line, control characters removed, at most 200 characters.
fn stderr_hint(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    line.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// Did the tool succeed? `smartctl` exits with a bit mask: bit 0 (command line) and bit 1 (device open failed)
/// mean there is no usable answer; the higher bits describe the *drive* (failing attributes, error log entries)
/// and are reported through `exit_status`, not treated as helper failure.
///
/// Bit 2 ("some SMART or other ATA command to the disk failed") is how smartctl reports a refused `-t`/`-X`
/// (test already running, self-tests unsupported, nothing to abort), so for `smart-selftest` it is a failure:
/// the requested action did not happen and must never be shown as done. For `smart-read` it only means that
/// part of the data is missing, which the caller sees in the JSON, so the data is still delivered as success.
fn tool_succeeded(verb: Verb, tool: Tool, status: Option<i32>) -> bool {
    match (tool, status) {
        (Tool::Smartctl, Some(s)) if verb == Verb::SmartSelftest => s & 0b111 == 0,
        (Tool::Smartctl, Some(s)) => s & 0b11 == 0,
        (_, Some(s)) => s == 0,
        (_, None) => false,
    }
}

/// Converts a finished child into the envelope and the process exit code (0 on success, 1 on tool failure).
#[must_use]
pub fn conclude(verb: Verb, plan: &CommandPlan, out: &ChildOutput) -> (Envelope, u8) {
    let name = plan.tool.binary_name();
    let mut env = Envelope::success(verb.as_str(), Value::Null);
    env.data = None;
    env.tool = Some(name.to_string());
    env.exit_status = out.exit_status;

    let parsed: Option<Value> =
        (plan.output == OutputKind::Json).then(|| serde_json::from_slice(&out.stdout).ok()).flatten();

    let failure = if !tool_succeeded(verb, plan.tool, out.exit_status) {
        let how = match (out.exit_status, out.signal) {
            (Some(s), _) => format!("{name} exited with status {s}"),
            (None, Some(sig)) => format!("{name} was killed by signal {sig}"),
            (None, None) => format!("{name} ended abnormally"),
        };
        let hint = stderr_hint(&out.stderr);
        let msg = if hint.is_empty() { how } else { format!("{how}: {hint}") };
        Some(HelperError::ToolFailed(msg))
    } else if plan.output == OutputKind::Json && parsed.is_none() {
        Some(HelperError::BadToolOutput(format!("{name} did not print valid JSON")))
    } else {
        None
    };

    env.data = match plan.output {
        OutputKind::Json => parsed,
        OutputKind::Text => failure.is_none().then(|| Value::String(String::from_utf8_lossy(&out.stdout).into_owned())),
    };
    match failure {
        None => (env, 0),
        Some(err) => {
            env.ok = false;
            let code = err.exit_code();
            env.error = Some(ErrorBody { code: err.code().to_string(), message: err.to_string(), usage: None });
            (env, code)
        }
    }
}
