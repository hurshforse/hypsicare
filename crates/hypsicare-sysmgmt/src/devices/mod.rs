//! Devices to drivers to modules to firmware.
//!
//! [`DeviceScanner::scan`] walks `/sys/bus/*/devices` and `/sys/class` through a [`hypsicare_core::SysRoot`]
//! and records, for every device, the bound driver, the kernel module behind it, the modalias and the
//! modules that *could* drive it. [`analyze_devices`] then combines that snapshot with events and package
//! information into findings: devices without a driver, failed module loads, firmware load failures, kernel
//! taint, suspected driver conflicts and distribution updates.
//!
//! This module only reports. Every remedy is a [`crate::ProposedChange`] (description plus exact argv); no
//! code here runs anything but read-only queries.

mod analysis;
mod answers;
mod modalias;
mod modinfo;
mod scan;
mod taint;
mod updates;

pub use analysis::{
    DeviceAnalysis, DeviceFinding, DeviceIssueKind, FirmwareObservation, FirmwareOutcome, analyze_devices,
};
pub use answers::{KEEP_ANSWER, KEEP_FAILURE, PackageAnswers};
pub use modalias::{
    AliasIndex, AliasMatch, BlacklistEntry, BlacklistKind, BlacklistSet, glob_match, normalize_module,
    parse_cmdline_blacklist, parse_modprobe_conf,
};
pub use modinfo::{ModInfo, fetch_modinfo, firmware_presence, parse_modinfo};
pub use scan::{DeviceScanOptions, DeviceScanner};
pub use taint::{TAINT_FLAGS, TaintFlag, TaintInfo, taint_letter_meaning};
pub use updates::{
    PackageManager, PackageUpdateInfo, PackageVersions, UpdateStatus, check_package_update, package_versions,
};

use hypsicare_core::Reading;
use serde::{Deserialize, Serialize};

/// A class-device entry (`/sys/class/<class>/<name>`) that belongs to a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassDevice {
    /// Class (`net`, `drm`, `nvme`, `sound`, ...).
    pub class: String,
    /// Name inside the class (`enp5s0`, `card0`).
    pub name: String,
}

/// A module that claims a device's modalias.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleCandidate {
    /// Module name.
    pub module: String,
    /// Built into the kernel.
    pub builtin: bool,
    /// Currently loaded (or built in).
    pub loaded: bool,
    /// The rule that blocks it, if any.
    pub blocked_by: Option<BlacklistEntry>,
}

/// The driver state of one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DriverBinding {
    /// A driver is bound.
    Bound {
        /// Driver name (`/sys/bus/*/drivers/<name>`).
        driver: String,
        /// Kernel module providing it, when the driver is part of one.
        module: Option<String>,
        /// Other modules whose alias also matches this device (empty when none, or when aliases could
        /// not be read). A loaded one that is blacklisted is a suspected conflict.
        #[serde(default)]
        rivals: Vec<ModuleCandidate>,
    },
    /// No driver is bound. `candidates` lists modules whose alias matches (empty if none, or if aliases
    /// could not be read; see `candidates_known`).
    Unbound {
        /// Modules claiming the modalias.
        candidates: Vec<ModuleCandidate>,
        /// `false` when `modules.alias` was unavailable, so an empty list means "unknown".
        candidates_known: bool,
    },
}

/// One device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// Bus (`pci`, `usb`, ...).
    pub bus: String,
    /// Device name on its bus (`0000:0c:00.0`, `1-2:1.0`).
    pub name: String,
    /// Logical sysfs path (`/sys/bus/pci/devices/0000:0c:00.0`).
    pub syspath: String,
    /// `modalias` (or `MODALIAS=` from `uevent`).
    pub modalias: Reading<String>,
    /// Vendor id as printed by the kernel (`1002`), where the bus has one.
    pub vendor_id: Option<String>,
    /// Device/product id (`73bf`).
    pub device_id: Option<String>,
    /// PCI class code (`0x030000`).
    pub class_code: Option<u32>,
    /// Human description (USB product string, ...). Untrusted text.
    pub description: Option<String>,
    /// Class devices hanging off this device.
    pub class_devices: Vec<ClassDevice>,
    /// Driver state.
    pub binding: DriverBinding,
    /// Whether the scanner considers "no driver" meaningful for this device (judged buses/classes only).
    pub judged: bool,
}

/// A loaded or built-in kernel module that matters to the report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModuleRecord {
    /// Module name.
    pub name: String,
    /// Compiled into the kernel (no `initstate`).
    pub builtin: bool,
    /// `/sys/module/<m>/version`.
    pub version: Reading<String>,
    /// `/sys/module/<m>/srcversion`.
    pub srcversion: Reading<String>,
    /// Taint letters this module caused (`/sys/module/<m>/taint`), empty if none.
    pub taint: Reading<String>,
    /// `Some(false)` for out-of-tree modules (from `intree` in modinfo or the `O` taint letter).
    pub in_tree: Reading<bool>,
    /// Devices bound to a driver of this module.
    pub bound_devices: Vec<String>,
    /// `modinfo` data.
    pub info: Reading<ModInfo>,
    /// Declared firmware files present / missing under `/lib/firmware`.
    pub firmware_on_disk: Reading<(usize, usize)>,
}

/// Everything `scan` learned.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceSnapshot {
    /// `/proc/sys/kernel/osrelease`.
    pub kernel_release: Reading<String>,
    /// Decoded `/proc/sys/kernel/tainted`.
    pub taint: Reading<TaintInfo>,
    /// Devices.
    pub devices: Vec<DeviceRecord>,
    /// Modules of interest.
    pub modules: Vec<ModuleRecord>,
    /// Names (underscore-normalised, sorted) of every entry in `/sys/module`: all modules loaded or built in.
    #[serde(default)]
    pub present_modules: Vec<String>,
    /// Blocking rules in effect.
    pub blacklist: BlacklistSet,
    /// Remarks on completeness (caps hit, unreadable directories).
    pub notes: Vec<String>,
}

impl DeviceSnapshot {
    /// `true` if `/sys/module/<name>` exists: the module is loaded or built into the kernel. Unlike
    /// [`DeviceSnapshot::module`], this covers every module, not only the ones behind a bound driver.
    #[must_use]
    pub fn module_present(&self, name: &str) -> bool {
        let n = normalize_module(name);
        self.present_modules.binary_search(&n).is_ok()
    }

    /// Finds a module record by name.
    #[must_use]
    pub fn module(&self, name: &str) -> Option<&ModuleRecord> {
        let n = normalize_module(name);
        self.modules.iter().find(|m| m.name == n)
    }
}
