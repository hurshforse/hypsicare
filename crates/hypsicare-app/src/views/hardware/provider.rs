//! Where the Hardware view gets its data: the [`HardwareProvider`] trait, the real implementation over
//! `hypsicare-inventory` and the deterministic synthetic one (`--demo` and the tests).

use crate::services::source::package_answers;
use crate::views::storage::provider::{pkexec_failure, unwrap_envelope};
use hypsicare_core::{CancelToken, CommandRunner, CommandSpec, Missing, Paths, ScriptedCommandRunner, SysRoot};
use hypsicare_inventory::{
    InventoryCollector, InventoryOptions, InventorySnapshot, list_snapshots, load_snapshot, save_snapshot,
};
use hypsicare_sysmgmt::devices::PackageAnswers;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long the helper may take, including the time the user needs to type a password.
const HELPER_TIMEOUT: Duration = Duration::from_secs(180);

/// The exact helper invocation that reads the SMBIOS memory tables. Installed packages put one executable
/// per polkit action in `/usr/libexec/hypsicare/`; polkit selects the action from that exact path.
pub(crate) const DMI_UNLOCK_ARGV: [&str; 3] =
    ["pkexec", "/usr/libexec/hypsicare/hypsicare-helper-dmi-read", "dmi-read"];

/// [`DMI_UNLOCK_ARGV`] as a single line, as shown to the user.
pub(crate) fn dmi_unlock_command() -> String {
    DMI_UNLOCK_ARGV.join(" ")
}

/// A snapshot in the snapshot store.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StoredSnapshot {
    /// Snapshot id (the file stem).
    pub(crate) id: String,
    /// When it was taken (unix ms), or why the file cannot be read.
    pub(crate) taken: Result<i64, String>,
}

/// A source of hardware inventories and the place snapshots are kept.
pub(crate) trait HardwareProvider: Send + Sync {
    /// Reads the inventory of this machine. May take seconds (it runs optional tools).
    ///
    /// # Errors
    /// Why no inventory could be produced (including cancellation).
    fn collect(&self, cancel: &CancelToken) -> Result<InventorySnapshot, Missing>;

    /// Package, available update and last reset of `gpu`'s driver. The inventory holds the first two; the
    /// last reset is [`crate::driver::last_driver_reset`].
    fn driver_facts(&self, gpu: &hypsicare_inventory::Gpu) -> crate::driver::DriverFacts {
        crate::driver::DriverFacts::from_gpu(gpu)
    }

    /// Stores `snap` and returns its entry.
    ///
    /// # Errors
    /// Why it could not be written.
    fn save(&self, snap: &InventorySnapshot) -> Result<StoredSnapshot, Missing>;

    /// The stored snapshots, newest first; unreadable files are listed with their error.
    ///
    /// # Errors
    /// Why the store cannot be listed.
    fn list(&self) -> Result<Vec<StoredSnapshot>, Missing>;

    /// Loads a stored snapshot.
    ///
    /// # Errors
    /// Why it cannot be read or decoded.
    fn load(&self, id: &str) -> Result<InventorySnapshot, Missing>;

    /// Runs the privileged helper `argv` (after the user confirmed it) and returns what it printed.
    ///
    /// # Errors
    /// Why it did not run.
    fn unlock(&self, argv: &[String]) -> Result<String, Missing>;

    /// Whether [`HardwareProvider::unlock`] can run the helper: the live provider needs `pkexec` and the
    /// installed helper executable (a build run from a source tree has neither), otherwise the view names the
    /// command of another tool that prints the same details.
    fn can_unlock(&self) -> bool;

    /// `"live"` or `"demo"`.
    fn origin(&self) -> &'static str;

    /// A human description of where snapshots are kept.
    fn store_description(&self) -> String;
}

fn io_missing(what: &str, e: &impl std::fmt::Display) -> Missing {
    Missing::error(format!("{what}: {e}"))
}

/// Ids come from directory listings, but are checked anyway before they become part of a path.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

// ---- the real one -----------------------------------------------------------------------------------------

/// Reads the machine and keeps snapshots under the Hypsicare data directory.
pub(crate) struct LiveHardwareProvider {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    paths: Paths,
    origin: &'static str,
    /// What the privileged helper printed for `dmi-read` (the `dmidecode -t memory` text), once unlocked:
    /// the next scans use it instead of running `dmidecode` without root.
    dmi_text: Mutex<Option<String>>,
    /// The answers of the package manager that the rest of the program shares (`None` for fixtures).
    answers: Option<Arc<PackageAnswers>>,
    /// A scan was made: the next one is a wish for news and asks the package manager again.
    scanned: AtomicBool,
    /// Whether the helper can be run at all (set by the constructor; fixtures say no).
    helper_available: bool,
}

