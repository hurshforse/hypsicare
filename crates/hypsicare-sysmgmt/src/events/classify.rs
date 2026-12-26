//! Data-driven event classifier.
//!
//! The pattern table is plain data ([`PatternSpec`], serde-enabled) so it can be extended or replaced
//! without touching code; [`builtin_specs`] is the table that ships. Matching uses the `regex` crate
//! (linear time, so a 1 MB hostile line cannot cause catastrophic backtracking) and the text that is
//! matched is only ever *read*: it is never interpolated into anything.
//!
//! Every pattern is its own `Regex`, not a member of one `RegexSet`: each then skips a line that lacks its
//! literal text with a plain substring search. A set of this table has Unicode word boundaries and classes that
//! rule out both that search and the fast automaton, and was about a hundred times slower on a real journal.
//!
//! [`EventClass`] is finer grained than `hypsicare_core::EventTag`. Classes that have a core tag are
//! mapped by [`EventClass::core_tag`]; the others (`NetLinkUp`, `FirmwareLoadFailure`, `UsbDisconnect`,
//! `ModuleLoadFailure`, `KernelTaint`) cannot be expressed in the persisted tag set yet, so callers that
//! need them re-run the classifier (it is cheap) instead of reading `Event::tags`.

use crate::common::MAX_MESSAGE_BYTES;
use hypsicare_core::{Event, EventSource, EventTag};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// Fine-grained event category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EventClass {
    /// Out-of-memory kill (kernel OOM killer, systemd-oomd, earlyoom, cgroup OOM).
    OomKill,
    /// GPU reset, ring timeout, hang or Xid.
    GpuReset,
    /// Storage command timeout, controller reset, ATA link reset.
    StorageTimeout,
    /// Block-layer I/O error.
    StorageIoError,
    /// Thermal throttling or critical temperature.
    Thermal,
    /// Machine check exception / hardware error record.
    Mce,
    /// PCIe Advanced Error Reporting / DPC.
    PcieAer,
    /// EDAC corrected or uncorrected memory error.
    Edac,
    /// Soft/hard lockup, RCU stall, hung task.
    Lockup,
    /// Kernel `WARNING`/`BUG`.
    KernelWarn,
    /// Kernel oops or panic.
    KernelOops,
    /// Process crash (segfault, core dump).
    Crash,
    /// A systemd unit failed.
    UnitFailed,
    /// Network link went down (or wireless disassociation).
    NetLinkDown,
    /// Network link came up.
    NetLinkUp,
    /// A driver or device reset itself.
    DriverReset,
    /// A firmware file could not be loaded.
    FirmwareLoadFailure,
    /// USB disconnect or enumeration failure.
    UsbDisconnect,
    /// A kernel module failed to load.
    ModuleLoadFailure,
    /// Kernel was tainted (out-of-tree, unsigned, proprietary module).
    KernelTaint,
    /// Filesystem error or forced read-only remount.
    FilesystemError,
    /// Hardware or software watchdog fired.
    Watchdog,
}

impl EventClass {
    /// Every class, in declaration order.
    pub const ALL: [EventClass; 22] = [
        Self::OomKill,
        Self::GpuReset,
        Self::StorageTimeout,
        Self::StorageIoError,
        Self::Thermal,
        Self::Mce,
        Self::PcieAer,
        Self::Edac,
        Self::Lockup,
        Self::KernelWarn,
        Self::KernelOops,
        Self::Crash,
        Self::UnitFailed,
        Self::NetLinkDown,
        Self::NetLinkUp,
        Self::DriverReset,
        Self::FirmwareLoadFailure,
        Self::UsbDisconnect,
        Self::ModuleLoadFailure,
        Self::KernelTaint,
        Self::FilesystemError,
        Self::Watchdog,
    ];

    /// The persisted `hypsicare_core::EventTag` for this class, if the core tag set has one.
    #[must_use]
    pub fn core_tag(self) -> Option<EventTag> {
        Some(match self {
            Self::OomKill => EventTag::Oom,
            Self::GpuReset => EventTag::GpuReset,
            Self::StorageTimeout | Self::StorageIoError => EventTag::StorageTimeout,
            Self::Thermal => EventTag::Thermal,
            Self::Mce => EventTag::Mce,
            Self::PcieAer => EventTag::PcieAer,
            Self::Edac => EventTag::Edac,
            Self::Lockup => EventTag::Lockup,
            Self::KernelWarn => EventTag::KernelWarn,
            Self::KernelOops => EventTag::Panic,
            Self::Crash => EventTag::Crash,
            Self::UnitFailed => EventTag::UnitFailed,
            Self::NetLinkDown => EventTag::NetLinkDown,
            Self::DriverReset => EventTag::DriverReset,
            Self::FilesystemError => EventTag::FilesystemError,
            Self::Watchdog => EventTag::Watchdog,
            Self::NetLinkUp
            | Self::FirmwareLoadFailure
            | Self::UsbDisconnect
            | Self::ModuleLoadFailure
            | Self::KernelTaint => return None,
        })
    }

    /// Stable lowercase identifier (used in finding ids and corpus files).
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::OomKill => "oom-kill",
            Self::GpuReset => "gpu-reset",
            Self::StorageTimeout => "storage-timeout",
            Self::StorageIoError => "storage-io-error",
            Self::Thermal => "thermal",
            Self::Mce => "mce",
            Self::PcieAer => "pcie-aer",
            Self::Edac => "edac",
            Self::Lockup => "lockup",
            Self::KernelWarn => "kernel-warn",
            Self::KernelOops => "kernel-oops",
            Self::Crash => "crash",
            Self::UnitFailed => "unit-failed",
            Self::NetLinkDown => "net-link-down",
            Self::NetLinkUp => "net-link-up",
            Self::DriverReset => "driver-reset",
            Self::FirmwareLoadFailure => "firmware-load-failure",
            Self::UsbDisconnect => "usb-disconnect",
            Self::ModuleLoadFailure => "module-load-failure",
            Self::KernelTaint => "kernel-taint",
            Self::FilesystemError => "filesystem-error",
            Self::Watchdog => "watchdog",
        }
    }

    /// Parses [`EventClass::id`].
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }
}

