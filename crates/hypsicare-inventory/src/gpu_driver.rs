//! The parts of the GPU driver block that come from the package manager and the kernel log: the installed
//! version and the repository candidate of the package that owns the driver, and the last driver load and
//! reset events.
//!
//! Everything is read-only, argv-only through the [`CommandRunner`], bounded by timeouts and output caps, and
//! never refreshes anything: the candidate comes from *locally cached* repository metadata
//! (`dnf --cacheonly`, `apt-cache policy`, `pacman -Qu` against the local sync database). Where only a network
//! refresh could answer, the reading is `Unavailable` with that reason. Events come from the kernel messages
//! in the journal (`journalctl`, field match `_TRANSPORT=kernel`), every event with the journal cursor as its
//! origin locator.

use crate::util::TOOL_TIMEOUT;
use hypsicare_core::{CancelToken, CommandRunner, CommandSpec, Event, Missing, Reading, SysRoot, Unavailable};
use hypsicare_sysmgmt::devices::{PackageManager, UpdateStatus, package_versions};
use hypsicare_sysmgmt::events::{
    BootSelector, EventClass, EventQuery, classes_of, event_from_journal_json, journal_args,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::cell::OnceCell;
use std::sync::OnceLock;
use std::time::Duration;

/// Kernel messages read per boot when looking for driver events (the newest ones are kept).
const KERNEL_LINES: usize = 20_000;
/// Capture cap of one `journalctl` run.
const JOURNAL_CAP: usize = 16 * 1024 * 1024;
/// Longest message text kept in an event: a guard against a pathological line, far above any display length.
/// The text is kept whole so that a redactor sees every identifier in it; the display cut happens after redaction
/// (an identifier straddling an earlier cut left a recognisable prefix behind).
const MAX_EVENT_TEXT: usize = 32 * 1024;

/// What kind of driver event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriverEventKind {
    /// The driver module was loaded (a probe or initialisation line of the module).
    ModuleLoad,
    /// A GPU reset, hang, ring timeout, NVIDIA `Xid` or "fallen off the bus".
    Reset,
    /// Not recognised by this version.
    #[serde(other)]
    Unknown,
}

/// One driver load or reset event from the kernel log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverEvent {
    /// Load or reset.
    pub kind: DriverEventKind,
    /// Short label of what happened (`NVIDIA Xid error`, `GPU has fallen off the bus`, `amdgpu GPU reset`, ...).
    pub what: String,
    /// When it was logged (unix milliseconds, UTC).
    pub wall_ms: i64,
    /// The log line (untrusted text, clipped).
    pub message: String,
    /// Kind of the log source it came from (`journal`).
    pub origin_kind: String,
    /// Locator in that source (the journal cursor): feed it back to the source to find the line.
    pub origin_locator: String,
    /// `true` when the event is from the boot before the current one.
    pub previous_boot: bool,
}

/// Package details of the driver.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PackageDetails {
    /// Installed version of the owning package.
    pub(crate) installed: Reading<String>,
    /// Newest version in the cached repository metadata.
    pub(crate) candidate: Reading<String>,
    /// Whether the cached metadata holds a newer version.
    pub(crate) update_available: Reading<bool>,
    /// What the update answer is based on and its caveats.
    pub(crate) note: Reading<String>,
}

impl PackageDetails {
    fn all_unavailable(m: &Missing) -> Self {
        Self {
            installed: Reading::Unavailable(m.clone()),
            candidate: Reading::Unavailable(m.clone()),
            update_available: Reading::Unavailable(m.clone()),
            note: Reading::Unavailable(m.clone()),
        }
    }
}

fn plain_package_chars(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 200
        && !p.starts_with('-')
        && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-' | b'~' | b'^' | b':'))
}

fn manager_of(root: &SysRoot) -> Option<PackageManager> {
    if root.exists("/var/lib/rpm") || root.exists("/usr/lib/sysimage/rpm") {
        Some(PackageManager::Rpm)
    } else if root.exists("/var/lib/dpkg/status") {
        Some(PackageManager::Dpkg)
    } else if root.exists("/var/lib/pacman") {
        Some(PackageManager::Pacman)
    } else {
        None
    }
}