impl std::fmt::Debug for LiveHardwareProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveHardwareProvider").field("origin", &self.origin).finish_non_exhaustive()
    }
}

impl LiveHardwareProvider {
    /// The real machine: kernel interfaces and the optional tools (`nvidia-smi`, `vulkaninfo`, `ethtool`, ...).
    ///
    /// Which updates there are is asked of the package manager together with the rest of the program; every other
    /// command runs for each scan.
    pub(crate) fn new(paths: Paths) -> Self {
        let mut p = Self::sharing(SysRoot::real(), paths, package_answers(), helper_installed());
        p.origin = "live";
        p
    }

    /// A provider whose commands go through `answers`.
    fn sharing(root: SysRoot, paths: Paths, answers: Arc<PackageAnswers>, helper_available: bool) -> Self {
        let runner: Arc<dyn CommandRunner> = answers.clone();
        Self { answers: Some(answers), ..Self::with_runner(root, paths, runner, helper_available) }
    }

    /// A fixture tree with no tools at all: every tool-backed field reads as `not available`. Used by tests;
    /// nothing on the real machine is touched.
    pub(crate) fn over_fixture(root: SysRoot, paths: Paths) -> Self {
        Self::with_runner(root, paths, Arc::new(ScriptedCommandRunner::new()), false)
    }

    /// A fixture tree whose commands (including `pkexec`) go to `runner`; `helper_available` says whether the
    /// helper counts as installed.
    pub(crate) fn with_runner(
        root: SysRoot,
        paths: Paths,
        runner: Arc<dyn CommandRunner>,
        helper_available: bool,
    ) -> Self {
        Self {
            root,
            runner,
            paths,
            origin: "fixture",
            dmi_text: Mutex::new(None),
            answers: None,
            scanned: AtomicBool::new(false),
            helper_available,
        }
    }
}

/// Whether the packaged helper for the SMBIOS read and `pkexec` are both there.
fn helper_installed() -> bool {
    let helper = std::path::Path::new(DMI_UNLOCK_ARGV[1]).is_file();
    helper
        && std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(DMI_UNLOCK_ARGV[0]).is_file()))
}

impl HardwareProvider for LiveHardwareProvider {
    fn collect(&self, cancel: &CancelToken) -> Result<InventorySnapshot, Missing> {
        if self.scanned.swap(true, Ordering::Relaxed)
            && let Some(a) = &self.answers
        {
            a.forget();
        }
        let mut collector = InventoryCollector::new(&self.root).with_runner(Arc::clone(&self.runner));
        if let Some(text) = self.dmi_text.lock().clone() {
            collector = collector.with_options(InventoryOptions::default().dmidecode_output(text));
        }
        collector.snapshot(cancel).map_err(|_| Missing::error("the inventory was cancelled"))
    }

    fn save(&self, snap: &InventorySnapshot) -> Result<StoredSnapshot, Missing> {
        save_snapshot(&self.paths, snap).map_err(|e| io_missing("could not save the snapshot", &e))?;
        Ok(StoredSnapshot { id: snap.id(), taken: Ok(snap.taken_at.wall_ms) })
    }

    fn list(&self) -> Result<Vec<StoredSnapshot>, Missing> {
        let entries = list_snapshots(&self.paths).map_err(|e| io_missing("could not list snapshots", &e))?;
        Ok(entries
            .into_iter()
            .map(|e| match e.meta {
                Ok(m) => StoredSnapshot { id: m.id, taken: Ok(m.taken_at.wall_ms) },
                Err(err) => StoredSnapshot {
                    id: e.path.file_stem().map_or_else(|| "unknown".into(), |s| s.to_string_lossy().into_owned()),
                    taken: Err(err),
                },
            })
            .collect())
    }

    fn load(&self, id: &str) -> Result<InventorySnapshot, Missing> {
        if !valid_id(id) {
            return Err(Missing::error("not a snapshot id"));
        }
        let path = self.paths.snapshots_dir().join(format!("{id}.json"));
        load_snapshot(&path).map_err(|e| io_missing("could not load the snapshot", &e))
    }

