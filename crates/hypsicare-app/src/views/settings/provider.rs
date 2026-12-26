//! Everything the Settings view reads from or writes to the outside world, behind one trait.
//!
//! [`RealSettings`] reads and writes `config.toml`, walks the session directory, asks `systemctl --user`
//! about the start-on-login unit and so on. [`DemoSettings`] is the deterministic stand-in of `--demo` and
//! the tests: it keeps everything in memory, records what it was asked to do and never touches the
//! machine. Every method may block; the view calls them from jobs only.

use crate::privacy::PrivacyPolicy;
use crate::services::recorder::{CollectorKind, DaemonSettings};
use hypsicare_core::{Missing, Paths, Reading, RedactionContext, SysRoot};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Name of the systemd user unit that starts the recorder with the session.
pub(super) const UNIT_NAME: &str = "hypsicared.service";

const MIB: u64 = 1024 * 1024;

/// What `config.toml` holds for this view.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LoadedConfig {
    /// The file.
    pub path: PathBuf,
    /// The file exists.
    pub exists: bool,
    /// The recorder's settings (defaults when the file has none or they are invalid).
    pub recorder: DaemonSettings,
    /// Why `[recorder]` could not be used, if it could not.
    pub recorder_problem: Option<String>,
    /// The privacy policy.
    pub privacy: PrivacyPolicy,
    /// Why `[privacy]` could not be fully used.
    pub privacy_problem: Option<String>,
    /// The file is not valid TOML: nothing in it was read and nothing will be written.
    pub file_error: Option<String>,
}

/// One retained session on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionDisk {
    /// Directory name (the session id).
    pub name: String,
    /// Bytes it occupies.
    pub bytes: u64,
    /// Last modification (unix ms), when readable.
    pub modified_ms: Option<i64>,
}

/// How much disk Hypsicare's own data uses.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DiskUsage {
    /// Retained sessions, newest first.
    pub sessions: Vec<SessionDisk>,
    /// Sum of the sessions.
    pub sessions_bytes: u64,
    /// Inventory snapshots.
    pub snapshots_bytes: u64,
    /// Saved test results.
    pub results_bytes: u64,
    /// Free space on the file system that holds the data directory.
    pub free: Reading<u64>,
    /// The walk stopped at its entry limit: the sizes are lower bounds.
    pub truncated: bool,
}

/// The outside world of the Settings view.
pub(super) trait SettingsProvider: Send + Sync {
    /// Reads `config.toml`.
    fn load(&self, paths: &Paths) -> Result<LoadedConfig, Missing>;
    /// Writes the recorder's settings into `[recorder]` of `config.toml` (other keys are kept).
    fn save_recorder(&self, paths: &Paths, s: &DaemonSettings) -> Result<(), Missing>;
    /// Writes `[privacy]` of `config.toml`.
    fn save_privacy(&self, paths: &Paths, p: &PrivacyPolicy) -> Result<(), Missing>;
    /// Measures the data directory.
    fn disk_usage(&self, paths: &Paths) -> Result<DiskUsage, Missing>;
    /// Is the recorder's user unit enabled?
    fn login_state(&self) -> Reading<bool>;
    /// The file the unit is written to.
    fn unit_path(&self) -> Option<PathBuf>;
    /// Enables (writes the unit for `exe` and enables it) or disables start on login. Returns what was done.
    fn set_login(&self, enable: bool, exe: &Path) -> Result<String, Missing>;
    /// Opens a folder in the file manager.
    fn open_folder(&self, path: &Path) -> Result<(), Missing>;
    /// `false` when opening folders is not possible (demo mode).
    fn can_open_folders(&self) -> bool;
    /// The machine's own identifiers for the redaction preview.
    fn identity(&self) -> RedactionContext;
    /// The bundled third-party notices, if there are any.
    fn third_party_notices(&self) -> Option<String>;
}

// ---------------------------------------------------------------------------------------------------------
// config.toml
// ---------------------------------------------------------------------------------------------------------

/// The keys of `[recorder]` this view owns. Every other key in the table is kept as it is.
const OWNED_RECORDER_KEYS: [&str; 12] = [
    "interval_ms",
    "checkpoint_secs",
    "record_events",
    "record_metrics",
    "max_session_mib",
    "max_total_mib",
    "retention_days",
    "min_free_mib",
    "collectors",
    "net_monitor",
    "net_monitor_probes",
    "event_min_severity",
];

