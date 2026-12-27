//! The sharing file (`<config>/sharing.json`): which data the user has allowed AI clients to read.
//!
//! * The **GUI is the only writer** ([`GrantStore::create_grant`], [`GrantStore::revoke`],
//!   [`GrantStore::prune`]); the MCP server only ever calls [`GrantStore::load`] and does so on **every**
//!   tool call, so revocation and expiry are immediate.
//! * Each grant carries a [`Scope`] of the analysis layer (`CurrentView`, `Session`, `All`). Scopes are
//!   strict (unknown fields are rejected), so a grant written by a newer version that this build cannot
//!   fully read is **rejected** (listed in [`SharingFile::rejected`]) instead of being read as something
//!   wider.
//! * Fail closed: a missing file means "sharing is off"; a corrupt, unreadable, over-large, foreign-owned or
//!   group/world-writable file is an error and the server treats it as "sharing is off" with its own
//!   message.
//! * Writes are atomic: a private temp file in the same directory (mode 0600, `create_new`), `fsync`, rename
//!   over the target, `fsync` of the directory.
//!
//! File format (`version` 1):
//!
//! ```json
//! { "version": 1,
//!   "grants": [ { "id": "g-0123456789abcdef", "scope": "All", "created_ms": 1760000000000,
//!                 "expires_ms": null, "label": "debugging the freeze", "revoked": false,
//!                 "redaction": "off" } ] }
//! ```
//!
//! `redaction` is optional: absent means `on` ([`Redaction`]).
//!
//! The `scope` value is the serde form of [`hypsicare_analyze::Scope`] (`"All"`,
//! `{"Session":{"id":"..."}}` or `{"CurrentView":{...}}`).

use hypsicare_analyze::Scope;
use hypsicare_core::Paths;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Version written to (and required from) the sharing file.
pub const SHARING_FORMAT_VERSION: u32 = 1;
/// A sharing file larger than this is refused.
pub const MAX_SHARING_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Longest grant id accepted.
pub const MAX_GRANT_ID_LEN: usize = 64;
/// Longest label stored.
pub const MAX_LABEL_CHARS: usize = 200;

/// Whether an AI client gets identifying details (host names, addresses, serial numbers and so on) replaced
/// by placeholders under a grant. What stays hidden with [`Redaction::Off`] is
/// [`crate::shield::HIDDEN_WHEN_OFF`].
///
/// The default is [`Redaction::On`] **because it is what a grant without the field means**: such a grant was
/// made when redaction was promised. A new grant gets `Off` only because its maker passes it to
/// [`GrantStore::create_grant`]. Any other value in the file is an error, so the grant is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Redaction {
    /// Identifying details are replaced.
    #[default]
    On,
    /// Identifying details are shown as recorded.
    Off,
}

impl Redaction {
    fn is_on(&self) -> bool {
        *self == Self::On
    }
}

/// One sharing grant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    /// Stable id (`[A-Za-z0-9_.-]`, at most 64 characters). Appears in audit lines.
    pub id: String,
    /// What the grant shows.
    pub scope: Scope,
    /// When the user created it (unix ms).
    pub created_ms: i64,
    /// When it stops working (unix ms); `None` = until revoked.
    pub expires_ms: Option<i64>,
    /// The user's own words for it.
    pub label: String,
    /// Set by [`GrantStore::revoke`]; a revoked grant never works again.
    #[serde(default)]
    pub revoked: bool,
    /// Whether identifying details are replaced. Written only when `off`, so a redacted grant stays readable
    /// by earlier builds, while an earlier build rejects an unredacted one (unknown field) and shares nothing
    /// for it.
    #[serde(default, skip_serializing_if = "Redaction::is_on")]
    pub redaction: Redaction,
}

impl Grant {
    /// `true` if the grant is not revoked and `now_ms` is before its expiry.
    #[must_use]
    pub fn is_active(&self, now_ms: i64) -> bool {
        !self.revoked && self.expires_ms.is_none_or(|e| now_ms < e)
    }

    /// `true` if the grant has expired at `now_ms` (revocation is separate).
    #[must_use]
    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_ms.is_some_and(|e| now_ms >= e)
    }
}