    fn unlock(&self, argv: &[String]) -> Result<String, Missing> {
        // the only privileged command this window ever runs: exactly the one the user confirmed and read
        if argv.len() != DMI_UNLOCK_ARGV.len() || argv.iter().zip(DMI_UNLOCK_ARGV).any(|(a, b)| a != b) {
            return Err(Missing::error("refusing to run a command that is not the memory-details helper"));
        }
        if !self.helper_available {
            return Err(Missing::service_absent(
                "the privileged helper is not installed here (pkexec or /usr/libexec/hypsicare/hypsicare-helper-dmi-read); run the command shown in a terminal",
            ));
        }
        let spec = CommandSpec::new(argv[0].clone(), argv[1..].to_vec()).timeout(HELPER_TIMEOUT);
        let out = self.runner.run(&spec)?;
        if let Some(m) = pkexec_failure(&out) {
            return Err(m);
        }
        let answer = unwrap_envelope(&out.stdout_lossy())?;
        if let Some(e) = answer.error {
            return Err(e);
        }
        let text = answer
            .data
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .ok_or_else(|| Missing::error("the helper returned no memory tables"))?
            .to_string();
        *self.dmi_text.lock() = Some(text);
        Ok("the memory tables were read".to_string())
    }

    fn can_unlock(&self) -> bool {
        self.helper_available
    }

    fn origin(&self) -> &'static str {
        self.origin
    }

    fn store_description(&self) -> String {
        self.paths.snapshots_dir().display().to_string()
    }
}

// ---- the synthetic one ------------------------------------------------------------------------------------

/// Synthetic inventories for `--demo` and the tests. Snapshots are kept in memory only; the demo never writes
/// to the machine and `unlock` records the call instead of running anything.
pub(crate) struct DemoHardwareProvider {
    state: Mutex<DemoState>,
    mode: DemoMode,
}

struct DemoState {
    stored: Vec<(StoredSnapshot, Option<InventorySnapshot>)>,
    collects: i64,
    unlocks: Vec<Vec<String>>,
}

/// How the demo provider behaves.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DemoMode {
    /// Everything works.
    Normal,
    /// `collect` fails with this reason.
    CollectFails(Missing),
    /// `save` fails with this reason.
    SaveFails(Missing),
    /// The store starts empty (no baseline snapshot, no corrupt file).
    EmptyStore,
    /// The privileged helper is not installed.
    NoHelper,
}

impl std::fmt::Debug for DemoHardwareProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemoHardwareProvider").field("mode", &self.mode).finish_non_exhaustive()
    }
}

impl DemoHardwareProvider {
    /// The standard demo machine with one saved baseline and one unreadable file in the store.
    pub(crate) fn new() -> Self {
        Self::with_mode(DemoMode::Normal)
    }

    pub(crate) fn with_mode(mode: DemoMode) -> Self {
        let mut stored = Vec::new();
        if mode != DemoMode::EmptyStore {
            let base = super::demo::baseline();
            stored.push((StoredSnapshot { id: base.id(), taken: Ok(base.taken_at.wall_ms) }, Some(base)));
            stored.push((
                StoredSnapshot {
                    id: "20251101T080000Z-0badf00d".into(),
                    taken: Err("snapshot schema: missing schema_version".into()),
                },
                None,
            ));
        }
        Self { state: Mutex::new(DemoState { stored, collects: 0, unlocks: Vec::new() }), mode }
    }

    /// The helper invocations that were confirmed so far.
    pub(crate) fn unlock_calls(&self) -> Vec<Vec<String>> {
        self.state.lock().unlocks.clone()
    }
}

impl HardwareProvider for DemoHardwareProvider {
    fn collect(&self, cancel: &CancelToken) -> Result<InventorySnapshot, Missing> {
        cancel.check().map_err(|_| Missing::error("the inventory was cancelled"))?;
        if let DemoMode::CollectFails(m) = &self.mode {
            return Err(m.clone());
        }
        let mut st = self.state.lock();
        st.collects += 1;
        Ok(super::demo::current(st.collects))
    }

    fn save(&self, snap: &InventorySnapshot) -> Result<StoredSnapshot, Missing> {
        if let DemoMode::SaveFails(m) = &self.mode {
            return Err(m.clone());
        }
        let entry = StoredSnapshot { id: snap.id(), taken: Ok(snap.taken_at.wall_ms) };
        let mut st = self.state.lock();
        st.stored.retain(|(e, _)| e.id != entry.id);
        st.stored.push((entry.clone(), Some(snap.clone())));
        Ok(entry)
    }