/// Which events a pattern may apply to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Scope {
    /// Any event.
    Any,
    /// Only events whose provenance is the kernel (`EventSource::Kernel`; never the self-declared name).
    Kernel,
    /// Only events whose provenance is the service manager (`EventSource::Service`, i.e. PID 1).
    Systemd,
}

/// One row of the pattern table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatternSpec {
    /// Stable pattern id (reported with every match).
    pub id: String,
    /// Class assigned on a match.
    pub class: EventClass,
    /// Where the pattern applies.
    pub scope: Scope,
    /// Rust `regex` syntax, matched anywhere in the message.
    pub regex: String,
    /// If this regex also matches, the pattern is vetoed (benign lookalikes).
    pub unless: Option<String>,
}

/// The facts about an event the classifier looks at.
#[derive(Debug, Clone, Copy)]
pub struct ClassifyInput<'a> {
    /// The message text (untrusted; only read).
    pub message: &'a str,
    /// Process or syslog identifier, if known.
    pub process: Option<&'a str>,
    /// `true` only if the message provably came from the kernel (journal `_TRANSPORT=kernel`,
    /// `/dev/kmsg` facility 0, pstore, `dmesg`). A syslog identifier of `kernel` proves nothing.
    pub kernel: bool,
    /// `true` only if the message provably came from the service manager (journal `_PID=1`).
    /// A syslog identifier of `systemd` proves nothing.
    pub systemd: bool,
}

impl<'a> ClassifyInput<'a> {
    /// Input for an [`Event`].
    #[must_use]
    pub fn of(e: &'a Event) -> Self {
        let process = e.process.as_deref().or(e.component.as_deref());
        // Trust comes from `Event::source`, which readers set only from unforgeable metadata
        // (`_TRANSPORT`, `_PID`, kmsg facility, file kind). The self-declared process name is
        // attacker-controlled (`logger -t kernel`) and is never used for scoping.
        Self {
            message: &e.message,
            process,
            kernel: e.source == EventSource::Kernel,
            systemd: e.source == EventSource::Service,
        }
    }

    fn in_scope(&self, s: Scope) -> bool {
        match s {
            Scope::Any => true,
            Scope::Kernel => self.kernel,
            Scope::Systemd => self.systemd,
        }
    }
}

/// One classification result.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Classification {
    /// The class.
    pub class: EventClass,
    /// Id of the first pattern that produced it.
    pub pattern: String,
}

struct Compiled {
    spec: PatternSpec,
    regex: Regex,
    unless: Option<Regex>,
}

/// Compiled pattern table.
pub struct Classifier {
    rows: Vec<Compiled>,
}

impl std::fmt::Debug for Classifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Classifier").field("patterns", &self.rows.len()).finish()
    }
}

impl Classifier {
    /// Compiles a pattern table.
    ///
    /// # Errors
    /// The first regex that fails to compile (or exceeds the size limit).
    pub fn new(specs: Vec<PatternSpec>) -> Result<Self, regex::Error> {
        let mut rows = Vec::with_capacity(specs.len());
        for spec in specs {
            let regex = RegexBuilder::new(&spec.regex).size_limit(32 * 1024 * 1024).build()?;
            let unless = spec.unless.as_deref().map(Regex::new).transpose()?;
            rows.push(Compiled { spec, regex, unless });
        }
        Ok(Self { rows })
    }

    /// The shipped table, compiled once per process.
    #[must_use]
    pub fn builtin() -> &'static Classifier {
        static CELL: OnceLock<Classifier> = OnceLock::new();
        CELL.get_or_init(|| {
            // The shipped table is covered by the unit tests, so a failure here is a build-time bug.
            Classifier::new(builtin_specs()).unwrap_or_else(|e| unreachable!("built-in pattern table is invalid: {e}"))
        })
    }

    /// Number of patterns.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// `true` if the table is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Classifies one message. Each class appears at most once, ordered by [`EventClass`] order.
    #[must_use]
    pub fn classify(&self, input: ClassifyInput<'_>) -> Vec<Classification> {
        // Only the head of a huge message is scanned; the cap equals the cap applied to stored messages.
        let text = prefix_on_boundary(input.message, MAX_MESSAGE_BYTES);
        let mut found: Vec<Classification> = Vec::new();
        for row in &self.rows {
            // the cheap questions first: most lines are out of scope for most patterns
            if !input.in_scope(row.spec.scope) || found.iter().any(|c| c.class == row.spec.class) {
                continue;
            }
            if row.regex.is_match(text) && !row.unless.as_ref().is_some_and(|u| u.is_match(text)) {
                found.push(Classification { class: row.spec.class, pattern: row.spec.id.clone() });
            }
        }
        found.sort_by_key(|c| c.class);
        found
    }

    /// Classifies an event.
    #[must_use]
    pub fn classify_event(&self, e: &Event) -> Vec<Classification> {
        self.classify(ClassifyInput::of(e))
    }

    /// Classifies `e` and adds the matching core tags (without duplicates). Returns the full classification.
    pub fn tag_event(&self, e: &mut Event) -> Vec<Classification> {
        let found = self.classify_event(e);
        for c in &found {
            if let Some(t) = c.class.core_tag()
                && !e.tags.contains(&t)
            {
                e.tags.push(t);
            }
        }
        found
    }
}

