//! The audit trail: one JSON line per tool call in `<state>/mcp-audit.jsonl`.
//!
//! A line records *what was asked and what was disclosed* without recording the disclosed data or the
//! values of the arguments: time, transport, client name/version (from `initialize`, sanitised and
//! redacted), tool, an argument **summary** (names and shapes, never values), the grant ids used, rows
//! returned, bytes returned, redaction count and outcome. It also names *what was disclosed*: the session and
//! the effective time range that were read, and the grants that made them readable. Refusals are logged too,
//! and so are the HTTP-layer refusals (`403` host/origin, `401`, `429`, `413`), in aggregate: one line with
//! counts per status at most every [`HTTP_REFUSAL_FLUSH_MS`] (a client that is refused cannot fill the log).
//!
//! The log is size-rotated (`mcp-audit.jsonl` -> `.1` -> `.2` -> `.3`, oldest dropped). Appending and rotating
//! hold an exclusive `flock` on `mcp-audit.jsonl.lock`, so two server processes (stdio and HTTP, or two
//! clients) cannot rotate at the same time and drop a generation. The file is created
//! with mode 0600. If a line cannot be written the call is **refused** (fail closed): the server never
//! discloses data it could not record.
//!
//! The GUI reads it with [`AuditLog::read_recent`].

use hypsicare_core::Redactor;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The log rotates when it reaches this size.
pub const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Rotated files kept besides the live one.
pub const KEEP_ROTATED: usize = 3;
/// HTTP refusals are written as one aggregate line at most this often.
pub const HTTP_REFUSAL_FLUSH_MS: i64 = 30_000;
/// Longest line the reader accepts (longer ones are skipped).
const MAX_LINE: usize = 64 * 1024;

/// How a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Data was returned.
    Ok,
    /// Sharing is off, the scope does not allow it, or the arguments or cursor were refused.
    Refused,
    /// The call failed (store error, timeout, internal error).
    Error,
    /// The client cancelled it.
    Cancelled,
}

/// One audit line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// When (unix ms).
    pub time_ms: i64,
    /// `"stdio"` or `"http"`.
    pub transport: String,
    /// Client name from `initialize` (sanitised), if any.
    pub client_name: Option<String>,
    /// Client version from `initialize` (sanitised), if any.
    pub client_version: Option<String>,
    /// Tool name (an unknown tool name is logged as `"<unknown>"`).
    pub tool: String,
    /// Names and shapes of the arguments, never their values.
    pub args: Value,
    /// Ids of the grants that authorised the call: the ones that make the data it read readable (every active
    /// grant for a call that read no particular session).
    pub grants: Vec<String>,
    /// The session whose data the call read, when it read one (its id: what was disclosed).
    #[serde(default)]
    pub session: Option<String>,
    /// The time range that was actually read (`{start_ms, end_ms}` after clamping to the grant), if any.
    #[serde(default)]
    pub time_range: Option<Value>,
    /// Rows returned (items in the main list; 1 for single-object results).
    pub rows: u64,
    /// Size of the structured result in bytes.
    pub bytes: u64,
    /// Redactions applied to the result.
    pub redactions: u64,
    /// The grants in force had redaction off, so identifying details were not replaced.
    #[serde(default)]
    pub unredacted: bool,
    /// How it ended.
    pub outcome: Outcome,
    /// A short fixed reason for a refusal or error (never data).
    pub reason: Option<String>,
    /// How long the call took.
    pub duration_ms: u64,
}

/// Summarises arguments as names and shapes: `{"limit":"number","text":"string(12)"}`.
#[must_use]
pub fn summarize_args(args: &Value) -> Value {
    fn shape(v: &Value) -> Value {
        match v {
            Value::Null => Value::String("null".into()),
            Value::Bool(_) => Value::String("bool".into()),
            Value::Number(_) => Value::String("number".into()),
            Value::String(s) => Value::String(format!("string({})", s.chars().count())),
            Value::Array(a) => Value::String(format!("array({})", a.len())),
            Value::Object(o) => Value::Object(o.iter().take(32).map(|(k, v)| (clean_key(k), shape(v))).collect()),
        }
    }
    match args {
        Value::Object(_) => shape(args),
        other => shape(other),
    }
}

/// Keys come from the client: keep them short and printable.
fn clean_key(k: &str) -> String {
    k.chars().filter(|c| !c.is_control()).take(48).collect()
}

/// Makes client-supplied identification safe to store: printable, short, redacted.
#[must_use]
pub fn sanitize_client_field(s: &str) -> String {
    let clean: String = s.chars().filter(|c| !c.is_control()).take(64).collect();
    Redactor::new().redact(&clean).into_owned()
}

/// The audit log.
#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl AuditLog {
    /// A log at `path`, rotating at [`DEFAULT_MAX_BYTES`].
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), max_bytes: DEFAULT_MAX_BYTES, lock: Mutex::new(()) }
    }

    /// Sets the rotation size.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes.max(1024);
        self
    }

    /// The live file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn rotated(&self, n: usize) -> PathBuf {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// Appends one line.
    ///
    /// # Errors
    /// The I/O error; the caller must then refuse the call.
    pub fn append(&self, entry: &AuditEntry) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(entry).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let _g = self.lock.lock();
        if let Some(dir) = self.path.parent() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        // Cross-process: the in-process mutex cannot stop a second server process from rotating at the same time.
        let _file_lock = self.lock_file()?;
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            self.rotate();
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&self.path)?;
        f.write_all(&line)?;
        Ok(())
    }

    /// Holds an exclusive advisory lock on `<log>.lock` until dropped.
    fn lock_file(&self) -> std::io::Result<std::fs::File> {
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".lock");
        let f = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(PathBuf::from(name))?;
        rustix::fs::flock(&f, rustix::fs::FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
        Ok(f)
    }

    fn rotate(&self) {
        let _ = std::fs::remove_file(self.rotated(KEEP_ROTATED));
        for n in (1..KEEP_ROTATED).rev() {
            let _ = std::fs::rename(self.rotated(n), self.rotated(n + 1));
        }
        let _ = std::fs::rename(&self.path, self.rotated(1));
    }

    /// The most recent `limit` entries, newest first, across the live and rotated files. Malformed or
    /// over-long lines are skipped.
    #[must_use]
    pub fn read_recent(&self, limit: usize) -> Vec<AuditEntry> {
        let mut out: Vec<AuditEntry> = Vec::new();
        let mut files = vec![self.path.clone()];
        files.extend((1..=KEEP_ROTATED).map(|n| self.rotated(n)));
        for file in files {
            if out.len() >= limit {
                break;
            }
            let Ok(f) = std::fs::File::open(&file) else { continue };
            let mut entries: Vec<AuditEntry> = std::io::BufReader::new(f)
                .lines()
                .map_while(Result::ok)
                .filter(|l| l.len() <= MAX_LINE)
                .filter_map(|l| serde_json::from_str::<AuditEntry>(&l).ok())
                .collect();
            entries.reverse();
            out.extend(entries);
        }
        out.truncate(limit);
        out
    }
}