/// A grant entry that could not be read and is therefore ignored (never widened).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedGrant {
    /// Position in the file's `grants` array.
    pub index: usize,
    /// Why it was rejected.
    pub reason: String,
}

/// The decoded sharing file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SharingFile {
    /// Readable grants, in file order.
    pub grants: Vec<Grant>,
    /// Entries that were skipped.
    pub rejected: Vec<RejectedGrant>,
}

impl SharingFile {
    /// Grants that work at `now_ms`.
    #[must_use]
    pub fn active(&self, now_ms: i64) -> Vec<&Grant> {
        self.grants.iter().filter(|g| g.is_active(now_ms)).collect()
    }
}

/// Why the sharing file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum GrantsError {
    /// An I/O error.
    #[error("sharing file {path}: {source}")]
    Io {
        /// The path.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },
    /// The file is not valid, or its permissions or owner are not trusted.
    #[error("sharing file is not trusted: {0}")]
    Untrusted(String),
    /// The file declares a version this build does not know.
    #[error("sharing file version {0} is not supported")]
    UnsupportedVersion(u64),
    /// A grant to create is malformed.
    #[error("invalid grant: {0}")]
    InvalidGrant(String),
    /// No grant has this id.
    #[error("no grant with id {0}")]
    NotFound(String),
}

fn io_err(path: &Path, source: std::io::Error) -> GrantsError {
    GrantsError::Io { path: path.to_path_buf(), source }
}

#[derive(Serialize)]
struct FileOut<'a> {
    version: u32,
    grants: &'a [Grant],
}

/// Reads and (for the GUI) writes the sharing file.
#[derive(Debug)]
pub struct GrantStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl GrantStore {
    /// The store for `paths.sharing_file()`.
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        Self::at(paths.sharing_file())
    }

    /// A store for an explicit file (tests).
    #[must_use]
    pub fn at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into(), write_lock: Mutex::new(()) }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads the sharing file. A missing file is an empty [`SharingFile`] (sharing is off).
    ///
    /// # Errors
    /// [`GrantsError::Io`], [`GrantsError::Untrusted`] (corrupt JSON, too large, owned by another user,
    /// writable by group or others) and [`GrantsError::UnsupportedVersion`]. Callers must treat every error
    /// as "sharing is off".
    pub fn load(&self) -> Result<SharingFile, GrantsError> {
        let file = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SharingFile::default()),
            Err(e) => return Err(io_err(&self.path, e)),
        };
        let meta = file.metadata().map_err(|e| io_err(&self.path, e))?;
        if !meta.is_file() {
            return Err(GrantsError::Untrusted("not a regular file".into()));
        }
        if meta.len() > MAX_SHARING_FILE_BYTES {
            return Err(GrantsError::Untrusted(format!("larger than {MAX_SHARING_FILE_BYTES} bytes")));
        }
        if meta.uid() != rustix::process::getuid().as_raw() {
            return Err(GrantsError::Untrusted("owned by another user".into()));
        }
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(GrantsError::Untrusted("writable by group or others".into()));
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::Read::take(file, MAX_SHARING_FILE_BYTES + 1), &mut bytes)
            .map_err(|e| io_err(&self.path, e))?;
        decode(&bytes)
    }

    /// Lists every readable grant (active, expired and revoked).
    ///
    /// # Errors
    /// As [`GrantStore::load`].
    pub fn list(&self) -> Result<Vec<Grant>, GrantsError> {
        Ok(self.load()?.grants)
    }

    /// Creates a grant and writes the file atomically.
    ///
    /// # Errors
    /// [`GrantsError::InvalidGrant`] if `expires_ms` is not after `now_ms`; load and write errors.
    pub fn create_grant(
        &self,
        scope: Scope,
        label: &str,
        now_ms: i64,
        expires_ms: Option<i64>,
        redaction: Redaction,
    ) -> Result<Grant, GrantsError> {
        if expires_ms.is_some_and(|e| e <= now_ms) {
            return Err(GrantsError::InvalidGrant("expiry must be in the future".into()));
        }
        let mut id_bytes = [0_u8; 8];
        getrandom::fill(&mut id_bytes).map_err(|e| GrantsError::InvalidGrant(format!("no randomness: {e}")))?;
        let grant = Grant {
            id: format!("g-{}", hex(&id_bytes)),
            scope,
            created_ms: now_ms,
            expires_ms,
            label: label.chars().filter(|c| !c.is_control()).take(MAX_LABEL_CHARS).collect(),
            revoked: false,
            redaction,
        };
        let _guard = self.write_lock.lock();
        let mut file = self.load()?;
        file.grants.push(grant.clone());
        self.write(&file.grants)?;
        Ok(grant)
    }

    /// Marks a grant revoked. Returns `Ok(true)` if it was active before, `Ok(false)` if it was already
    /// revoked.
    ///
    /// # Errors
    /// [`GrantsError::NotFound`] and load and write errors.
    pub fn revoke(&self, id: &str) -> Result<bool, GrantsError> {
        let _guard = self.write_lock.lock();
        let mut file = self.load()?;
        let Some(g) = file.grants.iter_mut().find(|g| g.id == id) else {
            return Err(GrantsError::NotFound(id.to_string()));
        };
        let was_active = !g.revoked;
        g.revoked = true;
        self.write(&file.grants)?;
        Ok(was_active)
    }

    /// Removes expired and revoked grants. Returns how many were removed.
    ///
    /// # Errors
    /// Load and write errors.
    pub fn prune(&self, now_ms: i64) -> Result<usize, GrantsError> {
        let _guard = self.write_lock.lock();
        let mut file = self.load()?;
        let before = file.grants.len();
        file.grants.retain(|g| !g.revoked && !g.is_expired(now_ms));
        let removed = before - file.grants.len();
        if removed > 0 {
            self.write(&file.grants)?;
        }
        Ok(removed)
    }

    fn write(&self, grants: &[Grant]) -> Result<(), GrantsError> {
        let dir = self.path.parent().ok_or_else(|| GrantsError::Untrusted("sharing file has no directory".into()))?;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| io_err(dir, e))?;
        let body = serde_json::to_vec_pretty(&FileOut { version: SHARING_FORMAT_VERSION, grants })
            .map_err(|e| GrantsError::Untrusted(format!("cannot encode grants: {e}")))?;
        let mut nonce = [0_u8; 6];
        getrandom::fill(&mut nonce).map_err(|e| GrantsError::InvalidGrant(format!("no randomness: {e}")))?;
        let tmp = dir.join(format!(".sharing.json.{}.tmp", hex(&nonce)));
        let result = (|| {
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(&body)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, &self.path)?;
            std::fs::File::open(dir)?.sync_all()
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(io_err(&self.path, e));
        }
        Ok(())
    }
}

