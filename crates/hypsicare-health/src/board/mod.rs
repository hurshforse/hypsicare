//! Motherboard-side health evidence: hwmon sensors, EDAC memory-controller counters, PCIe AER counters,
//! machine-check counts. Findings are framed as evidence; see [`BOARD_DISCLAIMER`].

pub mod aer;
pub mod edac;
pub mod findings;
pub mod hwmon;
pub mod mce;

pub use aer::{AerCounters, AerDevice, AerSnapshot, parse_aer_counters, read_aer};
pub use edac::{EdacController, EdacDimm, EdacSnapshot, read_edac};
pub use findings::board_findings;
pub use hwmon::{HwmonChip, HwmonSnapshot, RailGuess, SensorChannel, SensorKind, read_hwmon};
pub use mce::{MachineCheckInfo, MceCounts, MceTools, parse_interrupts_mce, read_machine_check};

use crate::util::counted;
use hypsicare_core::{Event, EventOrigin, EventTag, Reading, SysRoot, Timestamp};
use serde::{Deserialize, Serialize};

/// Text the UI must show next to board findings. Not a certification.
pub const BOARD_DISCLAIMER: &str = "Board and memory readings are evidence worth investigating, not a certification. \
Sensors are read from the kernel as the driver reports them; label and voltage-rail mapping can be wrong on a given board. \
Error counters only exist where the platform reports errors (ECC memory, PCIe AER, machine-check), and a counter at zero \
does not prove that a component is healthy. Only a deliberate test, ideally on a known-good comparison, can narrow down a fault.";

/// When an error was last seen, derivable only from supplied kernel events (sysfs counters carry no time).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastSeen {
    /// Timestamp of the latest matching event.
    pub ts: Timestamp,
    /// Where that event came from, so the finding stays traceable.
    pub origin: EventOrigin,
}

/// One reading of everything on the board side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoardSnapshot {
    /// When the snapshot was taken, if the caller supplied or the collector stamped it.
    pub taken_at: Option<Timestamp>,
    /// Sensors.
    pub hwmon: Reading<HwmonSnapshot>,
    /// Memory-controller counters.
    pub edac: Reading<EdacSnapshot>,
    /// PCIe AER counters.
    pub aer: Reading<AerSnapshot>,
    /// Machine-check information.
    pub machine_check: MachineCheckInfo,
}

/// Collector following the `new(&SysRoot)` convention of the other collectors.
#[derive(Debug, Clone)]
pub struct BoardCollector {
    root: SysRoot,
}

impl BoardCollector {
    /// A collector reading from `root`.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self { root: root.clone() }
    }

    /// Reads everything now and stamps the snapshot with the current time.
    #[must_use]
    pub fn snapshot(&self) -> BoardSnapshot {
        self.snapshot_at(Some(Timestamp::now()))
    }

    /// Reads everything and stamps it with `ts` (tests pass a fixed value or `None`).
    #[must_use]
    pub fn snapshot_at(&self, ts: Option<Timestamp>) -> BoardSnapshot {
        BoardSnapshot {
            taken_at: ts,
            hwmon: read_hwmon(&self.root),
            edac: read_edac(&self.root),
            aer: read_aer(&self.root),
            machine_check: read_machine_check(&self.root),
        }
    }
}

fn newer(cur: &Option<LastSeen>, e: &Event) -> bool {
    cur.as_ref().is_none_or(|c| e.ts.wall_ms >= c.ts.wall_ms)
}

fn mc_indices(message: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for tok in message.split(|c: char| !(c.is_ascii_alphanumeric() || c == '#')) {
        let lower = tok.to_ascii_lowercase();
        let rest = lower.strip_prefix("mc#").or_else(|| lower.strip_prefix("mc"));
        if let Some(r) = rest {
            let digits: String = r.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty()
                && let Ok(i) = digits.parse()
            {
                out.push(i);
            }
        }
    }
    out
}

/// Which EDAC error class a kernel message reports, if it reports an error at all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EdacWording {
    /// Message reports corrected error(s) (`1 CE ...`, "corrected error").
    pub ce: bool,
    /// Message reports uncorrected error(s) (`1 UE ...`, "uncorrected error").
    pub ue: bool,
}

/// Classifies EDAC wording. Boot and driver-load lines ("Giving out device to module", "DRAM ECC enabled")
/// report no error and yield the default (nothing).
pub(crate) fn edac_wording(message: &str) -> EdacWording {
    let lower = message.to_ascii_lowercase();
    let mut w = EdacWording::default();
    for t in lower.split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()) {
        match t {
            "ue" | "uncorrected" | "uncorrectable" => w.ue = true,
            "ce" | "corrected" => w.ce = true,
            _ => {}
        }
    }
    w
}

/// PCIe AER severity named by a kernel message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AerWording {
    /// "Corrected error", `severity=Corrected`.
    Correctable,
    /// "Uncorrected (Non-Fatal) error".
    NonFatal,
    /// "Uncorrected (Fatal) error".
    Fatal,
    /// "Uncorrected error" without a recognisable subtype.
    UncorrectedOther,
}