/// Installed version, repository candidate and update state of the package `owner` that owns the driver
/// (as the inventory's package-owner query reported it: an rpm NEVRA, a dpkg or a pacman package name).
pub(crate) fn package_details(
    root: &SysRoot,
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    owner: &Reading<String>,
    owner_basis: crate::gpu::OwnerBasis,
) -> PackageDetails {
    let owner = match owner {
        Reading::Value(o) => o,
        Reading::Unavailable(m) => return PackageDetails::all_unavailable(m),
    };
    if cancel.is_cancelled() {
        return PackageDetails::all_unavailable(&Missing::error("cancelled"));
    }
    let Some(mgr) = manager_of(root) else {
        return PackageDetails::all_unavailable(&Missing::unsupported("no supported package manager database found"));
    };
    if !plain_package_chars(owner) {
        return PackageDetails::all_unavailable(&Missing::error("package name is not a plain package name"));
    }
    // rpm reports a NEVRA and dpkg may qualify the name with the architecture; the version and update
    // queries need the bare name.
    let name = match mgr {
        PackageManager::Dpkg => owner.split(':').next().unwrap_or(owner).to_string(),
        PackageManager::Rpm => match rpm_name(runner, owner) {
            Ok(n) => n,
            Err(m) => return PackageDetails::all_unavailable(&m),
        },
        _ => owner.clone(),
    };
    let v = package_versions(runner, mgr, &name);
    let basis = match mgr {
        PackageManager::Rpm => {
            "dnf --cacheonly check-update (locally cached metadata, may be stale; no refresh was made)"
        }
        PackageManager::Dpkg => {
            "apt-cache policy (locally cached package lists, may be stale; no `apt update` was made)"
        }
        PackageManager::Pacman => "pacman -Qu (local sync database, may be stale; no `pacman -Sy` was made)",
    };
    let (candidate, update_available) = match (&v.update, &v.installed) {
        (Reading::Value(UpdateStatus::Available { version }), _) => {
            (Reading::Value(version.clone()), Reading::Value(true))
        }
        (Reading::Value(UpdateStatus::UpToDate), Reading::Value(i)) => {
            (Reading::Value(i.clone()), Reading::Value(false))
        }
        (Reading::Value(UpdateStatus::UpToDate), Reading::Unavailable(m)) => {
            (Reading::Unavailable(m.clone()), Reading::Value(false))
        }
        (Reading::Unavailable(m), _) => (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
    };
    let mut note = format!("from {basis}");
    if v.is_kernel_package {
        note.push_str("; the owning package is the kernel itself, so an update means a new kernel, not a new driver");
    }
    if owner_basis == crate::gpu::OwnerBasis::DkmsSource {
        note.push_str(
            "; the module is built on this machine, and this package owns the DKMS source it was built from (an update rebuilds the module)",
        );
    }
    PackageDetails { installed: v.installed, candidate, update_available, note: Reading::Value(note) }
}

fn rpm_name(runner: &dyn CommandRunner, nevra: &str) -> Result<String, Missing> {
    let spec = CommandSpec::new("rpm", ["-q", "--queryformat", "%{NAME}\\n", "--", nevra]).timeout(TOOL_TIMEOUT);
    let out = runner.run(&spec)?;
    let name = out.stdout_lossy().lines().next().unwrap_or("").trim().to_string();
    if out.exit.success() && plain_package_chars(&name) {
        Ok(name)
    } else {
        Err(Missing::error("rpm -q did not return the package name"))
    }
}

// ---- kernel log events ---------------------------------------------------------------------------

struct LoadPattern {
    module: &'static str,
    re: &'static str,
}

/// Lines a driver module logs when it is loaded and initialised.
const LOAD_PATTERNS: &[LoadPattern] = &[
    LoadPattern {
        module: "nvidia",
        re: r"NVRM: loading NVIDIA UNIX|nvidia: loading out-of-tree module|nvidia-modeset: Loading NVIDIA",
    },
    LoadPattern { module: "amdgpu", re: r"\[drm\] amdgpu kernel modesetting enabled|\[drm\] Initialized amdgpu" },
    LoadPattern { module: "i915", re: r"\[drm\] Initialized i915|i915 \S+: \[drm\] Finished loading DMC" },
    LoadPattern { module: "xe", re: r"\[drm\] Initialized xe|\bxe \S+: \[drm\] Using GuC firmware" },
    LoadPattern { module: "nouveau", re: r"\[drm\] Initialized nouveau|nouveau \S+: NVIDIA " },
];

fn load_regex(module: &str) -> Option<&'static Regex> {
    static RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    RES.get_or_init(|| LOAD_PATTERNS.iter().filter_map(|p| Regex::new(p.re).ok().map(|r| (p.module, r))).collect())
        .iter()
        .find(|(m, _)| *m == module)
        .map(|(_, r)| r)
}