fn int(v: u64) -> toml::Value {
    toml::Value::Integer(i64::try_from(v).unwrap_or(i64::MAX))
}

/// The owned keys of `[recorder]` for `s`.
pub(super) fn recorder_table(s: &DaemonSettings) -> toml::Table {
    let mut t = toml::Table::new();
    let r = &s.recorder;
    t.insert("interval_ms".into(), int(r.metrics_interval_ms));
    t.insert("checkpoint_secs".into(), int(r.checkpoint_interval_secs));
    t.insert("record_events".into(), toml::Value::Boolean(r.record_events));
    t.insert("record_metrics".into(), toml::Value::Boolean(r.record_metrics));
    if let Some(b) = r.max_session_bytes {
        t.insert("max_session_mib".into(), int(b.div_ceil(MIB)));
    }
    if let Some(b) = r.max_total_bytes {
        t.insert("max_total_mib".into(), int(b.div_ceil(MIB)));
    }
    if let Some(d) = r.retention_days {
        t.insert("retention_days".into(), int(u64::from(d)));
    }
    t.insert("min_free_mib".into(), int(r.min_free_bytes.div_ceil(MIB)));
    t.insert(
        "collectors".into(),
        toml::Value::Array(s.collectors.iter().map(|k| toml::Value::String(k.name().to_string())).collect()),
    );
    t.insert("net_monitor".into(), toml::Value::Boolean(s.net_monitor));
    t.insert("net_monitor_probes".into(), toml::Value::Boolean(s.net_monitor_probes));
    t.insert("event_min_severity".into(), toml::Value::String(s.event_min_severity.name().to_string()));
    t
}

/// Reads `config.toml` for the view.
pub(super) fn load_config(paths: &Paths) -> Result<LoadedConfig, Missing> {
    let path = paths.config_file();
    let mut out = LoadedConfig {
        path: path.clone(),
        exists: false,
        recorder: DaemonSettings::default(),
        recorder_problem: None,
        privacy: PrivacyPolicy::default(),
        privacy_problem: None,
        file_error: None,
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(Missing::from_io(&e, &path.display().to_string())),
    };
    out.exists = true;
    let doc = match text.parse::<toml::Table>() {
        Ok(d) => d,
        Err(e) => {
            out.file_error = Some(format!(
                "{} is not valid TOML ({}); it is left untouched",
                path.display(),
                e.to_string().lines().next().unwrap_or("parse error")
            ));
            return Ok(out);
        }
    };
    match DaemonSettings::from_shared_toml(&text) {
        Ok(s) => out.recorder = s,
        Err(e) => {
            out.recorder_problem = Some(format!("[recorder] in config.toml is not valid ({e}); defaults are shown"))
        }
    }
    if let Some(v) = doc.get("privacy") {
        match v {
            toml::Value::Table(t) => {
                let (p, problem) = PrivacyPolicy::from_table(t);
                out.privacy = p;
                out.privacy_problem = problem;
            }
            _ => out.privacy_problem = Some("[privacy] must be a table; defaults are shown".to_string()),
        }
    }
    Ok(out)
}

/// Read-modify-write of `config.toml`: the file is parsed as it is now, `edit` changes it, the result is
/// checked against what the recorder would accept, and replaced atomically. A file that is not valid TOML
/// is never overwritten.
fn update_config(paths: &Paths, edit: impl FnOnce(&mut toml::Table)) -> Result<(), Missing> {
    let file = paths.config_file();
    let shown = file.display().to_string();
    let mut doc = match std::fs::read_to_string(&file) {
        Ok(t) => t
            .parse::<toml::Table>()
            .map_err(|e| Missing::error(format!("{shown} is not valid TOML now ({e}); not overwritten")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(Missing::from_io(&e, &shown)),
    };
    edit(&mut doc);
    let text =
        toml::to_string_pretty(&doc).map_err(|e| Missing::error(format!("settings could not be encoded: {e}")))?;
    // The recorder reads this file when it starts: never write what it would refuse.
    DaemonSettings::from_shared_toml(&text)
        .map_err(|e| Missing::error(format!("the recorder would not accept the resulting {shown}: {e}")))?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| Missing::from_io(&e, &dir.display().to_string()))?;
    }
    let tmp = file.with_extension("toml.settings-tmp");
    std::fs::write(&tmp, text).map_err(|e| Missing::from_io(&e, &tmp.display().to_string()))?;
    std::fs::rename(&tmp, &file).map_err(|e| Missing::from_io(&e, &shown))
}

