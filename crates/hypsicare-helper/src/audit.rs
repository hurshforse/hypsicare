//! Audit logging of accepted invocations: verb, validated arguments and the invoking uid (`PKEXEC_UID`),
//! to syslog (`/dev/log`, facility authpriv) or, if that is unavailable, to stderr.

use std::ffi::OsStr;
use std::os::unix::net::UnixDatagram;

use crate::args::Request;
use crate::plan::ValidatedRequest;

/// Where audit lines go.
pub trait AuditSink {
    /// Records one line. Must never fail the request.
    fn record(&self, line: &str);
}

/// Syslog via the `/dev/log` datagram socket (no libc, no `unsafe`), falling back to stderr.
#[derive(Debug, Default, Clone, Copy)]
pub struct SyslogAudit;

/// `LOG_AUTHPRIV (10 << 3) | LOG_NOTICE (5)`.
const SYSLOG_PRI: u8 = 85;

impl SyslogAudit {
    fn send(line: &str) -> std::io::Result<()> {
        let sock = UnixDatagram::unbound()?;
        sock.connect("/dev/log")?;
        let msg = format!("<{SYSLOG_PRI}>hypsicare-helper[{}]: {line}", std::process::id());
        sock.send(msg.as_bytes()).map(|_| ())
    }
}

impl AuditSink for SyslogAudit {
    fn record(&self, line: &str) {
        if Self::send(line).is_err() {
            eprintln!("hypsicare-helper: audit: {line}");
        }
    }
}

/// Writes audit lines to stderr only.
#[derive(Debug, Default, Clone, Copy)]
pub struct StderrAudit;

impl AuditSink for StderrAudit {
    fn record(&self, line: &str) {
        eprintln!("hypsicare-helper: audit: {line}");
    }
}

/// The invoking user from `PKEXEC_UID`: 1 to 10 ASCII digits, otherwise `"unknown"`. Informational only; never used for decisions.
#[must_use]
pub fn invoking_uid(value: Option<&OsStr>) -> String {
    match value.and_then(OsStr::to_str) {
        Some(s) if (1..=10).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) => s.to_string(),
        _ => "unknown".to_string(),
    }
}

/// The audit line for an accepted request. Contains only constants and validated tokens.
#[must_use]
pub fn audit_line(uid: &str, v: &ValidatedRequest) -> String {
    let detail = match v.request() {
        Request::SmartRead { dev } | Request::NvmeLog { dev } => format!(" dev={}", dev.as_str()),
        Request::SmartSelftest { dev, kind } => format!(" dev={} kind={}", dev.as_str(), kind.as_str()),
        Request::DmiRead => String::new(),
    };
    format!("pkexec_uid={uid} verb={}{detail}", v.request().verb().as_str())
}
