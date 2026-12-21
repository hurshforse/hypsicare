//! Locations of Hypsicare's data, config, runtime and state directories.
//!
//! Layout (contract section 3): data `~/.local/share/hypsicare/` (sessions/, snapshots/, results/),
//! config `~/.config/hypsicare/` (config.toml, sharing.json), runtime `$XDG_RUNTIME_DIR/hypsicare/`
//! (recorder.sock, recorder.lock), state `~/.local/state/hypsicare/` (mcp-audit.jsonl, app.log).
//!
//! Setting `HYPSICARE_HOME=<dir>` moves everything under that directory (`data/`, `config/`,
//! `runtime/`, `state/`); every test uses it with a tempdir. Directories are created with mode 0700.

use crate::time::SessionId;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Directory name `session_dir` uses for a malformed session id.
const INVALID_SESSION_DIR: &str = ".invalid-session-id";

/// Environment variable that overrides all locations.
pub const HOME_OVERRIDE_ENV: &str = "HYPSICARE_HOME";

/// Why the paths could not be determined or created.
#[derive(Debug, thiserror::Error)]
pub enum PathsError {
    /// Neither `HYPSICARE_HOME`, the relevant `XDG_*` variable, nor an absolute `HOME` is available.
    #[error("cannot determine home directory: set HOME or {HOME_OVERRIDE_ENV}")]
    NoHome,
    /// `HYPSICARE_HOME` is set but empty or not an absolute path. It is refused instead of silently
    /// falling back to the real home directory (a test with a malformed override must never write there).
    #[error("{HOME_OVERRIDE_ENV} must be a non-empty absolute path, got {value:?}")]
    BadHomeOverride {
        /// The rejected value.
        value: String,
    },
    /// A directory exists but belongs to another user, so it cannot be trusted (pre-created by someone else).
    #[error("directory {path} exists but is not owned by the current user")]
    NotOwned {
        /// The directory.
        path: PathBuf,
    },
    /// Creating or securing a directory failed.
    #[error("cannot create directory {path}: {source}")]
    Create {
        /// The directory.
        path: PathBuf,
        /// The OS error.
        #[source]
        source: std::io::Error,
    },
}

/// The four base directories. All getters are pure path arithmetic (no I/O) except [`Paths::ensure_dirs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    data: PathBuf,
    config: PathBuf,
    runtime: PathBuf,
    state: PathBuf,
}

impl Paths {
    /// Resolves from the real process environment.
    ///
    /// # Errors
    /// [`PathsError::NoHome`] if no home directory can be found, [`PathsError::BadHomeOverride`] if
    /// `HYPSICARE_HOME` is set to something that is not an absolute path.
    pub fn from_env() -> Result<Self, PathsError> {
        Self::resolve(|k| std::env::var(k).ok(), uid_fallback_runtime_dir)
    }

    /// Resolves from a lookup function (testable form of [`Paths::from_env`]). `runtime_fallback`
    /// supplies the runtime dir when `XDG_RUNTIME_DIR` is unset.
    ///
    /// # Errors
    /// [`PathsError::NoHome`] if no home directory can be found, [`PathsError::BadHomeOverride`] if
    /// `HYPSICARE_HOME` is set (even to the empty string) but is not an absolute path.
    pub fn resolve(
        env: impl Fn(&str) -> Option<String>,
        runtime_fallback: impl Fn() -> PathBuf,
    ) -> Result<Self, PathsError> {
        let abs = |k: &str| env(k).filter(|v| Path::new(v).is_absolute());
        if let Some(raw) = env(HOME_OVERRIDE_ENV) {
            if !Path::new(&raw).is_absolute() {
                return Err(PathsError::BadHomeOverride { value: raw });
            }
            let h = PathBuf::from(raw);
            return Ok(Self {
                data: h.join("data"),
                config: h.join("config"),
                runtime: h.join("runtime"),
                state: h.join("state"),
            });
        }
        let home = abs("HOME");
        let under_home = |xdg: &str, rel: &str| -> Result<PathBuf, PathsError> {
            match abs(xdg) {
                Some(p) => Ok(PathBuf::from(p).join("hypsicare")),
                None => home.as_ref().map(|h| PathBuf::from(h).join(rel).join("hypsicare")).ok_or(PathsError::NoHome),
            }
        };
        Ok(Self {
            data: under_home("XDG_DATA_HOME", ".local/share")?,
            config: under_home("XDG_CONFIG_HOME", ".config")?,
            state: under_home("XDG_STATE_HOME", ".local/state")?,
            runtime: abs("XDG_RUNTIME_DIR").map_or_else(&runtime_fallback, |p| PathBuf::from(p).join("hypsicare")),
        })
    }

    /// Builds paths rooted at an explicit directory (same layout as `HYPSICARE_HOME`).
    #[must_use]
    pub fn under(home: impl AsRef<Path>) -> Self {
        let h = home.as_ref();
        Self { data: h.join("data"), config: h.join("config"), runtime: h.join("runtime"), state: h.join("state") }
    }