/// Decodes the bytes of a sharing file (exposed for tests and the GUI).
///
/// # Errors
/// [`GrantsError::Untrusted`] for invalid JSON or a wrong shape, [`GrantsError::UnsupportedVersion`].
pub fn decode(bytes: &[u8]) -> Result<SharingFile, GrantsError> {
    let v: Value = serde_json::from_slice(bytes).map_err(|e| GrantsError::Untrusted(format!("invalid JSON: {e}")))?;
    let Some(obj) = v.as_object() else {
        return Err(GrantsError::Untrusted("top level is not an object".into()));
    };
    match obj.get("version").and_then(Value::as_u64) {
        Some(1) => {}
        Some(other) => return Err(GrantsError::UnsupportedVersion(other)),
        None => return Err(GrantsError::Untrusted("missing version".into())),
    }
    let Some(list) = obj.get("grants").and_then(Value::as_array) else {
        return Err(GrantsError::Untrusted("missing grants array".into()));
    };
    let mut out = SharingFile::default();
    for (index, raw) in list.iter().enumerate() {
        match serde_json::from_value::<Grant>(raw.clone()) {
            Ok(g) => match validate(&g) {
                Ok(()) => out.grants.push(g),
                Err(reason) => out.rejected.push(RejectedGrant { index, reason }),
            },
            Err(e) => out.rejected.push(RejectedGrant { index, reason: e.to_string().chars().take(200).collect() }),
        }
    }
    Ok(out)
}

fn validate(g: &Grant) -> Result<(), String> {
    let ok_id = !g.id.is_empty()
        && g.id.len() <= MAX_GRANT_ID_LEN
        && g.id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok_id { Ok(()) } else { Err("grant id has unsupported characters".into()) }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    hex(bytes)
}
