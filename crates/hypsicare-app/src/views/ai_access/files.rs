//! The files behind AI access: the sharing file, the audit log and the HTTP token, read and written through
//! `hypsicare-mcp`'s own types. The GUI is the only writer of `sharing.json`.
//!
//! [`FileAccess`] works on the real files. [`DemoAccess`] keeps grants in memory and shows synthetic audit
//! lines, so `--demo` never writes a sharing file that refers to demo session ids.

use hypsicare_analyze::Scope;
use hypsicare_core::{Paths, SessionId, TimeRange};
use hypsicare_mcp::audit::{AuditEntry, AuditLog, Outcome};
use hypsicare_mcp::grants::{Grant, GrantStore, Redaction, SharingFile};
use hypsicare_mcp::token::TokenStore;
use parking_lot::Mutex;
use std::path::PathBuf;

/// Audit lines read per refresh.
pub(crate) const AUDIT_LINES: usize = 500;

/// The state of the HTTP bearer token (only its hash is stored; the GUI never makes or shows one).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TokenState {
    /// A token has been issued.
    Issued,
    /// No token has been issued yet.
    NotIssued,
    /// The token file cannot be trusted or read.
    Unreadable(String),
}

/// Where the `hypsicare-mcp` program is.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct McpBinary {
    /// The path (or the bare name when it was not found).
    pub path: String,
    /// `true` when the file exists. A bare name means it was not found next to Hypsicare or in `PATH`.
    pub found: bool,
}

/// Everything one refresh reads.
#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    /// When it was read (unix ms, the data source's clock).
    pub now_ms: i64,
    /// The sharing file, or why it cannot be trusted (then sharing is off).
    pub grants: Result<SharingFile, String>,
    /// The newest audit lines first.
    pub audit: Vec<AuditEntry>,
    /// The token state.
    pub token: TokenState,
    /// The MCP program.
    pub binary: McpBinary,
    /// `HYPSICARE_HOME` when it is the active override (it goes into generated configs).
    pub home: Option<String>,
}

impl Snapshot {
    /// The grants that work now (none when the file cannot be read).
    pub(crate) fn active(&self) -> Vec<&Grant> {
        match &self.grants {
            Ok(f) => {
                let mut v = f.active(self.now_ms);
                v.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| a.id.cmp(&b.id)));
                v
            }
            Err(_) => Vec::new(),
        }
    }

    /// Expired and revoked grants, newest first.
    pub(crate) fn past(&self) -> Vec<&Grant> {
        match &self.grants {
            Ok(f) => {
                let mut v: Vec<&Grant> = f.grants.iter().filter(|g| !g.is_active(self.now_ms)).collect();
                v.sort_by_key(|g| std::cmp::Reverse(g.created_ms));
                v
            }
            Err(_) => Vec::new(),
        }
    }
}

/// Reads and changes the sharing state. Every call runs on a job thread.
pub(crate) trait AccessFiles: Send + Sync {
    /// Reads everything.
    fn snapshot(&self, now_ms: i64) -> Snapshot;
    /// Creates a grant (written atomically).
    fn create(
        &self,
        scope: Scope,
        label: &str,
        now_ms: i64,
        expires_ms: Option<i64>,
        redaction: Redaction,
    ) -> Result<Grant, String>;
    /// Revokes one grant. `Ok(true)` when it was active.
    fn revoke(&self, id: &str) -> Result<bool, String>;
    /// Revokes every active grant; returns how many.
    fn revoke_all(&self, now_ms: i64) -> Result<usize, String>;
    /// Removes expired and revoked grants; returns how many.
    fn prune(&self, now_ms: i64) -> Result<usize, String>;
}

/// The directory of the running program, then every `PATH` entry, searched for `hypsicare-mcp`.
pub(crate) fn locate_mcp(exe_dir: Option<PathBuf>, path_var: Option<std::ffi::OsString>) -> McpBinary {
    const NAME: &str = "hypsicare-mcp";
    let mut dirs: Vec<PathBuf> = exe_dir.into_iter().collect();
    if let Some(p) = path_var {
        dirs.extend(std::env::split_paths(&p));
    }
    for d in dirs {
        let c = d.join(NAME);
        if c.is_file() {
            return McpBinary { path: c.to_string_lossy().into_owned(), found: true };
        }
    }
    McpBinary { path: NAME.to_string(), found: false }
}

/// The real files under `paths`.
pub(crate) struct FileAccess {
    paths: Paths,
    grants: GrantStore,
    audit: AuditLog,
    tokens: TokenStore,
}

