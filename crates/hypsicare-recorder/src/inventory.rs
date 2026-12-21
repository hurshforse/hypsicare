//! Inventory snapshots: one at session start, another whenever a cheap fingerprint of the machine changes.

use crate::live::Emitter;
use crate::status::InventoryStatus;
use crate::writer::recorder_event;
use hypsicare_core::{CancelToken, CommandRunner, Opaque, Reading, Record, Severity, SysRoot, Timestamp};
use hypsicare_inventory::InventoryCollector;
use parking_lot::Mutex;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

/// Where inventory snapshots come from; replaceable in tests.
pub trait InventoryProvider: Send + Sync {
    /// A cheap digest of the things an inventory records (kernel, modules, devices, firmware versions).
    /// `None` when it cannot be computed (then no change is ever assumed).
    fn fingerprint(&self) -> Option<u64>;

    /// Takes a full snapshot.
    ///
    /// # Errors
    /// A description of why no snapshot could be taken (including cancellation).
    fn snapshot(&self, cancel: &CancelToken) -> Result<Opaque, String>;
}

/// The real provider: `hypsicare-inventory` through a [`SysRoot`] and a command runner.
pub struct SystemInventory {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
}

impl SystemInventory {
    /// A provider reading `root` and running tools through `runner`.
    #[must_use]
    pub fn new(root: SysRoot, runner: Arc<dyn CommandRunner>) -> Self {
        Self { root, runner }
    }
}

const FINGERPRINT_FILES: [&str; 6] = [
    "/proc/version",
    "/proc/cmdline",
    "/proc/modules",
    "/proc/sys/kernel/tainted",
    "/sys/class/dmi/id/bios_version",
    "/proc/driver/nvidia/version",
];
const FINGERPRINT_DIRS: [&str; 5] =
    ["/sys/bus/pci/devices", "/sys/block", "/sys/class/net", "/sys/bus/usb/devices", "/sys/firmware/efi"];

impl InventoryProvider for SystemInventory {
    fn fingerprint(&self) -> Option<u64> {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut any = false;
        for f in FINGERPRINT_FILES {
            if let Reading::Value(text) = self.root.read_to_string(f) {
                any = true;
                f.hash(&mut h);
                // The module list changes its use counts all the time: only names count.
                if f == "/proc/modules" {
                    let mut names: Vec<&str> = text.lines().filter_map(|l| l.split_whitespace().next()).collect();
                    names.sort_unstable();
                    names.hash(&mut h);
                } else {
                    text.hash(&mut h);
                }
            }
        }
        for d in FINGERPRINT_DIRS {
            if let Reading::Value(mut names) = self.root.list_dir(d) {
                any = true;
                names.sort_unstable();
                d.hash(&mut h);
                names.hash(&mut h);
            }
        }
        any.then(|| h.finish())
    }

    fn snapshot(&self, cancel: &CancelToken) -> Result<Opaque, String> {
        let snap = InventoryCollector::new(&self.root)
            .with_runner(Arc::clone(&self.runner))
            .snapshot(cancel)
            .map_err(|_| "inventory snapshot cancelled".to_string())?;
        snap.to_opaque().map_err(|e| e.to_string())
    }
}

/// Thread body.
pub(crate) fn run_inventory(
    provider: &Arc<dyn InventoryProvider>,
    emitter: &Emitter,
    cancel: &CancelToken,
    check_every: Option<Duration>,
    status: &Mutex<InventoryStatus>,
    clock: &Arc<dyn crate::clock::Clock>,
) {
    let mut last_fp = provider.fingerprint();
    take(provider, emitter, cancel, status, clock, "session start");
    let Some(every) = check_every else { return };
    while !cancel.sleep(every) {
        let fp = provider.fingerprint();
        if fp.is_some() && fp != last_fp {
            last_fp = fp;
            take(provider, emitter, cancel, status, clock, "the machine's fingerprint changed");
        }
    }
}

fn take(
    provider: &Arc<dyn InventoryProvider>,
    emitter: &Emitter,
    cancel: &CancelToken,
    status: &Mutex<InventoryStatus>,
    clock: &Arc<dyn crate::clock::Clock>,
    why: &str,
) {
    if cancel.is_cancelled() {
        return;
    }
    let ts: Timestamp = clock.read().ts;
    match provider.snapshot(cancel) {
        Ok(opaque) => {
            if emitter.record(Record::Inventory(opaque)) {
                let mut s = status.lock();
                s.snapshots += 1;
                s.last = Reading::Value(ts);
                s.last_error = None;
            }
        }
        Err(e) => {
            if cancel.is_cancelled() {
                return;
            }
            status.lock().last_error = Some(e.clone());
            let ev = recorder_event(
                ts,
                Severity::Notice,
                format!("inventory snapshot ({why}) failed: {e}; the recording has no inventory for this point"),
                "inventory:failed",
            );
            emitter.record(Record::Event(ev));
        }
    }
}