fn merge_table(doc: &mut toml::Table, name: &str, owned: &[&str], values: toml::Table) {
    let slot = doc.entry(name.to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !slot.is_table() {
        *slot = toml::Value::Table(toml::Table::new());
    }
    if let Some(t) = slot.as_table_mut() {
        for k in owned {
            t.remove(*k);
        }
        for (k, v) in values {
            t.insert(k, v);
        }
    }
}

/// Writes the recorder's settings into `[recorder]`.
pub(super) fn write_recorder(paths: &Paths, s: &DaemonSettings) -> Result<(), Missing> {
    update_config(paths, |doc| merge_table(doc, "recorder", &OWNED_RECORDER_KEYS, recorder_table(s)))
}

/// Writes the privacy policy into `[privacy]`.
pub(super) fn write_privacy(paths: &Paths, p: &PrivacyPolicy) -> Result<(), Missing> {
    update_config(paths, |doc| {
        merge_table(doc, "privacy", &["ip_policy", "extra_hostnames", "extra_usernames", "extra_ssids"], p.to_table());
    })
}

// ---------------------------------------------------------------------------------------------------------
// disk
// ---------------------------------------------------------------------------------------------------------

/// Stops the walk after this many entries (a store of a few hundred sessions has far fewer).
const WALK_LIMIT: usize = 200_000;

fn dir_size(path: &Path, depth: u8, budget: &mut usize) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else { return 0 };
    let mut total = 0u64;
    for e in rd.flatten() {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        // symlinks are never followed: a link must not make the data directory look bigger or escape it
        let Ok(md) = std::fs::symlink_metadata(e.path()) else { continue };
        if md.is_file() {
            total = total.saturating_add(md.len());
        } else if md.is_dir() && depth > 0 {
            total = total.saturating_add(dir_size(&e.path(), depth - 1, budget));
        }
    }
    total
}

fn modified_ms(md: &std::fs::Metadata) -> Option<i64> {
    let d = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(d.as_millis()).ok()
}