impl FileAccess {
    /// The files under `paths`.
    pub(crate) fn new(paths: Paths) -> Self {
        Self {
            grants: GrantStore::new(&paths),
            audit: AuditLog::new(paths.mcp_audit_log()),
            tokens: TokenStore::new(&paths),
            paths,
        }
    }

    /// `HYPSICARE_HOME` when it is the active override, as the program's own `print-config` does.
    fn home_override(&self) -> Option<String> {
        std::env::var(hypsicare_core::paths::HOME_OVERRIDE_ENV).ok().filter(|h| Paths::under(h) == self.paths)
    }
}

impl AccessFiles for FileAccess {
    fn snapshot(&self, now_ms: i64) -> Snapshot {
        Snapshot {
            now_ms,
            grants: self.grants.load().map_err(|e| e.to_string()),
            audit: self.audit.read_recent(AUDIT_LINES),
            token: match self.tokens.is_issued() {
                Ok(true) => TokenState::Issued,
                Ok(false) => TokenState::NotIssued,
                Err(e) => TokenState::Unreadable(e.to_string()),
            },
            binary: locate_mcp(
                std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)),
                std::env::var_os("PATH"),
            ),
            home: self.home_override(),
        }
    }

    fn create(
        &self,
        scope: Scope,
        label: &str,
        now_ms: i64,
        expires_ms: Option<i64>,
        redaction: Redaction,
    ) -> Result<Grant, String> {
        self.grants.create_grant(scope, label, now_ms, expires_ms, redaction).map_err(|e| e.to_string())
    }

    fn revoke(&self, id: &str) -> Result<bool, String> {
        self.grants.revoke(id).map_err(|e| e.to_string())
    }

    fn revoke_all(&self, now_ms: i64) -> Result<usize, String> {
        let file = self.grants.load().map_err(|e| e.to_string())?;
        let mut n = 0;
        for g in file.active(now_ms) {
            if self.grants.revoke(&g.id).map_err(|e| e.to_string())? {
                n += 1;
            }
        }
        Ok(n)
    }

    fn prune(&self, now_ms: i64) -> Result<usize, String> {
        self.grants.prune(now_ms).map_err(|e| e.to_string())
    }
}

/// In-memory grants and synthetic audit lines for `--demo`.
pub(crate) struct DemoAccess {
    grants: Mutex<Vec<Grant>>,
    counter: Mutex<u64>,
    audit: Vec<AuditEntry>,
}

impl DemoAccess {
    /// Demo state around `now_ms`: one active grant for the demo session and a short history.
    pub(crate) fn new(now_ms: i64, session: SessionId) -> Self {
        let min = 60_000;
        let grant = |id: &str, label: &str, scope: Scope, age: i64, ttl: Option<i64>, revoked: bool| Grant {
            id: id.to_string(),
            scope,
            created_ms: now_ms - age,
            expires_ms: ttl.map(|t| now_ms - age + t),
            label: label.to_string(),
            revoked,
            redaction: Redaction::Off,
        };
        let view = Scope::CurrentView(hypsicare_analyze::scope::ViewScope {
            session: session.clone(),
            range: TimeRange::new(now_ms - 40 * min, now_ms - 10 * min),
            filter: hypsicare_analyze::scope::ViewFilter::default(),
            metrics: vec![hypsicare_core::MetricId::new("cpu.total.util"), hypsicare_core::MetricId::new("gpu.0.temp")],
        });
        let grants = vec![
            grant("g-demo000000000001", "GPU freezes", view, 12 * min, Some(60 * min), false),
            grant(
                "g-demo000000000002",
                "yesterday's session",
                Scope::Session { id: session },
                1500 * min,
                Some(60 * min),
                false,
            ),
            grant("g-demo000000000003", "", Scope::All, 3000 * min, None, true),
        ];
        let line = |ago: i64, client: &str, tool: &str, g: &str, rows: u64, outcome: Outcome, reason: Option<&str>| {
            AuditEntry {
                time_ms: now_ms - ago,
                transport: "stdio".into(),
                client_name: Some(client.into()),
                client_version: Some("1.0".into()),
                tool: tool.into(),
                args: serde_json::json!({"limit": "number"}),
                grants: if g.is_empty() { vec![] } else { vec![g.to_string()] },
                session: None,
                time_range: None,
                rows,
                bytes: rows * 180,
                redactions: rows / 6,
                unredacted: false,
                outcome,
                reason: reason.map(Into::into),
                duration_ms: 12,
            }
        };
        let audit = vec![
            line(40_000, "claude-code", "search_events", "g-demo000000000001", 42, Outcome::Ok, None),
            line(95_000, "claude-code", "get_metric_series", "g-demo000000000001", 120, Outcome::Ok, None),
            line(130_000, "claude-code", "list_sessions", "g-demo000000000001", 2, Outcome::Ok, None),
            line(
                7 * min,
                "claude-desktop",
                "get_incident_report",
                "",
                0,
                Outcome::Refused,
                Some("outside the shared scope"),
            ),
            line(2000 * min, "claude-desktop", "list_sessions", "", 0, Outcome::Refused, Some("sharing is off")),
        ];
        Self { grants: Mutex::new(grants), counter: Mutex::new(3), audit }
    }
}