/// Words that tie a kernel message to a driver module.
fn module_words(module: &str) -> Vec<&'static str> {
    match module {
        "nvidia" | "nvidia_drm" | "nvidia_modeset" => vec!["NVRM", "nvidia"],
        "amdgpu" => vec!["amdgpu"],
        "i915" => vec!["i915"],
        "xe" => vec!["xe "],
        "nouveau" => vec!["nouveau"],
        _ => Vec::new(),
    }
}

/// `dddd:bb:ss` of a PCI address (no function), the form NVIDIA's `Xid (PCI:0000:08:00)` uses.
fn bus_prefix(addr: &str) -> &str {
    addr.rsplit_once('.').map_or(addr, |(a, _)| a)
}

/// Whether `message` is about this GPU: it names the GPU's address, or names the driver and no other GPU's
/// address (on a multi-GPU machine another card's `Xid` is not this card's reset).
fn about_this_gpu(message: &str, module: &str, addr: &str, all_addrs: &[String]) -> bool {
    let lower = message.to_ascii_lowercase();
    let mine = lower.contains(&bus_prefix(addr).to_ascii_lowercase());
    if mine {
        return true;
    }
    let other = all_addrs
        .iter()
        .filter(|a| bus_prefix(a) != bus_prefix(addr))
        .any(|a| lower.contains(&bus_prefix(a).to_ascii_lowercase()));
    if other {
        return false;
    }
    let words = module_words(module);
    words.iter().any(|w| message.contains(w)) || lower.contains(&module.to_ascii_lowercase())
}

fn reset_label(message: &str) -> &'static str {
    if message.contains("Xid") {
        "NVIDIA Xid error"
    } else if message.contains("fallen off the bus") {
        "GPU has fallen off the bus"
    } else if message.contains("ring") && message.contains("timeout") {
        "GPU ring timeout"
    } else if message.contains("amdgpu") {
        "amdgpu GPU reset"
    } else if message.contains("i915") || message.contains("GPU HANG") {
        "i915 GPU hang or reset"
    } else if message.contains("xe ") {
        "xe GPU reset"
    } else {
        "GPU reset"
    }
}

fn clip(s: &str) -> String {
    crate::util::clip(s, MAX_EVENT_TEXT)
}

fn driver_event(e: &Event, kind: DriverEventKind, what: String, previous_boot: bool) -> DriverEvent {
    DriverEvent {
        kind,
        what,
        wall_ms: e.ts.wall_ms,
        message: clip(&e.message),
        origin_kind: e.origin.kind.clone(),
        origin_locator: e.origin.locator.clone(),
        previous_boot,
    }
}