fn prefix_on_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// Classifies with the built-in table.
#[must_use]
pub fn classify(input: ClassifyInput<'_>) -> Vec<Classification> {
    Classifier::builtin().classify(input)
}

/// Classes of an event under the built-in table.
#[must_use]
pub fn classes_of(e: &Event) -> Vec<EventClass> {
    Classifier::builtin().classify_event(e).into_iter().map(|c| c.class).collect()
}

/// One row of the subject table: `(class, regex with one capture group)`. The first group names what the
/// event is about (the crashing program for [`EventClass::Crash`]), taken from the message because the
/// logging process of a kernel or coredump line is `kernel` or `systemd-coredump`, not the crashing binary.
/// A group named `hex` holds the name as pairs of hexadecimal digits.
const SUBJECT_TABLE: &[(EventClass, &str)] = &[
    // kernel: "gnome-shell[2345]: segfault at 0 ip 00007f... sp ... error 4 in libmutter.so[...]"
    (EventClass::Crash, r"^(.{1,64}?)\[\d+\]: segfault at "),
    // kernel: "traps: foo[1234] general protection fault ip:..."
    (EventClass::Crash, r"\btraps: (.{1,64}?)\[\d+\] (?:general protection fault|trap )"),
    // systemd-coredump: "Process 4242 (Isolated Web Co) of user 1000 dumped core."
    (EventClass::Crash, r"\bProcess \d+ \((.{1,64}?)\) of user \d+ "),
    // audit: "ANOM_ABEND ... comm=\"foo\" exe=..."
    (EventClass::Crash, r#"\bANOM_ABEND\b.*\bcomm="([^"]{1,64})""#),
    // audit writes a name with a space, a quote or a control character without quotes, in hexadecimal:
    // "ANOM_ABEND ... comm=4173796E6320436F6D707574652054 exe=..."
    (EventClass::Crash, r"\bANOM_ABEND\b.*\bcomm=(?<hex>(?:[0-9A-F]{2}){1,64})(?:\s|$)"),
];

/// The text behind pairs of hexadecimal digits, without the zero bytes that pad a kernel name.
fn from_hex(digits: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> =
        (0..digits.len()).step_by(2).map(|i| u8::from_str_radix(digits.get(i..i + 2)?, 16).ok()).collect();
    Some(String::from_utf8_lossy(&bytes?).trim_end_matches('\0').to_string())
}

/// The subject of an event of `class` as named in its `message` (for crashes, the program that crashed),
/// or `None` when no subject pattern matches. Control characters are not removed here: callers that
/// display the value must escape it.
#[must_use]
pub fn subject_of(class: EventClass, message: &str) -> Option<String> {
    static RES: OnceLock<Vec<(EventClass, Regex)>> = OnceLock::new();
    let res =
        RES.get_or_init(|| SUBJECT_TABLE.iter().filter_map(|(c, p)| Regex::new(p).ok().map(|r| (*c, r))).collect());
    let text = prefix_on_boundary(message, 4096);
    res.iter()
        .filter(|(c, _)| *c == class)
        .find_map(|(_, r)| {
            let c = r.captures(text)?;
            match c.name("hex") {
                Some(digits) => from_hex(digits.as_str()),
                None => c.get(1).map(|m| m.as_str().to_string()),
            }
        })
        .filter(|s| !s.trim().is_empty())
}

type Row = (&'static str, EventClass, Scope, &'static str, Option<&'static str>);

use EventClass as C;
use Scope::{Any, Kernel, Systemd};

/// The shipped pattern table as `(id, class, scope, regex, unless)` rows.
#[rustfmt::skip]
const TABLE: &[Row] = &[
    // ---- OOM ---------------------------------------------------------------------------------
    (
        "oom-killed-process",
        C::OomKill,
        Any,
        r"\b(Out of memory|Memory cgroup out of memory): Kill(ed)? process \d+",
        None,
    ),
    ("oom-invoked", C::OomKill, Kernel, r"\binvoked oom-killer: gfp_mask=", None),
    ("oom-kill-summary", C::OomKill, Kernel, r"^oom-kill:constraint=", None),
    ("oom-reaper", C::OomKill, Kernel, r"\boom_reaper: reaped process \d+", None),
    ("oom-killed-generic", C::OomKill, Kernel, r"^Killed process \d+ \(", None),
    ("oom-systemd-oomd", C::OomKill, Any, r"^Killed \S+ due to memory pressure", None),
    ("oom-earlyoom", C::OomKill, Any, r"^sending SIG(TERM|KILL) to process \d+ uid \d+", None),
    (
        "oom-unit",
        C::OomKill,
        Systemd,
        r"killed by the OOM killer|Failed with result 'oom-kill'|Main process exited, code=killed, status=9/KILL.*oom",
        None,
    ),
    (
        "oom-panic",
        C::OomKill,
        Kernel,
        r"Out of memory and no killable processes|Kernel panic - not syncing: Out of memory",
        None,
    ),
    // ---- GPU ---------------------------------------------------------------------------------
    ("gpu-nvidia-xid", C::GpuReset, Kernel, r"\bNVRM: Xid \(", None),
    (
        "gpu-nvidia-fell-off",
        C::GpuReset,
        Kernel,
        r"\bNVRM: GPU at PCI:\S+ has fallen off the bus|GPU has fallen off the bus",
        None,
    ),
    ("gpu-amdgpu-ring-timeout", C::GpuReset, Kernel, r"\bring \S+ timeout\b|amdgpu_job_timedout", None),
    (
        "gpu-amdgpu-reset",
        C::GpuReset,
        Kernel,
        r"\bamdgpu\b.*\b(GPU reset ?(begin|\(\d+\) (succeeded|failed))|GPU reset (succeeded|failed)|MODE[12] reset|VRAM is lost due to GPU reset|GPU is lost)",
        None,
    ),
    ("gpu-amdgpu-reset-bare", C::GpuReset, Kernel, r"\bGPU reset ?(begin|\(\d+\) (succeeded|failed))", None),
    (
        "gpu-i915-hang",
        C::GpuReset,
        Kernel,
        r"\bGPU HANG: ecode|\bResetting (chip|rcs0|bcs0|vcs0|vecs0|ccs0) for (stopped heartbeat|hang|preemption)|\bi915\b.*\bResetting \S+ for ",
        None,
    ),
    ("gpu-xe-reset", C::GpuReset, Kernel, r"\bxe \S+: .*\b(Timedout job|Engine reset|GT\d+: reset)", None),
    (
        "gpu-nouveau-fault",
        C::GpuReset,
        Kernel,
        r"\bnouveau\b.*\b(fifo: .*(killed|timeout)|channel \d+ killed|timeout)",
        None,
    ),
    ("gpu-drm-flip-done", C::GpuReset, Kernel, r"flip_done timed out|\[drm:[^*]{0,100}\] \*ERROR\* .*(hang|timed? ?out)", None),
    // ---- Storage -----------------------------------------------------------------------------
    (
        "storage-nvme-timeout",
        C::StorageTimeout,
        Kernel,
        r"\bnvme\d*(n\d+)?: (I/O .{0,80}?\btimeout\b|controller is down|Device not ready; aborting reset|Abort status|resetting controller|reset controller|Removing after probe failure|controller not ready)",
        None,
    ),
    (
        "storage-ata-error",
        C::StorageTimeout,
        Kernel,
        r"\bata\d+(\.\d+)?: (exception Emask|failed command|hard resetting link|soft resetting link|COMRESET failed|qc timeout|limiting SATA link speed|status: \{ [A-Z ]*ERR|error: \{|SError:|link is slow to respond|reset failed)",
        None,
    ),
    (
        "storage-scsi-timeout",
        C::StorageTimeout,
        Kernel,
        r"\bsd \d+:\d+:\d+:\d+: (\[\w+\] )?(tag#\d+ )?(timing out command|FAILED Result|task abort|Medium access timeout)|\bscsi host\d+: (SCSI bus reset|error handler)|\bsd \d+:\d+:\d+:\d+: .*timing out command",
        None,
    ),
    (
        "storage-io-error",
        C::StorageIoError,
        Kernel,
        r"\b(?:I/O|timeout|critical (?:medium|target|nexus|space allocation)|recoverable transport|protection|kernel resource|device resource|transport|nvme) error, dev \S+, sector \d+|\bBuffer I/O error on dev \S+, logical block \d+|\bnvme\d+(?:n\d+)?: [A-Za-z][\w /]*\(0x[0-9a-f]+\) @ LBA \d+, \d+ blocks, .*\(sct 0x[0-9a-f]+ / sc 0x[0-9a-f]+\)|\bsd \d+:\d+:\d+:\d+: \[\w+\] (?:tag#\d+ )?Sense Key : (?:Medium|Hardware) Error\b",
        None,
    ),
    (
        "storage-usb-mass",
        C::StorageTimeout,
        Kernel,
        r"\busb-storage \S+: .*(reset|timeout)|\bsd \d+:\d+:\d+:\d+: \[\w+\] .*Unit Not Ready",
        None,
    ),
    (
        "storage-mdraid",
        C::StorageIoError,
        Kernel,
        r"\bmd/raid\d+:\S*: Disk failure on \S+, disabling device|\bmd: super_written gets error=",
        None,
    ),
    // ---- Filesystems ---------------------------------------------------------------------------
    (
        "fs-ext4-error",
        C::FilesystemError,
        Kernel,
        r"\bEXT4-fs (error|warning) \(device \S+\)|\bEXT4-fs \(\S+\): (Remounting filesystem read-only|error count since last fsck)|\bAborting journal on device \S+|\bJBD2: (Detected IO errors|I/O error)",
        None,
    ),
    (
        "fs-xfs-error",
        C::FilesystemError,
        Kernel,
        r"\bXFS \(\S+\): (Metadata (corruption|I/O error)|Corruption detected|Filesystem has been shut down|log I/O error|xfs_\w+: .*(corrupt|error))|\bXFS \(\S+\): Internal error",
        None,
    ),
    (
        "fs-btrfs-error",
        C::FilesystemError,
        Kernel,
        r"\bBTRFS (error|critical)\b|\bBTRFS: error\b|\bBTRFS .*: bdev \S+ errs: wr \d+, rd \d+, flush \d+, corrupt [1-9]|\bBTRFS .*: bdev \S+ errs: wr [1-9]|\bBTRFS .*: bdev \S+ errs: wr \d+, rd [1-9]",
        None,
    ),
    (
        "fs-generic-ro",
        C::FilesystemError,
        Kernel,
        r"(?i)\bremounting filesystem read-only\b|\bfilesystem (has been )?remounted read-only\b|\bF2FS-fs \(\S+\): .*(error|corrupt)|\bNTFS-fs error\b|\bntfs3\(\S+\): .*(error|corrupt)",
        None,
    ),
    (
        "fs-fsck-failed",
        C::FilesystemError,
        Systemd,
        r"^Failed to start File System Check on",
        None,
    ),
    // ---- Thermal -----------------------------------------------------------------------------
    (
        "thermal-throttle",
        C::Thermal,
        Kernel,
        r"\b(Core|Package) temperature above threshold, cpu clock throttled|\bCPU\d* temperature above threshold|\btemperature above threshold, cpu clock throttled",
        None,
    ),
    (
        "thermal-critical",
        C::Thermal,
        Any,
        r"(?i)\bcritical temperature reached\b|\bthermal_zone\d+: (critical|hot) temperature|Temperature above critical|shutting down due to (over)?temperature",
        None,
    ),
    (
        "thermal-gpu",
        C::Thermal,
        Kernel,
        r"\b(amdgpu|nvidia|NVRM|i915|nouveau)\b.*\b(thermal (throttl|slowdown|shutdown)|over-?temperature|overheat)",
        None,
    ),
    (
        "thermal-userspace",
        C::Thermal,
        Any,
        r"\bCritical threshold reached on zone \d+|\bCPU is too hot\b",
        None,
    ),
    ("thermal-battery", C::Thermal, Kernel, r"\bpower_supply \S+: .*(overheat|temp.*(critical|high))", None),
    // ---- MCE ---------------------------------------------------------------------------------
    ("mce-hardware-error", C::Mce, Any, r"\[Hardware Error\]", None),
    (
        "mce-events-logged",
        C::Mce,
        Kernel,
        r"\bmce: .*(Machine check events logged|Uncorrected hardware memory error|CMCI storm|Corrected hardware memory error)|\bMCE: Killing \S+:\d+ due to hardware memory corruption",
        None,
    ),
    (
        "mce-exception",
        C::Mce,
        Kernel,
        r"\bMachine check: |\bmce: CPU \d+: Machine Check|\bFatal machine check|\bMachine Check Exception\b|Memory failure: 0x[0-9a-f]+: ",
        None,
    ),
    // ---- PCIe AER ------------------------------------------------------------------------------
    (
        "aer-message",
        C::PcieAer,
        Any,
        r"\bAER: ",
        Some(r"AER: enabled with IRQ|AER: .*(Capability|capability) (enabled|disabled)|\bAER: Unable to find"),
    ),
    (
        "aer-bus-error",
        C::PcieAer,
        Any,
        r"\bPCIe Bus Error: severity=|\bpcieport \S+: DPC: (containment event|RP PIO)|\bDPC: .*error",
        None,
    ),
    ("aer-ghes", C::PcieAer, Any, r"section_type: PCIe error|\bpcieaer: ", None),
    // ---- EDAC --------------------------------------------------------------------------------
    (
        "edac-error",
        C::Edac,
        Kernel,
        r"\bEDAC [\w\- ]*MC\d+: \d+ (CE|UE)\b|\bEDAC [\w\-]+ MC\d+: HANDLING MCE MEMORY ERROR|\bEDAC MC\d+: [^ ]*(CE|UE) (memory|PCI)",
        None,
    ),
    ("edac-ghes", C::Edac, Any, r"\bEDAC (DEVICE|PCI)\d+: .*\b(CE|UE)\b|\bghes_edac: ", None),
    // ---- Lockups -----------------------------------------------------------------------------
    ("lockup-soft", C::Lockup, Kernel, r"\bBUG: soft lockup - CPU#\d+ stuck for \d+s", None),
    (
        "lockup-hard",
        C::Lockup,
        Kernel,
        r"\bWatchdog detected hard LOCKUP on cpu \d+|\bNMI watchdog: .*hard LOCKUP",
        None,
    ),
    (
        "lockup-rcu",
        C::Lockup,
        Kernel,
        r"\brcu(_\w+)?: INFO: rcu_\w+ (self-detected stall|detected stalls?) on CPU|\brcu_\w+ kthread (starved|timer wakeup)|\bINFO: rcu_\w+ (self-detected stall|detected stalls)|\brcu: .*(kthread starved|stall)",
        None,
    ),
    (
        "lockup-hung-task",
        C::Lockup,
        Kernel,
        r"\bINFO: task \S+:\d+ blocked for more than \d+ seconds|\bhung_task_timeout_secs\b|\bhung_task: blocked tasks|\bKernel panic - not syncing: (softlockup|hung_task)",
        None,
    ),
    (
        "lockup-sched",
        C::Lockup,
        Kernel,
        r"\bBUG: workqueue lockup - pool",
        None,
    ),
    // ---- Kernel warn / oops / panic --------------------------------------------------------------
    ("kwarn-cut-here", C::KernelWarn, Kernel, r"\[ cut here \]", None),
    (
        "kwarn-warning-cpu",
        C::KernelWarn,
        Kernel,
        r"\bWARNING: CPU: \d+ PID: \d+|\bWARNING: (possible (circular|recursive) locking dependency|suspicious RCU usage|bad unlock balance|lock held when returning|inconsistent lock state)",
        None,
    ),
    (
        "kwarn-bug",
        C::KernelWarn,
        Kernel,
        r"^BUG: (unable to handle|kernel NULL pointer|Bad page|Bad page state|KASAN|KFENCE|sleeping function called|scheduling while atomic|using smp_processor_id|spinlock)|\bkernel BUG at \S+:\d+",
        None,
    ),
    (
        "koops-oops",
        C::KernelOops,
        Kernel,
        r"^Oops(: |\[#\d+\])|\bOops: [0-9a-fA-F]{4} \[#\d+\]|\bgeneral protection fault, (probably for non-canonical address|maybe for address)|\binvalid opcode: [0-9a-fA-F]{4} \[#\d+\]|\bdouble fault: [0-9a-fA-F]{4} \[#\d+\]",
        None,
    ),
    (
        "koops-panic",
        C::KernelOops,
        Kernel,
        r"\bKernel panic - not syncing\b|---\[ end Kernel panic|\bAttempted to kill init!|\bnote: \S+\[\d+\] exited with (irqs disabled|preempt_count)",
        None,
    ),
    // ---- Crashes (a program name can hold spaces: "Isolated Web Co") ---------------------------
    (
        "crash-segfault",
        C::Crash,
        Kernel,
        r"\bsegfault at [0-9a-f]+ ip [0-9a-f]+ sp [0-9a-f]+ error \d+|\btraps: .{1,64}?\[\d+\] (general protection fault|trap (int3|invalid opcode|divide error))",
        None,
    ),
    (
        "crash-coredump",
        C::Crash,
        Any,
        r"\bProcess \d+ \(.{1,64}?\) of user \d+ (dumped core|terminated abnormally with signal \d+/\w+)",
        None,
    ),
    (
        "crash-shell",
        C::Crash,
        Any,
        r"\bSegmentation fault \(core dumped\)|\bAborted \(core dumped\)|\bBus error \(core dumped\)",
        None,
    ),
    (
        "crash-systemd-dumped",
        C::Crash,
        Systemd,
        r"Main process exited, code=dumped, status=\d+/\w+|Process \d+ \(.{1,64}?\) of user \d+ dumped core",
        None,
    ),
    ("crash-audit-abend", C::Crash, Any, r"\bANOM_ABEND\b|\btype=1701 audit\(", None),
    // ---- Units -------------------------------------------------------------------------------
    (
        "unit-failed-result",
        C::UnitFailed,
        Systemd,
        r"\S+\.(service|socket|mount|timer|target|path|swap|automount|scope): (Failed with result '[^']+'|Failed to run '\w+' task|Failed at step \w+ spawning|Start request repeated too quickly|Main process exited, code=exited, status=(?:[1-9]\d*)/\w+|Job \S+ failed with result)",
        None,
    ),
    (
        "unit-failed-start",
        C::UnitFailed,
        Systemd,
        r"^(Failed to (start|mount|activate|listen on|stop|reload) .+\.$|Dependency failed for .+\.$|Timed out waiting for device )",
        None,
    ),
    ("unit-failed-old", C::UnitFailed, Systemd, r"\bUnit \S+ entered failed state\b|\bentered failed state\.$", None),
    (
        "unit-failed-emergency",
        C::UnitFailed,
        Systemd,
        r"^(Starting|Started) Emergency Shell|You are in emergency mode",
        None,
    ),
    // ---- Network ---------------------------------------------------------------------------
    (
        "net-link-down",
        C::NetLinkDown,
        Any,
        r"\b(NIC )?Link is Down\b|\bLost carrier\b|\bcarrier: link disconnected|\bphy\d*: .*link (is )?down\b|\bNetwork is unreachable on link loss\b|\bNETDEV WATCHDOG: \S+ \(\S+\): transmit queue \d+ timed out",
        None,
    ),
    (
        "net-wifi-drop",
        C::NetLinkDown,
        Kernel,
        r"\bwl\w+: (deauthenticating from|disassociating from|Disconnect from|disconnect from AP)\b|\bwlan\d+: (deauthenticating|disassociating)",
        None,
    ),
    (
        "net-link-up",
        C::NetLinkUp,
        Any,
        r"\b(NIC )?Link is Up\b|\bGained carrier\b|\bcarrier: link connected\b|\bADDRCONF\(NETDEV_(CHANGE|UP)\): \S+: link becomes ready",
        None,
    ),
    // ---- Driver resets -----------------------------------------------------------------------
    (
        "reset-iwlwifi",
        C::DriverReset,
        Kernel,
        r"\biwlwifi\b.*(Microcode SW error detected|Start IWL Error Log Dump|Hardware error detected|Queue \d+ stuck for)",
        None,
    ),
    (
        "reset-wifi-fw-crash",
        C::DriverReset,
        Kernel,
        r"\b(ath\d+k?\w*|mt79\w+|rtw\w+|brcmfmac|mwifiex)\b.*(firmware crashed|chip reset|firmware hang|Firmware crash|failed to recover|WARNING: Firmware)",
        None,
    ),
    (
        "reset-netdev",
        C::DriverReset,
        Kernel,
        r"\b(e1000e?|igb|igc|ixgbe|r8169|r8152|tg3|bnx2\w*|atlantic|ice|mlx\d\w*)\b.*(Detected Hardware Unit Hang|Reset adapter|Resetting|resetting adapter|reset due to tx timeout|NIC reset|hang detected)",
        None,
    ),
    (
        "reset-xhci",
        C::DriverReset,
        Kernel,
        r"\bxhci_hcd \S+: (xHCI host controller not responding|HC died|Host halt failed|Timeout while waiting for setup device command|WARN: xHC (CMD|TRB) (timeout|error)|Abort failed to stop command ring)|\bxhci_hcd \S+: .*assume dead",
        None,
    ),
    (
        "reset-usb-device",
        C::DriverReset,
        Kernel,
        r"\busb \d+-\S+: reset (low|full|high|SuperSpeed|SuperSpeed Plus)(-speed)?( Gen \d+x?\d*)? USB device number \d+ using \S+",
        None,
    ),
    (
        "reset-bluetooth",
        C::DriverReset,
        Kernel,
        r"\bBluetooth: hci\d+: (command 0x[0-9a-f]+ tx timeout|Opcode 0x[0-9a-f]+ failed|hardware error 0x[0-9a-f]+|Reset|Failed to send|Controller (is )?(not responding|reset))",
        None,
    ),
    (
        "reset-audio",
        C::DriverReset,
        Kernel,
        r"\bsnd_hda_intel \S+: (azx_get_response timeout|No response from codec|spurious response|CORB reset timeout)|\bsnd_\w+ \S+: (azx_get_response timeout|IRQ timing workaround)",
        None,
    ),
    (
        "reset-generic",
        C::DriverReset,
        Kernel,
        r"\b(\w+) \d{4}:[0-9a-f]{2}:[0-9a-f]{2}\.\d: (device (reset|timeout)|(Device|Chip|Adapter|Controller) (reset|hang|timeout)|tx timeout|rx timeout|command timeout|resetting device)",
        None,
    ),
    // ---- Firmware --------------------------------------------------------------------------
    ("fw-direct-load", C::FirmwareLoadFailure, Any, r"\bDirect firmware load for \S+ failed with error -?\d+", None),
    (
        "fw-failed-to-load",
        C::FirmwareLoadFailure,
        Any,
        r"(?i)\bfirmware: failed to load \S+|\bUnable to load firmware\b|\bFailed to (load|request|fetch|get) (\w+ )?firmware\b|\bfailed to (load|request|fetch|get) (\w+ )?firmware\b|\bno suitable firmware found\b|\bfirmware \S+ (not found|failed)|\bfetch failed with error -?\d+|\bfailed to fetch board data|\bfirmware file \S+ not found|\bfirmware_request_nowarn",
        None,
    ),
    ("fw-fallback", C::FirmwareLoadFailure, Kernel, r"\bFalling back to sysfs fallback for: \S+", None),
    (
        "fw-possible-missing",
        C::FirmwareLoadFailure,
        Any,
        r"\bPossible missing firmware /lib/firmware/\S+ for module \S+",
        None,
    ),
    // ---- USB ---------------------------------------------------------------------------------
    ("usb-disconnect", C::UsbDisconnect, Kernel, r"\busb \d+-\S+: USB disconnect, device number \d+", None),
    (
        "usb-enumeration",
        C::UsbDisconnect,
        Kernel,
        r"\busb \d+-\S+: (device descriptor read/\w+, error -?\d+|device not accepting address \d+, error -?\d+|unable to enumerate USB device|can't set config #\d+, error -?\d+|Cannot enable\. Maybe the USB cable is bad\?|Device not responding to setup)|\busb usb\d+-port\d+: (unable to enumerate USB device|disabled by hub \(EMI\?\)|over-current condition|attempt power cycle)",
        None,
    ),
    // ---- Modules / taint -------------------------------------------------------------------
    (
        "mod-modprobe-error",
        C::ModuleLoadFailure,
        Any,
        r"\bmodprobe: (ERROR|FATAL): (could not insert|Module \S+ not found|ctx 0x)|\bFailed to insert module '\S+'|\binsmod: ERROR: could not insert module|\bkmod\b.*Failed to (load|insert)",
        None,
    ),
    (
        "mod-kernel",
        C::ModuleLoadFailure,
        Kernel,
        r"\bUnknown symbol \S+ \(err -?\d+\)|\bdisagrees about version of symbol\b|\bversion magic '[^']*' should be '[^']*'|\bLoading of (unsigned|unsigned) module is rejected|\bLockdown: \S+: unsigned module loading is restricted|\bmodule: .*: Invalid module format|\b\S+: Invalid module format|\bmodule verification failed: .*(Required key not available|Key was rejected)",
        None,
    ),
    (
        "mod-taint",
        C::KernelTaint,
        Kernel,
        r"\bmodule verification failed: signature and/or required key missing - tainting kernel|\bloading out-of-tree module taints kernel|\bDisabling lock debugging due to kernel taint|\bkernel tainted\b|\bmodule license '[^']*' taints kernel|\btainting kernel",
        None,
    ),
    // ---- Watchdogs ----------------------------------------------------------------------------
    (
        "wd-unit",
        C::Watchdog,
        Systemd,
        r"\S+: Watchdog timeout \(limit \S+\)!?|\bWatchdog (disabled|timeout)!? ?\(?limit",
        None,
    ),
    (
        "wd-clocksource",
        C::Watchdog,
        Kernel,
        r"\bclocksource: timekeeping watchdog on CPU\d+: (Marking clocksource '\S+' as unstable|.* skew)|\bwatchdog: watchdog\d+: watchdog did not stop!|\bsoftdog: .*(expired|reboot)|\biTCO_wdt: .*(fired|timeout)|\bwatchdog: .* (reboot|reset) in \d+",
        None,
    ),
    (
        "wd-hw-reboot",
        C::Watchdog,
        Systemd,
        r"^Failed to (reset|kick|arm) hardware watchdog|\bHardware watchdog '\S+' (timed out|did not)",
        None,
    ),
];

/// The built-in pattern table as owned specs.
#[must_use]
pub fn builtin_specs() -> Vec<PatternSpec> {
    TABLE
        .iter()
        .map(|(id, class, scope, regex, unless)| PatternSpec {
            id: (*id).to_string(),
            class: *class,
            scope: *scope,
            regex: (*regex).to_string(),
            unless: unless.map(str::to_string),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{EventOrigin, Severity, Timestamp};

    fn ev(source: EventSource, process: Option<&str>, msg: &str) -> Event {
        let mut e = Event::new(Timestamp::new(0, 0), Severity::Info, source, msg, EventOrigin::new("t", "1"));
        e.process = process.map(str::to_string);
        e
    }

    #[test]
    fn builtin_table_compiles_and_ids_are_unique() {
        let specs = builtin_specs();
        let mut ids: Vec<_> = specs.iter().map(|s| s.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), specs.len(), "duplicate pattern ids");
        let c = Classifier::new(specs).expect("table compiles");
        assert!(c.len() > 70);
        assert!(!c.is_empty());
        assert!(!format!("{c:?}").is_empty());
    }

    #[test]
    fn class_ids_round_trip() {
        for c in EventClass::ALL {
            assert_eq!(EventClass::from_id(c.id()), Some(c));
        }
        assert_eq!(EventClass::from_id("nope"), None);
    }

    #[test]
    fn every_class_has_a_pattern() {
        let specs = builtin_specs();
        for c in EventClass::ALL {
            assert!(specs.iter().any(|s| s.class == c), "{c:?} has no pattern");
        }
    }

    #[test]
    fn scope_follows_provenance_not_the_declared_name() {
        let k = ev(EventSource::Kernel, Some("kernel"), "Link is Down");
        assert_eq!(classes_of(&k), vec![EventClass::NetLinkDown]);
        // A user-space line that calls itself "kernel" gets no kernel scope.
        let u = ev(EventSource::Journal, Some("kernel"), "BUG: soft lockup - CPU#3 stuck for 26s! [x:1]");
        assert!(classes_of(&u).is_empty());
        let u = ev(EventSource::File, Some("kernel"), "BUG: soft lockup - CPU#3 stuck for 26s! [x:1]");
        assert!(classes_of(&u).is_empty());
        let k = ev(EventSource::Kernel, None, "BUG: soft lockup - CPU#3 stuck for 26s! [x:1]");
        assert_eq!(classes_of(&k), vec![EventClass::Lockup]);
        // The same line prefixed by the watchdog is one incident, not a lockup plus a watchdog event.
        let k = ev(EventSource::Kernel, None, "watchdog: BUG: soft lockup - CPU#3 stuck for 26s! [x:1]");
        assert_eq!(classes_of(&k), vec![EventClass::Lockup]);
        // systemd scope needs PID 1 provenance (`EventSource::Service`), whatever the name says.
        let s = ev(EventSource::Service, Some("systemd"), "Failed to start Foo Daemon.");
        assert_eq!(classes_of(&s), vec![EventClass::UnitFailed]);
        let s = ev(EventSource::Journal, Some("systemd"), "Failed to start Foo Daemon.");
        assert!(classes_of(&s).is_empty());
        let s = ev(EventSource::Service, Some("gnome-shell"), "Failed to start Foo Daemon.");
        assert_eq!(classes_of(&s), vec![EventClass::UnitFailed]);
    }

    #[test]
    fn crash_subject_comes_from_the_message() {
        let subj = |m: &str| subject_of(EventClass::Crash, m);
        assert_eq!(
            subj("gnome-shell[2345]: segfault at 0 ip 00007f1 sp 00007ff error 4 in libmutter.so[7f+1000]").as_deref(),
            Some("gnome-shell")
        );
        assert_eq!(subj("Isolated Web Co[99]: segfault at 8 ip 1 sp 2 error 6").as_deref(), Some("Isolated Web Co"));
        assert_eq!(subj("traps: foo[1234] general protection fault ip:1 sp:2 error:0").as_deref(), Some("foo"));
        assert_eq!(subj("Process 4242 (my app) of user 1000 dumped core.").as_deref(), Some("my app"));
        let audit =
            |comm: &str| subj(&format!("ANOM_ABEND auid=1000 pid=5555 comm={comm} exe=\"/usr/bin/x\" sig=11 res=1"));
        assert_eq!(audit("\"foo\"").as_deref(), Some("foo"));
        assert_eq!(audit("4173796E6320436F6D707574652054").as_deref(), Some("Async Compute T"));
        assert_eq!(audit("666F6F0000").as_deref(), Some("foo"), "padding is not part of the name");
        assert_eq!(audit("\"4173\"").as_deref(), Some("4173"), "a quoted name is never decoded");
        assert_eq!(audit("(null)"), None);
        assert_eq!(audit("417"), None);
        assert_eq!(subj("nothing to see"), None);
        assert_eq!(subject_of(EventClass::OomKill, "gnome-shell[2345]: segfault at 0"), None);
    }

    #[test]
    fn tag_event_maps_to_core_tags_without_duplicates() {
        let mut e = ev(EventSource::Kernel, Some("kernel"), "Out of memory: Killed process 12 (x) total-vm:1kB");
        let c = Classifier::builtin();
        let found = c.tag_event(&mut e);
        assert_eq!(found[0].class, EventClass::OomKill);
        assert_eq!(e.tags, vec![EventTag::Oom]);
        c.tag_event(&mut e);
        assert_eq!(e.tags, vec![EventTag::Oom]);
        let mut f = ev(EventSource::Kernel, Some("kernel"), "usb 1-2: USB disconnect, device number 5");
        c.tag_event(&mut f);
        assert!(f.tags.is_empty(), "USB disconnect has no core tag");
        assert_eq!(classes_of(&f), vec![EventClass::UsbDisconnect]);
    }

    #[test]
    fn huge_hostile_line_is_handled_in_linear_time() {
        let mut s = String::from("Link is Down ");
        s.push_str(&"a".repeat(1_000_000));
        s.push_str("\u{1b}[31m%s%n $(rm -rf /) `x` {\"MESSAGE\":\"fake\"}");
        let e = ev(EventSource::Kernel, Some("kernel"), &s);
        let t = std::time::Instant::now();
        assert_eq!(classes_of(&e), vec![EventClass::NetLinkDown]);
        // the same with text that rules out the fast automaton at every step
        let e = ev(EventSource::Kernel, Some("kernel"), &format!("Link is Down {}", "\u{e9}a ".repeat(300_000)));
        assert_eq!(classes_of(&e), vec![EventClass::NetLinkDown]);
        assert!(t.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn custom_table_is_data_driven() {
        let c = Classifier::new(vec![PatternSpec {
            id: "x".into(),
            class: EventClass::Crash,
            scope: Scope::Any,
            regex: "boom (\\d+)".into(),
            unless: Some("boom 0".into()),
        }])
        .expect("compiles");
        let hit = |m: &str| c.classify(ClassifyInput { message: m, process: None, kernel: false, systemd: false });
        assert_eq!(hit("a boom 5 b").len(), 1);
        assert!(hit("boom 0").is_empty());
        assert!(
            Classifier::new(vec![PatternSpec {
                id: "bad".into(),
                class: EventClass::Crash,
                scope: Scope::Any,
                regex: "(".into(),
                unless: None
            }])
            .is_err()
        );
    }
}
