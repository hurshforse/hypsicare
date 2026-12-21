//! `hypsicare-inventory`: read-only hardware and OS inventory, snapshots and snapshot diff.
//!
//! The crate answers "what is this machine, exactly?" without changing anything and without root:
//!
//! * [`InventoryCollector`] reads kernel interfaces through a [`SysRoot`] (so tests use fixture trees)
//!   and optional tools (`dmidecode`, `nvidia-smi`, `vulkaninfo`, `ethtool`, `fwupdmgr`, `modinfo`, the
//!   package manager) through a [`CommandRunner`] (so tests use scripted outputs).
//! * Every leaf of the typed model is a [`Reading`]: a missing value is a typed reason
//!   (`PermissionDenied`, `ServiceAbsent`, `NotPresent`, ...), never a zero.
//! * [`InventorySnapshot`] bundles the sections with a schema version, timestamp and host identity;
//!   it serialises to JSON, converts to the store's [`Opaque`], and is saved,
//!   loaded and listed under the `snapshots/` directory of [`Paths`](hypsicare_core::Paths)
//!   ([`snapshot`]).
//! * [`diff::diff`] compares two snapshots into stable, human-readable [`diff::Change`]s, ignoring
//!   volatile counters and live link speeds and classifying notable changes (BIOS, microcode, kernel,
//!   GPU driver, memory modules, PCI link, drive firmware).
//!
//! # Privilege
//!
//! Nothing here needs root. DIMM details come from `dmidecode`, which does; without root the module list
//! is `PermissionDenied` with a detail that explains how to unlock it (the privileged helper, or
//! [`InventoryOptions::dmidecode_output`] to feed already-obtained text). fwupd is queried only when its
//! daemon is already running: the inventory never starts a service.
//!
//! # Example
//!
//! ```no_run
//! use hypsicare_core::{CancelToken, SysRoot};
//! use hypsicare_inventory::InventoryCollector;
//!
//! let snap = InventoryCollector::new(&SysRoot::real()).snapshot(&CancelToken::new())?;
//! println!("{}", serde_json::to_string_pretty(&snap)?);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![forbid(unsafe_code)]

pub mod board;
pub mod cpu;
pub mod diff;
pub mod drives;
pub mod firmware;
pub mod gpu;
mod gpu_driver;
pub mod ids;
pub mod kernel;
pub mod memory;
pub mod modules;
pub mod network;
pub mod os;
pub mod pci;
pub mod snapshot;
pub mod usb;
mod util;

pub use board::{Bios, Board, FirmwareMode};
pub use cpu::{CacheKind, Cpu, CpuCache, CpuThread, HybridCores};
pub use diff::{Change, ChangeClass, ChangeKind, diff};
pub use drives::{Drive, Transport};
pub use firmware::FirmwareDevice;
pub use gpu::{DriverEvent, DriverEventKind, Gpu, GpuDriver, NvidiaFlavor, VulkanDriver};
pub use kernel::{Kernel, TaintFlag};
pub use memory::{DmiSource, EdacController, EdacDimm, Memory, MemoryModule, SpdDevice, SpdTimings};
pub use modules::KernelModule;
pub use network::{NetAdapter, NetKind};
pub use os::{Display, DisplayServer, Distro, InitSystem, OsInfo};
pub use pci::{PciDevice, PciLink};
pub use snapshot::{SnapshotEntry, SnapshotError, SnapshotMeta, list_snapshots, load_snapshot, save_snapshot};
pub use usb::UsbDevice;