/// The kernel messages of one boot, oldest first.
fn read_kernel_events(
    runner: &dyn CommandRunner,
    cancel: &CancelToken,
    boot: BootSelector,
) -> Result<Vec<Event>, Missing> {
    let q = EventQuery { boot, kernel_only: true, limit: KERNEL_LINES, ..EventQuery::default() };
    let args = journal_args(&q, false)?;
    let spec = CommandSpec::new("journalctl", args)
        .timeout(Duration::from_secs(20))
        .output_cap(JOURNAL_CAP)
        .with_cancel(cancel.clone());
    let out = runner.run(&spec)?;
    if out.cancelled {
        return Err(Missing::error("journalctl cancelled"));
    }
    if out.timed_out {
        return Err(Missing::error("journalctl timed out"));
    }
    if !out.exit.success() {
        let err = out.stderr_lossy();
        let first = err.lines().next().unwrap_or("").trim();
        let kind = if first.to_ascii_lowercase().contains("permission") || first.contains("not seeing messages") {
            Unavailable::PermissionDenied
        } else {
            Unavailable::Error
        };
        return Err(Missing::with_detail(kind, format!("journalctl failed: {}", clip(first))));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<&str> = text.lines().collect();
    if out.stdout_truncated || out.output_incomplete {
        lines.pop(); // the last line may be cut in the middle
    }
    let mut events = Vec::new();
    for l in lines {
        if !l.starts_with('{') {
            continue;
        }
        if let Some(e) = serde_json::from_str::<serde_json::Value>(l).ok().and_then(|v| event_from_journal_json(&v)) {
            events.push(e);
        }
    }
    // journalctl was asked for the newest first (see `journal_args`)
    events.reverse();
    events.sort_by_key(|e| e.ts.wall_ms);
    Ok(events)
}

/// The newest load and reset event of `module` on the GPU at `addr` in `events` (oldest first).
fn pick_events(
    events: &[Event],
    module: &str,
    addr: &str,
    all_addrs: &[String],
    previous_boot: bool,
) -> (Option<DriverEvent>, Option<DriverEvent>) {
    let load_re = load_regex(module);
    let mut load = None;
    let mut reset = None;
    for e in events.iter().rev() {
        if load.is_some() && reset.is_some() {
            break;
        }
        if reset.is_none()
            && classes_of(e).contains(&EventClass::GpuReset)
            && about_this_gpu(&e.message, module, addr, all_addrs)
        {
            reset = Some(driver_event(e, DriverEventKind::Reset, reset_label(&e.message).to_string(), previous_boot));
            continue;
        }
        if load.is_none()
            && let Some(re) = load_re
            && re.is_match(&e.message)
            && about_this_gpu(&e.message, module, addr, all_addrs)
        {
            load = Some(driver_event(e, DriverEventKind::ModuleLoad, format!("{module} module loaded"), previous_boot));
        }
    }
    (load, reset)
}

/// The kernel log of the current and the previous boot, each read at most once per inventory run however many
/// GPUs ask, and only when a GPU with a bound driver asks.
pub(crate) struct KernelLog<'a> {
    runner: &'a dyn CommandRunner,
    cancel: &'a CancelToken,
    current: OnceCell<Result<Vec<Event>, Missing>>,
    previous: OnceCell<Result<Vec<Event>, Missing>>,
}

impl<'a> KernelLog<'a> {
    pub(crate) fn new(runner: &'a dyn CommandRunner, cancel: &'a CancelToken) -> Self {
        Self { runner, cancel, current: OnceCell::new(), previous: OnceCell::new() }
    }