    /// Data directory.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data
    }
    /// Config directory.
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        &self.config
    }
    /// Runtime directory.
    #[must_use]
    pub fn runtime_dir(&self) -> &Path {
        &self.runtime
    }
    /// State/audit directory.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state
    }
    /// `<data>/sessions`.
    #[must_use]
    pub fn sessions_dir(&self) -> PathBuf {
        self.data.join("sessions")
    }
    /// `<data>/sessions/<session id>`. The id field is public, so it is re-validated here: an id that is
    /// not well-formed (for instance one containing `..` or `/`) maps to the inert, never-created
    /// directory `<data>/sessions/.invalid-session-id` instead of escaping `sessions/`.
    #[must_use]
    pub fn session_dir(&self, id: &SessionId) -> PathBuf {
        if SessionId::parse(id.as_str()).is_ok() {
            self.sessions_dir().join(id.as_str())
        } else {
            self.sessions_dir().join(INVALID_SESSION_DIR)
        }
    }
    /// `<data>/snapshots`.
    #[must_use]
    pub fn snapshots_dir(&self) -> PathBuf {
        self.data.join("snapshots")
    }
    /// `<data>/results`.
    #[must_use]
    pub fn results_dir(&self) -> PathBuf {
        self.data.join("results")
    }
    /// `<config>/config.toml`.
    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.config.join("config.toml")
    }
    /// `<config>/sharing.json` (written only by the GUI).
    #[must_use]
    pub fn sharing_file(&self) -> PathBuf {
        self.config.join("sharing.json")
    }
    /// `<runtime>/recorder.sock`.
    #[must_use]
    pub fn recorder_socket(&self) -> PathBuf {
        self.runtime.join("recorder.sock")
    }
    /// `<runtime>/recorder.lock`.
    #[must_use]
    pub fn recorder_lock(&self) -> PathBuf {
        self.runtime.join("recorder.lock")
    }
    /// `<state>/mcp-audit.jsonl`.
    #[must_use]
    pub fn mcp_audit_log(&self) -> PathBuf {
        self.state.join("mcp-audit.jsonl")
    }
    /// `<state>/app.log`.
    #[must_use]
    pub fn app_log(&self) -> PathBuf {
        self.state.join("app.log")
    }

    /// Creates every base directory plus `sessions/`, `snapshots/` and `results/` with mode 0700
    /// (tightening existing ones). Idempotent.
    ///
    /// # Errors
    /// [`PathsError::Create`] on the first failure.
    pub fn ensure_dirs(&self) -> Result<(), PathsError> {
        for d in [
            &self.data,
            &self.config,
            &self.runtime,
            &self.state,
            &self.sessions_dir(),
            &self.snapshots_dir(),
            &self.results_dir(),
        ] {
            create_private_dir(d)?;
        }
        Ok(())
    }
}

/// `/tmp/hypsicare-<uid>` when `XDG_RUNTIME_DIR` is not set.
fn uid_fallback_runtime_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/hypsicare-{}", rustix::process::getuid().as_raw()))
}