/// Measures the data directory without following symlinks.
pub(super) fn measure_disk(paths: &Paths) -> Result<DiskUsage, Missing> {
    let sessions_dir = paths.sessions_dir();
    let mut budget = WALK_LIMIT;
    let mut sessions = Vec::new();
    match std::fs::read_dir(&sessions_dir) {
        Ok(rd) => {
            for e in rd.flatten() {
                if budget == 0 {
                    break;
                }
                let Ok(md) = std::fs::symlink_metadata(e.path()) else { continue };
                if !md.is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                sessions.push(SessionDisk {
                    bytes: dir_size(&e.path(), 3, &mut budget),
                    modified_ms: modified_ms(&md),
                    name,
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Missing::from_io(&e, &sessions_dir.display().to_string())),
    }
    sessions.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| b.name.cmp(&a.name)));
    let sessions_bytes = sessions.iter().fold(0u64, |a, s| a.saturating_add(s.bytes));
    let snapshots_bytes = dir_size(&paths.snapshots_dir(), 3, &mut budget);
    let results_bytes = dir_size(&paths.results_dir(), 3, &mut budget);
    Ok(DiskUsage {
        sessions,
        sessions_bytes,
        snapshots_bytes,
        results_bytes,
        free: free_space(paths.data_dir()),
        truncated: budget == 0,
    })
}

/// Runs a command with its output captured and a time limit. The child is killed when the limit passes.
fn run_bounded(mut cmd: Command, limit: Duration) -> std::io::Result<std::process::Output> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let end = Instant::now() + limit;
    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output();
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the command did not finish in time"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Parses the `Available` column of `df -P -B1` output.
pub(super) fn parse_df_available(out: &str) -> Option<u64> {
    let line = out.lines().nth(1)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    // Filesystem 1-blocks Used Available Capacity Mounted-on
    fields.len().checked_sub(3).and_then(|i| fields.get(i))?.parse().ok()
}

fn free_space(dir: &Path) -> Reading<u64> {
    let mut at = dir;
    while !at.exists() {
        match at.parent() {
            Some(p) => at = p,
            None => break,
        }
    }
    let mut cmd = Command::new("df");
    cmd.args(["-P", "-B1"]).arg(at);
    match run_bounded(cmd, Duration::from_secs(3)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Reading::Unavailable(Missing::service_absent("df")),
        Err(e) => Reading::Unavailable(Missing::error(format!("df: {e}"))),
        Ok(o) => match parse_df_available(&String::from_utf8_lossy(&o.stdout)) {
            Some(v) if o.status.success() => Reading::Value(v),
            _ => Reading::Unavailable(Missing::error("df gave no usable answer")),
        },
    }
}

// ---------------------------------------------------------------------------------------------------------
// systemd user unit
// ---------------------------------------------------------------------------------------------------------

/// `<XDG_CONFIG_HOME or ~/.config>/systemd/user/hypsicared.service`, from an environment lookup.
pub(super) fn unit_path_from(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let abs = |k: &str| env(k).filter(|v| Path::new(v).is_absolute()).map(PathBuf::from);
    let base = abs("XDG_CONFIG_HOME").or_else(|| abs("HOME").map(|h| h.join(".config")))?;
    Some(base.join("systemd").join("user").join(UNIT_NAME))
}

fn systemctl_user(args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new("systemctl");
    cmd.arg("--user").args(args).arg(UNIT_NAME);
    run_bounded(cmd, Duration::from_secs(15))
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

fn real_login_state() -> Reading<bool> {
    match systemctl_user(&["is-enabled"]) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Reading::Unavailable(Missing::service_absent("systemctl"))
        }
        Err(e) => Reading::Unavailable(Missing::error(format!("systemctl: {e}"))),
        Ok(o) => {
            let out = first_line(&o.stdout);
            let err = first_line(&o.stderr);
            match out.as_str() {
                "enabled" | "enabled-runtime" => Reading::Value(true),
                "disabled" | "static" | "indirect" | "linked" | "linked-runtime" | "masked" | "masked-runtime"
                | "alias" | "generated" | "transient" | "not-found" => Reading::Value(false),
                _ if err.contains("Failed to connect") || err.contains("No medium found") => {
                    Reading::Unavailable(Missing::service_absent("systemd: there is no user session bus"))
                }
                _ if err.contains("No such file") || err.contains("does not exist") => Reading::Value(false),
                _ => {
                    Reading::Unavailable(Missing::error(if err.is_empty() { "systemctl gave no answer" } else { &err }))
                }
            }
        }
    }
}

fn real_set_login(unit: &Path, enable: bool, exe: &Path) -> Result<String, Missing> {
    if enable {
        if !exe.is_absolute() {
            return Err(Missing::error(format!("the recorder binary path {} is not absolute", exe.display())));
        }
        let text = hypsicare_recorder::spawn::systemd_user_unit(exe);
        if std::fs::read_to_string(unit).ok().as_deref() != Some(text.as_str()) {
            if let Some(dir) = unit.parent() {
                std::fs::create_dir_all(dir).map_err(|e| Missing::from_io(&e, &dir.display().to_string()))?;
            }
            let tmp = unit.with_extension("service.hypsicare-tmp");
            std::fs::write(&tmp, text).map_err(|e| Missing::from_io(&e, &tmp.display().to_string()))?;
            std::fs::rename(&tmp, unit).map_err(|e| Missing::from_io(&e, &unit.display().to_string()))?;
        }
    }
    let verb = if enable { "enable" } else { "disable" };
    match systemctl_user(&[verb]) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Missing::service_absent("systemctl")),
        Err(e) => Err(Missing::error(format!("systemctl --user {verb}: {e}"))),
        Ok(o) if o.status.success() => Ok(if enable {
            format!("{UNIT_NAME} is enabled: the recorder starts with your next login.")
        } else {
            format!("{UNIT_NAME} is disabled. The unit file {} was left in place.", unit.display())
        }),
        Ok(o) => Err(Missing::error(format!("systemctl --user {verb} {UNIT_NAME} failed: {}", first_line(&o.stderr)))),
    }
}