    fn list(&self) -> Result<Vec<StoredSnapshot>, Missing> {
        let st = self.state.lock();
        let mut v: Vec<StoredSnapshot> = st.stored.iter().map(|(e, _)| e.clone()).collect();
        v.sort_by(|a, b| match (&a.taken, &b.taken) {
            (Ok(x), Ok(y)) => y.cmp(x),
            (Ok(_), Err(_)) => std::cmp::Ordering::Less,
            (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
            (Err(_), Err(_)) => a.id.cmp(&b.id),
        });
        Ok(v)
    }

    fn load(&self, id: &str) -> Result<InventorySnapshot, Missing> {
        let st = self.state.lock();
        match st.stored.iter().find(|(e, _)| e.id == id) {
            Some((_, Some(s))) => Ok(s.clone()),
            Some((e, None)) => Err(Missing::error(e.taken.clone().err().unwrap_or_default())),
            None => Err(Missing::not_present(format!("snapshot {id}"))),
        }
    }

    fn unlock(&self, argv: &[String]) -> Result<String, Missing> {
        self.state.lock().unlocks.push(argv.to_vec());
        Err(Missing::unsupported("demo mode never runs the privileged helper"))
    }

    fn can_unlock(&self) -> bool {
        self.mode != DemoMode::NoHelper
    }

    fn origin(&self) -> &'static str {
        "demo"
    }