/// Creates `dir` (and missing parents, those with default permissions) and makes `dir` mode 0700.
fn create_private_dir(dir: &Path) -> Result<(), PathsError> {
    let err = |source| PathsError::Create { path: dir.to_path_buf(), source };
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(err)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(err(e)),
    }
    // Whatever is at `dir` (directory or symlink) must be ours: `/tmp/hypsicare-<uid>` is predictable,
    // so another user could have pre-created it. Checked before anything is chmod-ed.
    let own = std::fs::symlink_metadata(dir).map_err(err)?;
    if own.uid() != rustix::process::getuid().as_raw() {
        return Err(PathsError::NotOwned { path: dir.to_path_buf() });
    }
    let meta = std::fs::metadata(dir).map_err(err)?;
    if !meta.is_dir() {
        return Err(err(std::io::Error::new(std::io::ErrorKind::NotADirectory, "exists and is not a directory")));
    }
    if meta.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(err)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        move |k| m.get(k).cloned()
    }

    fn fallback() -> PathBuf {
        PathBuf::from("/tmp/hypsicare-test")
    }

    #[test]
    fn hypsicare_home_overrides_everything() {
        let p =
            Paths::resolve(env(&[("HYPSICARE_HOME", "/x/h"), ("HOME", "/home/u"), ("XDG_DATA_HOME", "/d")]), fallback)
                .unwrap();
        assert_eq!(p.data_dir(), Path::new("/x/h/data"));
        assert_eq!(p.config_dir(), Path::new("/x/h/config"));
        assert_eq!(p.runtime_dir(), Path::new("/x/h/runtime"));
        assert_eq!(p.state_dir(), Path::new("/x/h/state"));
        assert_eq!(p, Paths::under("/x/h"));
    }

    #[test]
    fn xdg_defaults_and_overrides() {
        let p = Paths::resolve(env(&[("HOME", "/home/u")]), fallback).unwrap();
        assert_eq!(p.data_dir(), Path::new("/home/u/.local/share/hypsicare"));
        assert_eq!(p.config_dir(), Path::new("/home/u/.config/hypsicare"));
        assert_eq!(p.state_dir(), Path::new("/home/u/.local/state/hypsicare"));
        assert_eq!(p.runtime_dir(), Path::new("/tmp/hypsicare-test"));
        let p = Paths::resolve(
            env(&[
                ("HOME", "/home/u"),
                ("XDG_DATA_HOME", "/xd"),
                ("XDG_CONFIG_HOME", "/xc"),
                ("XDG_STATE_HOME", "/xs"),
                ("XDG_RUNTIME_DIR", "/run/user/1"),
            ]),
            fallback,
        )
        .unwrap();
        assert_eq!(p.data_dir(), Path::new("/xd/hypsicare"));
        assert_eq!(p.config_dir(), Path::new("/xc/hypsicare"));
        assert_eq!(p.state_dir(), Path::new("/xs/hypsicare"));
        assert_eq!(p.runtime_dir(), Path::new("/run/user/1/hypsicare"));
        assert_eq!(p.recorder_socket(), Path::new("/run/user/1/hypsicare/recorder.sock"));
        assert_eq!(p.sharing_file(), Path::new("/xc/hypsicare/sharing.json"));
    }

    #[test]
    fn malformed_hypsicare_home_is_refused_not_ignored() {
        for bad in ["rel", "", "./x", "~/x"] {
            let r = Paths::resolve(env(&[("HYPSICARE_HOME", bad), ("HOME", "/home/u")]), fallback);
            assert!(matches!(r, Err(PathsError::BadHomeOverride { .. })), "{bad:?}: {r:?}");
        }
    }

    #[test]
    fn foreign_owned_directory_is_refused_and_left_alone() {
        if rustix::process::getuid().is_root() {
            return;
        }
        let before = std::fs::metadata("/usr").unwrap().permissions().mode();
        assert!(matches!(create_private_dir(Path::new("/usr")), Err(PathsError::NotOwned { .. })));
        assert_eq!(std::fs::metadata("/usr").unwrap().permissions().mode(), before);
    }

    #[test]
    fn session_dir_cannot_escape_sessions() {
        let p = Paths::under("/h");
        let evil = SessionId("../../../etc".into());
        let d = p.session_dir(&evil);
        assert!(d.starts_with("/h/data/sessions"));
        assert!(!d.components().any(|c| c == std::path::Component::ParentDir), "{}", d.display());
    }

    #[test]
    fn relative_xdg_ignored_and_no_home_errors() {
        let p = Paths::resolve(env(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "relative/dir")]), fallback).unwrap();
        assert_eq!(p.data_dir(), Path::new("/home/u/.local/share/hypsicare"));
        assert!(matches!(Paths::resolve(env(&[]), fallback), Err(PathsError::NoHome)));
        assert!(matches!(Paths::resolve(env(&[("HOME", "rel")]), fallback), Err(PathsError::NoHome)));
    }

    #[test]
    fn file_names_match_contract() {
        let p = Paths::under("/h");
        let id = SessionId::new(0, 0);
        assert_eq!(p.session_dir(&id), Path::new("/h/data/sessions/19700101T000000Z-00000000"));
        assert_eq!(p.config_file(), Path::new("/h/config/config.toml"));
        assert_eq!(p.mcp_audit_log(), Path::new("/h/state/mcp-audit.jsonl"));
        assert_eq!(p.app_log(), Path::new("/h/state/app.log"));
        assert_eq!(p.recorder_lock(), Path::new("/h/runtime/recorder.lock"));
        assert_eq!(p.snapshots_dir(), Path::new("/h/data/snapshots"));
        assert_eq!(p.results_dir(), Path::new("/h/data/results"));
    }

    #[test]
    fn ensure_dirs_creates_0700_and_tightens() {
        let t = tempfile::tempdir().unwrap();
        let p = Paths::under(t.path().join("home"));
        p.ensure_dirs().unwrap();
        for d in [
            p.data_dir().to_path_buf(),
            p.config_dir().into(),
            p.runtime_dir().into(),
            p.state_dir().into(),
            p.sessions_dir(),
            p.snapshots_dir(),
            p.results_dir(),
        ] {
            let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", d.display());
        }
        std::fs::set_permissions(p.sessions_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
        p.ensure_dirs().unwrap();
        assert_eq!(std::fs::metadata(p.sessions_dir()).unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn ensure_dirs_fails_cleanly_on_file_in_the_way() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("blocker"), "x").unwrap();
        let p = Paths::under(t.path().join("blocker"));
        assert!(matches!(p.ensure_dirs(), Err(PathsError::Create { .. })));
    }
}