/// The file name every package format installs the third-party notices under.
pub(super) const NOTICES_FILE: &str = "THIRD-PARTY-NOTICES.md";

/// Where the notices may be, best first: next to the program (an unpacked archive), in the documentation
/// directory of the program's own prefix (`<prefix>/bin/..` so `/usr/local` works too) and in
/// `/usr/share/doc/hypsicare/`.
fn notices_candidates(exe: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = exe.and_then(Path::parent) {
        candidates.push(dir.join(NOTICES_FILE));
        candidates.push(dir.join("../share/doc/hypsicare").join(NOTICES_FILE));
    }
    candidates.push(PathBuf::from("/usr/share/doc/hypsicare").join(NOTICES_FILE));
    candidates
}

/// The text of the first readable, non-empty file of `candidates`.
fn read_first_notices(candidates: &[PathBuf]) -> Option<String> {
    for c in candidates {
        let Ok(f) = std::fs::File::open(c) else { continue };
        let mut buf = String::new();
        // a notices file is text of some hundreds of KiB at most; never read an unbounded file into the UI
        if std::io::Read::read_to_string(&mut std::io::Read::take(f, 1 << 20), &mut buf).is_ok()
            && !buf.trim().is_empty()
        {
            return Some(buf);
        }
    }
    None
}

fn find_notices() -> Option<String> {
    read_first_notices(&notices_candidates(std::env::current_exe().ok().as_deref()))
}

// ---------------------------------------------------------------------------------------------------------
// real provider
// ---------------------------------------------------------------------------------------------------------

/// The provider of a normal run.
#[derive(Debug, Default)]
pub(super) struct RealSettings;

impl SettingsProvider for RealSettings {
    fn load(&self, paths: &Paths) -> Result<LoadedConfig, Missing> {
        load_config(paths)
    }

    fn save_recorder(&self, paths: &Paths, s: &DaemonSettings) -> Result<(), Missing> {
        write_recorder(paths, s)
    }

    fn save_privacy(&self, paths: &Paths, p: &PrivacyPolicy) -> Result<(), Missing> {
        write_privacy(paths, p)
    }

    fn disk_usage(&self, paths: &Paths) -> Result<DiskUsage, Missing> {
        measure_disk(paths)
    }

    fn login_state(&self) -> Reading<bool> {
        real_login_state()
    }

    fn unit_path(&self) -> Option<PathBuf> {
        unit_path_from(|k| std::env::var(k).ok())
    }

    fn set_login(&self, enable: bool, exe: &Path) -> Result<String, Missing> {
        let unit = self.unit_path().ok_or_else(|| Missing::error("cannot work out ~/.config: HOME is not set"))?;
        real_set_login(&unit, enable, exe)
    }

    fn open_folder(&self, path: &Path) -> Result<(), Missing> {
        let mut child = Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Missing::service_absent("xdg-open")
                } else {
                    Missing::error(format!("xdg-open: {e}"))
                }
            })?;
        let _ = std::thread::Builder::new().name("hyp-reap".into()).spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }

    fn can_open_folders(&self) -> bool {
        true
    }

    fn identity(&self) -> RedactionContext {
        RedactionContext::detect(&SysRoot::real())
    }

    fn third_party_notices(&self) -> Option<String> {
        find_notices()
    }
}

// ---------------------------------------------------------------------------------------------------------
// demo provider
// ---------------------------------------------------------------------------------------------------------

#[derive(Debug)]
struct DemoInner {
    recorder: DaemonSettings,
    privacy: PrivacyPolicy,
    login: Reading<bool>,
    free: Reading<u64>,
    notices: Option<String>,
    problem: Option<String>,
    privacy_problem: Option<String>,
    fail_saves: bool,
    calls: Vec<String>,
}

/// The deterministic, in-memory provider of `--demo` and the tests.
#[derive(Debug)]
pub(super) struct DemoSettings {
    inner: Mutex<DemoInner>,
}