    /// Last module load and last reset of the driver `module` of the GPU at `addr`, from the current boot's
    /// kernel log and, for a reset not found there, the boot before.
    pub(crate) fn driver_events(
        &self,
        module: Option<&str>,
        addr: &str,
        all_addrs: &[String],
    ) -> (Reading<DriverEvent>, Reading<DriverEvent>) {
        let Some(module) = module else {
            let m = Missing::not_present("no kernel driver bound");
            return (Reading::Unavailable(m.clone()), Reading::Unavailable(m));
        };
        let current = self.current.get_or_init(|| read_kernel_events(self.runner, self.cancel, BootSelector::Current));
        let current = match current {
            Ok(e) => e,
            Err(m) => return (Reading::Unavailable(m.clone()), Reading::Unavailable(m.clone())),
        };
        let (load, mut reset) = pick_events(current, module, addr, all_addrs, false);
        if reset.is_none() && !self.cancel.is_cancelled() {
            // A previous boot that cannot be read (no persistent journal) is not an error: the answer then
            // covers this boot only, and the "not found" detail says so.
            let prev =
                self.previous.get_or_init(|| read_kernel_events(self.runner, self.cancel, BootSelector::Previous(1)));
            if let Ok(prev) = prev {
                reset = pick_events(prev, module, addr, all_addrs, true).1;
            }
        }
        let load = load.map_or_else(
            || {
                Reading::missing_with(
                    Unavailable::NotPresent,
                    "no module load line for this driver in the current boot's kernel log (the log may have wrapped, or the driver is built in)",
                )
            },
            Reading::Value,
        );
        let reset = reset.map_or_else(
            || {
                Reading::missing_with(
                    Unavailable::NotPresent,
                    "no GPU reset, hang, Xid or fallen-off-the-bus message in the kernel log of this or the previous boot",
                )
            },
            Reading::Value,
        );
        (load, reset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, EventSource, Severity, Timestamp};

    fn ev(ms: i64, msg: &str) -> Event {
        Event::new(
            Timestamp::new(ms, 0),
            Severity::Error,
            EventSource::Kernel,
            msg,
            EventOrigin::new("journal", format!("s=1;i={ms}")),
        )
    }

    fn addrs() -> Vec<String> {
        vec!["0000:08:00.0".into(), "0000:09:00.0".into()]
    }

    #[test]
    fn the_newest_xid_of_this_gpu_wins_and_another_gpus_xid_is_ignored() {
        let events = vec![
            ev(1, "NVRM: loading NVIDIA UNIX x86_64 Kernel Module  580.76.05"),
            ev(2, "NVRM: Xid (PCI:0000:08:00): 79, pid=1, GPU has fallen off the bus."),
            ev(3, "NVRM: Xid (PCI:0000:09:00): 31, pid=2, Ch 00000010, MMU Fault"),
            ev(4, "NVRM: Xid (PCI:0000:08:00): 13, pid=3, Graphics Exception"),
        ];
        let (load, reset) = pick_events(&events, "nvidia", "0000:08:00.0", &addrs(), false);
        let reset = reset.expect("a reset");
        assert_eq!((reset.wall_ms, reset.what.as_str()), (4, "NVIDIA Xid error"));
        assert_eq!(reset.origin_locator, "s=1;i=4");
        assert_eq!(load.expect("a load").wall_ms, 1);
        let (_, other) = pick_events(&events, "nvidia", "0000:09:00.0", &addrs(), false);
        assert_eq!(other.expect("the other card's own Xid").wall_ms, 3);
    }

    #[test]
    fn amdgpu_i915_and_xe_resets_and_loads_are_recognised() {
        let a = vec![
            ev(10, "[drm] amdgpu kernel modesetting enabled."),
            ev(20, "amdgpu 0000:0c:00.0: amdgpu: GPU reset(2) succeeded!"),
            ev(30, "amdgpu 0000:0c:00.0: amdgpu: ring gfx_0.0.0 timeout, signaled seq=1, emitted seq=3"),
        ];
        let (l, r) = pick_events(&a, "amdgpu", "0000:0c:00.0", &["0000:0c:00.0".into()], false);
        assert_eq!(l.map(|e| e.wall_ms), Some(10));
        assert_eq!(r.as_ref().map(|e| e.wall_ms), Some(30));
        assert_eq!(r.map(|e| e.what), Some("GPU ring timeout".to_string()));
        let i = vec![
            ev(1, "[drm] Initialized i915 1.6.0 for 0000:00:02.0 on minor 0"),
            ev(2, "i915 0000:00:02.0: [drm] GPU HANG: ecode 12:1:85dffffb, in firefox [4242]"),
            ev(3, "i915 0000:00:02.0: [drm] Resetting rcs0 for stopped heartbeat on rcs0"),
        ];
        let (l, r) = pick_events(&i, "i915", "0000:00:02.0", &["0000:00:02.0".into()], false);
        assert_eq!((l.map(|e| e.wall_ms), r.map(|e| e.wall_ms)), (Some(1), Some(3)));
        let x = vec![
            ev(1, "[drm] Initialized xe 1.1.0 for 0000:00:02.0 on minor 1"),
            ev(5, "xe 0000:00:02.0: [drm] Tile0: GT0: reset started"),
            ev(6, "xe 0000:00:02.0: [drm] GT0: Engine reset: engine_class=rcs"),
        ];
        let (l, r) = pick_events(&x, "xe", "0000:00:02.0", &["0000:00:02.0".into()], true);
        assert_eq!(l.map(|e| e.wall_ms), Some(1));
        let r = r.expect("xe reset");
        assert_eq!((r.wall_ms, r.previous_boot), (6, true));
    }

    #[test]
    fn unrelated_kernel_lines_are_no_driver_events() {
        let events = vec![
            ev(1, "usb 1-1: new high-speed USB device number 2 using xhci_hcd"),
            ev(2, "EXT4-fs (sda1): mounted filesystem"),
            ev(3, "nvme nvme0: I/O 5 QID 1 timeout, reset controller"),
        ];
        let (l, r) = pick_events(&events, "amdgpu", "0000:0c:00.0", &["0000:0c:00.0".into()], false);
        assert!(l.is_none() && r.is_none());
    }

    #[test]
    fn hostile_log_text_is_clipped_and_never_panics() {
        let long = format!("NVRM: Xid (PCI:0000:08:00): 79, {}", "x".repeat(100_000));
        let (_, r) = pick_events(&[ev(1, &long)], "nvidia", "0000:08:00.0", &addrs(), false);
        assert!(r.expect("reset").message.chars().count() <= MAX_EVENT_TEXT + 3);
        for junk in ["\u{0}\u{1b}[31m", "\u{fffd}\u{fffd}", "", "NVRM"] {
            let _ = pick_events(&[ev(1, junk)], "nvidia", "0000:08:00.0", &addrs(), false);
        }
    }
}