use hypsicare_core::{
    CancelToken, Cancelled, CommandRunner, HostIdent, Opaque, Reading, RealCommandRunner, SysRoot, Timestamp,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Version of the snapshot JSON layout. Bump when a field is removed or changes meaning.
pub const SCHEMA_VERSION: u32 = 1;

/// Schema identifier used for [`Opaque`] payloads in the store (`hypsicare.inventory/<version>`).
pub const SCHEMA_ID: &str = "hypsicare.inventory/1";

/// Every inventory section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sections {
    /// CPU identity, topology, caches, flags.
    pub cpu: Cpu,
    /// RAM totals, DIMMs, EDAC, SPD timings.
    pub memory: Memory,
    /// GPUs with their driver block.
    pub gpus: Reading<Vec<Gpu>>,
    /// All PCI devices with link state.
    pub pci_devices: Reading<Vec<PciDevice>>,
    /// System/baseboard/chassis identity.
    pub board: Board,
    /// BIOS/UEFI identity, boot mode, Secure Boot.
    pub bios: Bios,
    /// fwupd-managed firmware devices.
    pub firmware: Reading<Vec<FirmwareDevice>>,
    /// Block devices.
    pub drives: Reading<Vec<Drive>>,
    /// Hardware network adapters.
    pub network: Reading<Vec<NetAdapter>>,
    /// USB devices.
    pub usb: Reading<Vec<UsbDevice>>,
    /// Kernel release, command line, taint.
    pub kernel: Kernel,
    /// Distribution, display server, init system.
    pub os: OsInfo,
    /// Loaded kernel modules.
    pub modules: Reading<Vec<KernelModule>>,
}

/// One complete inventory, ready to be stored, diffed or shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventorySnapshot {
    /// Layout version ([`SCHEMA_VERSION`] when written by this build).
    pub schema_version: u32,
    /// When the snapshot was taken.
    pub taken_at: Timestamp,
    /// Identity of the machine.
    pub host: HostIdent,
    /// The inventory itself.
    pub sections: Sections,
}

impl InventorySnapshot {
    /// Converts to the store's opaque record payload.
    ///
    /// # Errors
    /// [`SnapshotError::Json`] if serialisation fails (cannot happen for well-formed data).
    pub fn to_opaque(&self) -> Result<Opaque, SnapshotError> {
        Ok(Opaque::new(SCHEMA_ID, serde_json::to_value(self)?))
    }

    /// Rebuilds a snapshot from a stored opaque payload.
    ///
    /// # Errors
    /// [`SnapshotError::Schema`] for a foreign schema id or a newer layout, [`SnapshotError::Json`] for a
    /// payload that does not decode.
    pub fn from_opaque(opaque: &Opaque) -> Result<Self, SnapshotError> {
        if !opaque.schema.starts_with("hypsicare.inventory/") {
            return Err(SnapshotError::Schema(format!("not an inventory payload: {:?}", opaque.schema)));
        }
        Self::from_value(opaque.json.clone())
    }

    /// Decodes from a JSON value, enforcing the schema version.
    ///
    /// # Errors
    /// See [`InventorySnapshot::from_opaque`].
    pub fn from_value(value: serde_json::Value) -> Result<Self, SnapshotError> {
        let found = value.get("schema_version").and_then(serde_json::Value::as_u64);
        match found {
            Some(v) if v > u64::from(SCHEMA_VERSION) => {
                return Err(SnapshotError::Schema(format!(
                    "snapshot schema {v} is newer than this build understands ({SCHEMA_VERSION})"
                )));
            }
            None => return Err(SnapshotError::Schema("missing schema_version".into())),
            Some(_) => {}
        }
        Ok(serde_json::from_value(value)?)
    }

    /// Serialises to pretty JSON.
    ///
    /// # Errors
    /// [`SnapshotError::Json`] if serialisation fails.
    pub fn to_json_pretty(&self) -> Result<String, SnapshotError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Parses JSON text.
    ///
    /// # Errors
    /// See [`InventorySnapshot::from_opaque`].
    pub fn from_json_str(text: &str) -> Result<Self, SnapshotError> {
        Self::from_value(serde_json::from_str(text)?)
    }

    /// Stable identifier of this snapshot (`YYYYMMDDTHHMMSSZ-xxxxxxxx`), also its file stem.
    #[must_use]
    pub fn id(&self) -> String {
        snapshot::snapshot_id(&self.taken_at)
    }

    /// Compares with a later snapshot; see [`diff::diff`].
    #[must_use]
    pub fn diff_to(&self, later: &Self) -> Vec<Change> {
        diff::diff(self, later)
    }
}

/// Environment lookup used for display-server detection.
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Knobs for [`InventoryCollector`].
#[derive(Clone)]
pub struct InventoryOptions {
    /// Where DIMM details come from (default: run `dmidecode -t memory`).
    pub dmi: DmiSource,
    /// Query fwupd (only ever when its daemon already runs). Default `true`.
    pub query_fwupd: bool,
    env: EnvLookup,
}