impl Default for DemoSettings {
    fn default() -> Self {
        let recorder = DaemonSettings { collectors: CollectorKind::ALL.to_vec(), ..DaemonSettings::default() };
        Self {
            inner: Mutex::new(DemoInner {
                recorder,
                privacy: PrivacyPolicy::default(),
                login: Reading::Value(false),
                free: Reading::Value(212 * 1024 * MIB),
                notices: Some(
                    "Demo notices (synthetic).\n\nexample-crate 1.2.3 - MIT OR Apache-2.0\n  Copyright the example authors.\n\n\
                     Real builds list every bundled dependency with its licence text here."
                        .to_string(),
                ),
                problem: None,
                privacy_problem: None,
                fail_saves: false,
                calls: Vec::new(),
            }),
        }
    }
}

impl DemoSettings {
    /// Everything this provider was asked to change, in order.
    #[cfg(test)]
    pub(super) fn calls(&self) -> Vec<String> {
        self.inner.lock().calls.clone()
    }

    /// Sets what `login_state` reports.
    #[cfg(test)]
    pub(super) fn set_login_reading(&self, r: Reading<bool>) {
        self.inner.lock().login = r;
    }

    /// Sets the free-space reading.
    #[cfg(test)]
    pub(super) fn set_free(&self, r: Reading<u64>) {
        self.inner.lock().free = r;
    }

    /// Sets (or removes) the bundled notices.
    #[cfg(test)]
    pub(super) fn set_notices(&self, n: Option<String>) {
        self.inner.lock().notices = n;
    }

    /// Makes saves and the login change fail.
    #[cfg(test)]
    pub(super) fn set_fail_saves(&self, fail: bool) {
        self.inner.lock().fail_saves = fail;
    }

    /// Makes `load` report a problem with `[recorder]`.
    #[cfg(test)]
    pub(super) fn set_recorder_problem(&self, p: Option<String>) {
        self.inner.lock().problem = p;
    }

    /// Makes `load` report a problem with `[privacy]`.
    #[cfg(test)]
    pub(super) fn set_privacy_problem(&self, p: Option<String>) {
        self.inner.lock().privacy_problem = p;
    }

    /// The recorder settings as last saved.
    #[cfg(test)]
    pub(super) fn saved_recorder(&self) -> DaemonSettings {
        self.inner.lock().recorder.clone()
    }

    /// The privacy policy as last saved.
    #[cfg(test)]
    pub(super) fn saved_privacy(&self) -> PrivacyPolicy {
        self.inner.lock().privacy.clone()
    }
}

impl SettingsProvider for DemoSettings {
    fn load(&self, paths: &Paths) -> Result<LoadedConfig, Missing> {
        let g = self.inner.lock();
        Ok(LoadedConfig {
            path: paths.config_file(),
            exists: true,
            recorder: g.recorder.clone(),
            recorder_problem: g.problem.clone(),
            privacy: g.privacy.clone(),
            privacy_problem: g.privacy_problem.clone(),
            file_error: None,
        })
    }

    fn save_recorder(&self, _paths: &Paths, s: &DaemonSettings) -> Result<(), Missing> {
        let mut g = self.inner.lock();
        g.calls.push("save_recorder".to_string());
        if g.fail_saves {
            return Err(Missing::error("the demo provider was told to fail"));
        }
        g.recorder = s.clone();
        Ok(())
    }

    fn save_privacy(&self, _paths: &Paths, p: &PrivacyPolicy) -> Result<(), Missing> {
        let mut g = self.inner.lock();
        g.calls.push("save_privacy".to_string());
        if g.fail_saves {
            return Err(Missing::error("the demo provider was told to fail"));
        }
        g.privacy = p.clone();
        Ok(())
    }

    fn disk_usage(&self, _paths: &Paths) -> Result<DiskUsage, Missing> {
        let sessions = vec![
            SessionDisk {
                name: "s-20261220T014500Z-face".into(),
                bytes: 12_400_000,
                modified_ms: Some(1_797_735_000_000),
            },
            SessionDisk {
                name: "s-20261219T091200Z-beef".into(),
                bytes: 48_900_000,
                modified_ms: Some(1_797_650_000_000),
            },
            SessionDisk {
                name: "s-20261217T200000Z-cafe".into(),
                bytes: 3_100_000,
                modified_ms: Some(1_797_480_000_000),
            },
        ];
        let sessions_bytes = sessions.iter().map(|s| s.bytes).sum();
        Ok(DiskUsage {
            sessions,
            sessions_bytes,
            snapshots_bytes: 410_000,
            results_bytes: 96_000,
            free: self.inner.lock().free.clone(),
            truncated: false,
        })
    }