    fn store_description(&self) -> String {
        "memory (demo mode writes nothing)".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dmi_command_names_the_per_class_helper_and_the_verb() {
        assert_eq!(dmi_unlock_command(), "pkexec /usr/libexec/hypsicare/hypsicare-helper-dmi-read dmi-read");
    }

    #[test]
    fn ids_are_checked_before_they_become_paths() {
        assert!(valid_id("20261220T030000Z-0000d370"));
        for bad in ["", "../etc/passwd", "a/b", "a.b", "a b", &"x".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_demo_store_saves_lists_loads_and_never_runs_the_helper() {
        let p = DemoHardwareProvider::new();
        let c = CancelToken::new();
        let listed = p.list().expect("list");
        assert_eq!(listed.len(), 2);
        assert!(listed[0].taken.is_ok() && listed[1].taken.is_err(), "readable first, the broken file last");
        assert!(p.load(&listed[1].id).is_err());
        let now = p.collect(&c).expect("collect");
        let saved = p.save(&now).expect("save");
        assert_eq!(p.list().expect("list").len(), 3);
        assert_eq!(p.load(&saved.id).expect("load"), now);
        let argv: Vec<String> = DMI_UNLOCK_ARGV.iter().map(|s| (*s).to_string()).collect();
        assert!(p.unlock(&argv).is_err());
        assert_eq!(p.unlock_calls(), vec![argv]);
    }

    #[test]
    fn a_live_provider_over_a_fixture_collects_saves_lists_and_loads_in_a_temp_home() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../hypsicare-inventory/tests/fixtures/amd-desktop-nvidia");
        let home = tempfile::tempdir().expect("tempdir");
        let p = LiveHardwareProvider::over_fixture(SysRoot::new(fixture), Paths::under(home.path()));
        let snap = p.collect(&CancelToken::new()).expect("collect");
        assert!(snap.sections.cpu.model_name.is_value());
        assert!(p.list().expect("empty store lists").is_empty());
        let saved = p.save(&snap).expect("save");
        assert_eq!(saved.id, snap.id());
        let listed = p.list().expect("list");
        assert_eq!(listed, vec![saved.clone()]);
        assert_eq!(p.load(&saved.id).expect("load"), snap);
        assert!(p.load("../nope").is_err());
        assert!(p.unlock(&[]).is_err(), "only the exact confirmed helper command is ever run");
        assert!(!p.can_unlock(), "a fixture has no helper");
        assert!(DemoHardwareProvider::new().can_unlock());
    }

    #[test]
    fn the_first_scan_shares_the_list_of_updates_and_the_next_one_asks_again() {
        let runner = Arc::new(ScriptedCommandRunner::new());
        let list = ["--quiet", "--cacheonly", "check-update"];
        runner.exit("dnf", &list, 0, "", "");
        let home = tempfile::tempdir().expect("tempdir");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../hypsicare-inventory/tests/fixtures/amd-desktop-nvidia");
        let answers = Arc::new(PackageAnswers::new(runner.clone()));
        let p = LiveHardwareProvider::sharing(
            SysRoot::new(fixture),
            Paths::under(home.path()),
            Arc::clone(&answers),
            false,
        );
        let asked = || {
            answers.run(&CommandSpec::new("dnf", list)).expect("an answer");
            runner.calls().iter().filter(|c| c[0] == "dnf").count()
        };
        assert_eq!(asked(), 1);
        p.collect(&CancelToken::new()).expect("collect");
        assert!(runner.calls().iter().any(|c| c[0] != "dnf"), "the scan runs its commands through the same runner");
        assert_eq!(asked(), 1, "opening the view uses the answer that is there");
        p.collect(&CancelToken::new()).expect("collect");
        assert_eq!(asked(), 2, "Refresh does not");
    }

    const DMI_TEXT: &str = "Handle 0x0030, DMI type 17, 40 bytes\nMemory Device\n\tSize: 16 GB\n\tLocator: DIMM 1\n\tBank Locator: P0 CHANNEL A\n\tType: DDR4\n\tSpeed: 3200 MT/s\n\tManufacturer: Corsair\n";

    fn argv() -> Vec<String> {
        DMI_UNLOCK_ARGV.iter().map(|s| (*s).to_string()).collect()
    }

    fn live_with(runner: Arc<ScriptedCommandRunner>, helper: bool) -> (LiveHardwareProvider, tempfile::TempDir) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../hypsicare-inventory/tests/fixtures/amd-desktop-nvidia");
        let home = tempfile::tempdir().expect("tempdir");
        let p = LiveHardwareProvider::with_runner(SysRoot::new(fixture), Paths::under(home.path()), runner, helper);
        (p, home)
    }

    #[test]
    fn the_live_unlock_runs_exactly_the_helper_and_the_next_scan_uses_what_it_printed() {
        let runner = Arc::new(ScriptedCommandRunner::new());
        let reply = serde_json::json!({"ok": true, "verb": "dmi-read", "data": DMI_TEXT, "tool": "dmidecode"});
        runner.ok(DMI_UNLOCK_ARGV[0], &DMI_UNLOCK_ARGV[1..], &reply.to_string());
        let (p, _home) = live_with(Arc::clone(&runner), true);
        assert!(p.can_unlock());
        let before = p.collect(&CancelToken::new()).expect("collect");
        assert!(before.sections.memory.modules.is_unavailable(), "no DIMM details without the helper");
        p.unlock(&argv()).expect("unlock");
        let after = p.collect(&CancelToken::new()).expect("collect");
        let modules = after.sections.memory.modules.value().expect("DIMM details after the unlock");
        assert_eq!(modules.len(), 1);
    }

    #[test]
    fn the_live_unlock_refuses_other_commands_a_missing_helper_and_every_helper_failure() {
        let runner = Arc::new(ScriptedCommandRunner::new());
        let (p, _h) = live_with(Arc::clone(&runner), true);
        // any other argv, including a longer or a different one, is never run
        let mut other = argv();
        other[2] = "smart-read".into();
        assert!(p.unlock(&other).is_err());
        let mut longer = argv();
        longer.push("extra".into());
        assert!(p.unlock(&longer).is_err());
        assert!(p.unlock(&["pkexec".into(), "/bin/sh".into(), "-c".into()]).is_err());
        // no helper installed
        let (absent, _h2) = live_with(Arc::new(ScriptedCommandRunner::new()), false);
        let e = absent.unlock(&argv()).expect_err("absent");
        assert_eq!(e.kind, hypsicare_core::Unavailable::ServiceAbsent);
        // the authorization dialog was dismissed (pkexec exit 126, nothing printed)
        let dismissed = Arc::new(ScriptedCommandRunner::new());
        dismissed.exit(DMI_UNLOCK_ARGV[0], &DMI_UNLOCK_ARGV[1..], 126, "", "");
        let (d, _h3) = live_with(dismissed, true);
        assert_eq!(d.unlock(&argv()).expect_err("dismissed").kind, hypsicare_core::Unavailable::PermissionDenied);
        // the helper refused
        let refused = Arc::new(ScriptedCommandRunner::new());
        let reply = serde_json::json!({"ok": false, "verb": "dmi-read", "error": {"code": "tool_missing", "message": "dmidecode is not installed"}});
        refused.exit(DMI_UNLOCK_ARGV[0], &DMI_UNLOCK_ARGV[1..], 6, &reply.to_string(), "");
        let (r, _h4) = live_with(refused, true);
        assert!(r.unlock(&argv()).is_err());
        // garbage and empty data never become memory details
        let garbage = Arc::new(ScriptedCommandRunner::new());
        garbage.ok(DMI_UNLOCK_ARGV[0], &DMI_UNLOCK_ARGV[1..], "not json");
        let (g, _h5) = live_with(garbage, true);
        assert!(g.unlock(&argv()).is_err());
        let empty = Arc::new(ScriptedCommandRunner::new());
        empty.ok(DMI_UNLOCK_ARGV[0], &DMI_UNLOCK_ARGV[1..], r#"{"ok":true,"verb":"dmi-read","data":"  "}"#);
        let (e2, _h6) = live_with(empty, true);
        assert!(e2.unlock(&argv()).is_err());
    }
}