impl std::fmt::Debug for InventoryOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InventoryOptions")
            .field("dmi", &"..")
            .field("query_fwupd", &self.query_fwupd)
            .finish_non_exhaustive()
    }
}

impl Default for InventoryOptions {
    fn default() -> Self {
        Self { dmi: DmiSource::default(), query_fwupd: true, env: Arc::new(|k: &str| std::env::var(k).ok()) }
    }
}

impl InventoryOptions {
    /// Supplies `dmidecode -t memory` output obtained elsewhere (for example through the privileged
    /// helper), so no command is run.
    #[must_use]
    pub fn dmidecode_output(mut self, text: impl Into<String>) -> Self {
        self.dmi = DmiSource::Text(text.into());
        self
    }

    /// Replaces the command used for DIMM details (for example a helper wrapper that prints
    /// `dmidecode -t memory` text).
    #[must_use]
    pub fn dmidecode_command(mut self, program: impl Into<String>, args: Vec<String>) -> Self {
        self.dmi = DmiSource::Command { program: program.into(), args };
        self
    }

    /// Replaces the environment lookup (default: the process environment).
    #[must_use]
    pub fn with_env(mut self, env: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        self.env = Arc::new(env);
        self
    }

    /// Turns the fwupd query on or off.
    #[must_use]
    pub fn query_fwupd(mut self, on: bool) -> Self {
        self.query_fwupd = on;
        self
    }
}

/// Collects inventory snapshots.
pub struct InventoryCollector {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    options: InventoryOptions,
}

impl InventoryCollector {
    /// A collector over `root` that runs real tools (argv only, bounded by timeouts).
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self { root: root.clone(), runner: Arc::new(RealCommandRunner::new()), options: InventoryOptions::default() }
    }

    /// Replaces the command runner (tests pass a `ScriptedCommandRunner`).
    #[must_use]
    pub fn with_runner(mut self, runner: Arc<dyn CommandRunner>) -> Self {
        self.runner = runner;
        self
    }

    /// Replaces the options.
    #[must_use]
    pub fn with_options(mut self, options: InventoryOptions) -> Self {
        self.options = options;
        self
    }

    /// Takes a snapshot stamped with the current time.
    ///
    /// # Errors
    /// [`Cancelled`] if `cancel` fires; sections are checked between steps and inside long loops.
    pub fn snapshot(&self, cancel: &CancelToken) -> Result<InventorySnapshot, Cancelled> {
        self.snapshot_at(Timestamp::now(), cancel)
    }

    /// Takes a snapshot with an explicit timestamp (deterministic output for tests).
    ///
    /// # Errors
    /// [`Cancelled`] if `cancel` fires.
    pub fn snapshot_at(&self, taken_at: Timestamp, cancel: &CancelToken) -> Result<InventorySnapshot, Cancelled> {
        Ok(InventorySnapshot {
            schema_version: SCHEMA_VERSION,
            taken_at,
            host: HostIdent::detect(&self.root),
            sections: self.sections(cancel)?,
        })
    }

    /// Collects the sections only.
    ///
    /// # Errors
    /// [`Cancelled`] if `cancel` fires.
    pub fn sections(&self, cancel: &CancelToken) -> Result<Sections, Cancelled> {
        let (root, runner) = (&self.root, self.runner.as_ref());
        let env = |k: &str| (self.options.env)(k);
        cancel.check()?;
        let cpu = cpu::collect(root, cancel)?;
        let memory = memory::collect(root, runner, &self.options.dmi, cancel)?;
        let pci_devices = pci::collect(root, cancel)?;
        let gpus = gpu::collect(root, runner, &pci_devices, cancel)?;
        let board = board::collect_board(root);
        let bios = board::collect_bios(root);
        let firmware = firmware::collect(root, runner, self.options.query_fwupd, cancel)?;
        let drives = drives::collect(root, cancel)?;
        let network = network::collect(root, runner, cancel)?;
        let usb = usb::collect(root, cancel)?;
        let kernel = kernel::collect(root);
        cancel.check()?;
        let os = os::collect(root, &env);
        let modules = modules::collect(root, cancel)?;
        Ok(Sections {
            cpu,
            memory,
            gpus,
            pci_devices,
            board,
            bios,
            firmware,
            drives,
            network,
            usb,
            kernel,
            os,
            modules,
        })
    }
}