    fn login_state(&self) -> Reading<bool> {
        self.inner.lock().login.clone()
    }

    fn unit_path(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/home/demo/.config/systemd/user").join(UNIT_NAME))
    }

    fn set_login(&self, enable: bool, exe: &Path) -> Result<String, Missing> {
        let mut g = self.inner.lock();
        g.calls.push(format!("set_login: {} {}", if enable { "enable" } else { "disable" }, exe.display()));
        if g.fail_saves {
            return Err(Missing::error("the demo provider was told to fail"));
        }
        g.login = Reading::Value(enable);
        Ok(format!(
            "(demo) {UNIT_NAME} {}; nothing on this machine was changed.",
            if enable { "enabled" } else { "disabled" }
        ))
    }

    fn open_folder(&self, path: &Path) -> Result<(), Missing> {
        self.inner.lock().calls.push(format!("open_folder: {}", path.display()));
        Err(Missing::unsupported("folders are not opened in demo mode"))
    }

    fn can_open_folders(&self) -> bool {
        false
    }

    fn identity(&self) -> RedactionContext {
        RedactionContext::new()
            .with_hostname("demo-host")
            .with_username("demouser")
            .with_home_dir("/home/demouser")
            .with_serial("DEMO-SN-0042")
            .with_ssid("DemoNet")
    }

    fn third_party_notices(&self) -> Option<String> {
        self.inner.lock().notices.clone()
    }
}

#[cfg(test)]
mod notices_tests {
    use super::*;

    #[test]
    fn the_notices_are_found_under_the_name_the_packages_install_them() {
        // the packages' own manifests name the file this build must look for
        assert!(include_str!("../../../Cargo.toml").contains(NOTICES_FILE), "deb/rpm assets use {NOTICES_FILE}");

        let prefix = tempfile::tempdir().expect("tempdir");
        let doc = prefix.path().join("share/doc/hypsicare");
        std::fs::create_dir_all(&doc).expect("mkdir");
        std::fs::create_dir_all(prefix.path().join("bin")).expect("mkdir");
        let exe = prefix.path().join("bin/hypsicare");
        let found = |exe: &Path| read_first_notices(&notices_candidates(Some(exe)));
        assert!(found(&exe).is_none() || Path::new("/usr/share/doc/hypsicare").join(NOTICES_FILE).exists());
        // the old, never shipped name is not what an install contains
        std::fs::write(doc.join("THIRD_PARTY_NOTICES.txt"), "wrong name").expect("write");
        assert_ne!(found(&exe).as_deref(), Some("wrong name"));
        std::fs::write(doc.join(NOTICES_FILE), "# Notices\nserde: MIT OR Apache-2.0\n").expect("write");
        assert_eq!(found(&exe).as_deref(), Some("# Notices\nserde: MIT OR Apache-2.0\n"));
        // an unpacked archive keeps the file next to the program
        std::fs::remove_file(doc.join(NOTICES_FILE)).expect("rm");
        std::fs::write(prefix.path().join("bin").join(NOTICES_FILE), "next to it").expect("write");
        assert_eq!(found(&exe).as_deref(), Some("next to it"));
        // an empty file is no notices
        std::fs::write(prefix.path().join("bin").join(NOTICES_FILE), "  \n").expect("write");
        assert_ne!(found(&exe).as_deref(), Some("  \n"));
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn saving_the_defaults_repairs_a_recorder_table_the_recorder_refuses() {
        for bad in ["[recorder]\ninterval_ms = \"fast\"\n", "recorder = 5\n"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let paths = Paths::under(dir.path());
            let file = paths.config_file();
            std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
            std::fs::write(&file, format!("{bad}\n[ui]\nkept = true\n")).expect("write");
            let c = load_config(&paths).expect("load");
            assert!(c.recorder_problem.is_some(), "{bad}");
            write_recorder(&paths, &c.recorder).expect("save");
            let c = load_config(&paths).expect("load");
            assert_eq!((c.recorder_problem, c.recorder), (None, DaemonSettings::default()), "{bad}");
            assert!(std::fs::read_to_string(&file).expect("read").contains("kept = true"), "{bad}");
        }
    }
}