impl AccessFiles for DemoAccess {
    fn snapshot(&self, now_ms: i64) -> Snapshot {
        Snapshot {
            now_ms,
            grants: Ok(SharingFile { grants: self.grants.lock().clone(), rejected: Vec::new() }),
            audit: self.audit.clone(),
            token: TokenState::NotIssued,
            binary: McpBinary { path: "/usr/local/bin/hypsicare-mcp".into(), found: true },
            home: None,
        }
    }

    fn create(
        &self,
        scope: Scope,
        label: &str,
        now_ms: i64,
        expires_ms: Option<i64>,
        redaction: Redaction,
    ) -> Result<Grant, String> {
        if expires_ms.is_some_and(|e| e <= now_ms) {
            return Err("expiry must be in the future".into());
        }
        let mut n = self.counter.lock();
        *n += 1;
        let g = Grant {
            id: format!("g-demo{:012}", *n),
            scope,
            created_ms: now_ms,
            expires_ms,
            label: label.to_string(),
            revoked: false,
            redaction,
        };
        self.grants.lock().push(g.clone());
        Ok(g)
    }

    fn revoke(&self, id: &str) -> Result<bool, String> {
        let mut gs = self.grants.lock();
        let g = gs.iter_mut().find(|g| g.id == id).ok_or_else(|| format!("no grant with id {id}"))?;
        let was = !g.revoked;
        g.revoked = true;
        Ok(was)
    }

    fn revoke_all(&self, now_ms: i64) -> Result<usize, String> {
        let mut n = 0;
        for g in self.grants.lock().iter_mut() {
            if g.is_active(now_ms) {
                g.revoked = true;
                n += 1;
            }
        }
        Ok(n)
    }

    fn prune(&self, now_ms: i64) -> Result<usize, String> {
        let mut gs = self.grants.lock();
        let before = gs.len();
        gs.retain(|g| g.is_active(now_ms));
        Ok(before - gs.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binary_is_found_next_to_the_program_before_the_path_and_never_guessed() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("hypsicare-mcp"), "x").unwrap();
        std::fs::write(b.path().join("hypsicare-mcp"), "x").unwrap();
        let path = std::env::join_paths([b.path()]).unwrap();
        let found = locate_mcp(Some(a.path().to_path_buf()), Some(path.clone()));
        assert!(found.found);
        assert_eq!(found.path, a.path().join("hypsicare-mcp").to_string_lossy());
        let found = locate_mcp(None, Some(path));
        assert_eq!(found.path, b.path().join("hypsicare-mcp").to_string_lossy());
        let none = locate_mcp(Some(PathBuf::from("/nonexistent-dir-for-test")), None);
        assert_eq!(none, McpBinary { path: "hypsicare-mcp".into(), found: false });
    }

    #[test]
    fn the_demo_access_never_touches_files_and_revocation_is_immediate() {
        let d = DemoAccess::new(1_000_000_000, SessionId::new(1, 1));
        let now = 1_000_000_000;
        assert_eq!(d.snapshot(now).active().len(), 1, "the second demo grant has already expired");
        let g = d.create(Scope::All, "x", now, Some(now + 1000), Redaction::Off).unwrap();
        assert_eq!(d.snapshot(now).active().len(), 2);
        assert!(d.revoke(&g.id).unwrap());
        assert!(!d.revoke(&g.id).unwrap());
        assert_eq!(d.revoke_all(now).unwrap(), 1);
        assert!(d.snapshot(now).active().is_empty());
        assert!(d.create(Scope::All, "x", now, Some(now), Redaction::Off).is_err());
    }
}