/// Classifies AER wording; `None` for lines that report no error ("AER: enabled with IRQ 28").
pub(crate) fn aer_wording(message: &str) -> Option<AerWording> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("uncorrected") || lower.contains("uncorrectable") {
        return Some(if lower.contains("non-fatal") || lower.contains("nonfatal") {
            AerWording::NonFatal
        } else if lower.contains("fatal") {
            AerWording::Fatal
        } else {
            AerWording::UncorrectedOther
        });
    }
    (lower.contains("corrected error") || lower.contains("severity=corrected")).then_some(AerWording::Correctable)
}

/// `true` when a message reports a machine-check error (not "MCE: In-kernel MCE decoding enabled").
pub(crate) fn mce_error_wording(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("[hardware error]")
        || lower.contains("machine check exception")
        || lower.contains("machine check events logged")
        || lower.contains("machine check: ")
}

impl BoardSnapshot {
    /// Fills the `last_seen` fields from kernel events. Only messages that *report an error* count: EDAC
    /// `CE`/`UE` lines (matched by `mcN`; CE and UE are tracked separately), AER "Corrected" /
    /// "Uncorrected (Non-Fatal|Fatal)" lines (matched by PCI address; one timestamp per severity) and
    /// `[Hardware Error]` machine-check lines. Boot and driver-load messages ("DRAM ECC enabled",
    /// "AER: enabled with IRQ", "Thermal monitoring enabled") never set a time. Event text is only compared,
    /// never executed.
    pub fn correlate_events(&mut self, events: &[Event]) {
        for e in events {
            let seen = || LastSeen { ts: e.ts, origin: e.origin.clone() };
            let lower = e.message.to_lowercase();
            if (e.tags.contains(&EventTag::Edac) || lower.contains("edac"))
                && let w = edac_wording(&e.message)
                && (w.ce || w.ue)
                && let Reading::Value(s) = &mut self.edac
            {
                let idx = mc_indices(&e.message);
                let single = s.controllers.len() == 1;
                for c in &mut s.controllers {
                    if !(idx.contains(&c.index) || (idx.is_empty() && single)) {
                        continue;
                    }
                    if newer(&c.last_seen, e) {
                        c.last_seen = Some(seen());
                    }
                    if w.ce && newer(&c.last_ce_seen, e) {
                        c.last_ce_seen = Some(seen());
                    }
                    if w.ue && newer(&c.last_ue_seen, e) {
                        c.last_ue_seen = Some(seen());
                    }
                }
            }
            if (e.tags.contains(&EventTag::PcieAer) || lower.contains("aer:") || lower.contains("pcie bus error"))
                && let Some(w) = aer_wording(&e.message)
                && let Reading::Value(s) = &mut self.aer
            {
                let addrs: Vec<&str> = e
                    .message
                    .split(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.'))
                    .map(|t| t.trim_matches(|c| c == ':' || c == '.'))
                    .filter(|t| crate::events::is_pci_address(t))
                    .collect();
                for d in &mut s.devices {
                    if !addrs.iter().any(|a| a.eq_ignore_ascii_case(&d.address)) {
                        continue;
                    }
                    if newer(&d.last_seen, e) {
                        d.last_seen = Some(seen());
                    }
                    let slot = match w {
                        AerWording::Correctable => Some(&mut d.last_correctable_seen),
                        AerWording::NonFatal => Some(&mut d.last_nonfatal_seen),
                        AerWording::Fatal => Some(&mut d.last_fatal_seen),
                        AerWording::UncorrectedOther => None,
                    };
                    if let Some(slot) = slot
                        && newer(slot, e)
                    {
                        *slot = Some(seen());
                    }
                }
            }
            if (e.tags.contains(&EventTag::Mce) || lower.contains("mce") || lower.contains("machine check"))
                && mce_error_wording(&e.message)
                && newer(&self.machine_check.last_seen, e)
            {
                self.machine_check.last_seen = Some(seen());
            }
        }
    }

    /// Plain statements of what was and was not observable, for the "what was checked" line in the UI.
    #[must_use]
    pub fn coverage(&self) -> Vec<String> {
        let mut v = Vec::new();
        match &self.hwmon {
            Reading::Value(h) => v.push(format!(
                "hwmon: {}, {}",
                counted(h.chips.len() as u64, "chip", "chips"),
                counted(h.chips.iter().map(|c| c.channels.len() as u64).sum(), "channel", "channels")
            )),
            Reading::Unavailable(m) => v.push(format!("hwmon: {m}")),
        }
        match &self.edac {
            Reading::Value(e) => v.push(format!(
                "EDAC: {} reporting",
                counted(e.controllers.len() as u64, "memory controller", "memory controllers")
            )),
            Reading::Unavailable(m) => v.push(format!("EDAC: {m}")),
        }
        match &self.aer {
            Reading::Value(a) => {
                v.push(format!("PCIe AER: {} reporting", counted(a.devices.len() as u64, "function", "functions")))
            }
            Reading::Unavailable(m) => v.push(format!("PCIe AER: {m}")),
        }
        match &self.machine_check.counts.exceptions {
            Reading::Value(_) => v.push("machine check: counts read from /proc/interrupts".to_string()),
            Reading::Unavailable(m) => v.push(format!("machine check: {m}")),
        }
        let t = &self.machine_check.tools;
        v.push(format!(
            "error-logging tools: rasdaemon {}, mcelog {}",
            if t.rasdaemon_installed { "present" } else { "not found" },
            if t.mcelog_installed { "present" } else { "not found" }
        ));
        v
    }
}
