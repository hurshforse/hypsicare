//! EDAC memory-controller error counters from `/sys/devices/system/edac/mc`.
//!
//! EDAC only exists on platforms with ECC reporting (server/workstation boards, some APUs). Its
//! absence says nothing about the memory: it means errors cannot be observed this way.

use super::LastSeen;
use hypsicare_core::{Missing, Reading, SysRoot};
use serde::{Deserialize, Serialize};

const EDAC_MC: &str = "/sys/devices/system/edac/mc";

/// A DIMM as exposed by `mcN/dimmM`, or a rank as exposed by `mcN/rankM` on chip-select based controllers
/// (the attribute files are the same).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdacDimm {
    /// Directory name (`dimm0`, or `rank0` on chip-select based controllers).
    pub name: String,
    /// Label from firmware (`CPU_SrcID#0_Ha#0_Chan#1_DIMM#0`), untrusted text.
    pub label: Reading<String>,
    /// Location (`channel 1 slot 0`).
    pub location: Reading<String>,
    /// Size in MiB.
    pub size_mb: Reading<u64>,
    /// Memory type (`DDR4`).
    pub mem_type: Reading<String>,
    /// Corrected errors since the controller was reset.
    pub ce_count: Reading<u64>,
    /// Uncorrected errors.
    pub ue_count: Reading<u64>,
}

/// A chip-select row as exposed by `mcN/csrowM`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdacCsrow {
    /// Directory name (`csrow0`).
    pub name: String,
    /// Size in MiB.
    pub size_mb: Reading<u64>,
    /// Corrected errors on this row.
    pub ce_count: Reading<u64>,
    /// Uncorrected errors on this row.
    pub ue_count: Reading<u64>,
    /// Per-channel corrected counts `(channel, count)` from `chN_ce_count`.
    pub channel_ce: Vec<(u32, Reading<u64>)>,
}

/// One memory controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdacController {
    /// Directory name (`mc0`).
    pub name: String,
    /// Index (`0`).
    pub index: u32,
    /// Driver/controller description (`mc_name`).
    pub mc_name: Reading<String>,
    /// Total size in MiB.
    pub size_mb: Reading<u64>,
    /// Seconds since the counters were last reset.
    pub seconds_since_reset: Reading<u64>,
    /// Corrected errors.
    pub ce_count: Reading<u64>,
    /// Uncorrected errors.
    pub ue_count: Reading<u64>,
    /// Corrected errors with no location information.
    pub ce_noinfo_count: Reading<u64>,
    /// Uncorrected errors with no location information.
    pub ue_noinfo_count: Reading<u64>,
    /// DIMMs.
    pub dimms: Vec<EdacDimm>,
    /// Chip-select rows.
    pub csrows: Vec<EdacCsrow>,
    /// Latest correlated kernel event reporting a CE or UE, if events were supplied.
    pub last_seen: Option<LastSeen>,
    /// Latest correlated kernel event reporting a corrected error.
    #[serde(default)]
    pub last_ce_seen: Option<LastSeen>,
    /// Latest correlated kernel event reporting an uncorrected error.
    #[serde(default)]
    pub last_ue_seen: Option<LastSeen>,
}

/// All EDAC controllers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdacSnapshot {
    /// Controllers sorted by index.
    pub controllers: Vec<EdacController>,
}

fn text(root: &SysRoot, p: &str) -> Reading<String> {
    root.read_trimmed(p).and_then(|s| {
        let c = crate::util::clean_text(&s);
        if c.is_empty() { Reading::Unavailable(Missing::unsupported(format!("{p}: empty"))) } else { Reading::Value(c) }
    })
}

fn numbered(names: &[String], prefix: &str) -> Vec<(u32, String)> {
    let mut v: Vec<(u32, String)> = names
        .iter()
        .filter_map(|n| {
            let r = n.strip_prefix(prefix)?;
            (!r.is_empty() && r.bytes().all(|b| b.is_ascii_digit())).then(|| r.parse().ok().map(|i| (i, n.clone())))?
        })
        .collect();
    v.sort();
    v
}

/// Reads EDAC counters.
///
/// # Errors
/// `NotPresent` when EDAC is not loaded or no memory controller is registered (with a detail that says
/// absence of counters is not evidence of healthy memory).
#[must_use]
pub fn read_edac(root: &SysRoot) -> Reading<EdacSnapshot> {
    let names = match root.list_dir(EDAC_MC) {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let mcs = numbered(&names, "mc");
    if mcs.is_empty() {
        return Reading::Unavailable(Missing::not_present(
            "no memory controller registered with EDAC: ECC error counters cannot be observed on this machine (this does not show the memory is healthy)",
        ));
    }
    let mut controllers = Vec::new();
    for (index, name) in mcs {
        let base = format!("{EDAC_MC}/{name}");
        let inner = root.list_dir(&base).into_value().unwrap_or_default();
        // Chip-select based controllers (`mci->csbased`) create `rankN` instead of `dimmN`; same attributes.
        let dimms = numbered(&inner, "dimm")
            .into_iter()
            .chain(numbered(&inner, "rank"))
            .map(|(_, d)| {
                let p = format!("{base}/{d}");
                EdacDimm {
                    label: text(root, &format!("{p}/dimm_label")),
                    location: text(root, &format!("{p}/dimm_location")),
                    size_mb: root.read_u64(format!("{p}/size")),
                    mem_type: text(root, &format!("{p}/dimm_mem_type")),
                    ce_count: root.read_u64(format!("{p}/dimm_ce_count")),
                    ue_count: root.read_u64(format!("{p}/dimm_ue_count")),
                    name: d,
                }
            })
            .collect();
        let csrows = numbered(&inner, "csrow")
            .into_iter()
            .map(|(_, c)| {
                let p = format!("{base}/{c}");
                let files = root.list_dir(&p).into_value().unwrap_or_default();
                let mut channel_ce: Vec<(u32, Reading<u64>)> = files
                    .iter()
                    .filter_map(|f| {
                        let r = f.strip_prefix("ch")?.strip_suffix("_ce_count")?;
                        let i: u32 = r.parse().ok()?;
                        Some((i, root.read_u64(format!("{p}/{f}"))))
                    })
                    .collect();
                channel_ce.sort_by_key(|(i, _)| *i);
                EdacCsrow {
                    size_mb: root.read_u64(format!("{p}/size_mb")),
                    ce_count: root.read_u64(format!("{p}/ce_count")),
                    ue_count: root.read_u64(format!("{p}/ue_count")),
                    channel_ce,
                    name: c,
                }
            })
            .collect();
        controllers.push(EdacController {
            mc_name: text(root, &format!("{base}/mc_name")),
            size_mb: root.read_u64(format!("{base}/size_mb")),
            seconds_since_reset: root.read_u64(format!("{base}/seconds_since_reset")),
            ce_count: root.read_u64(format!("{base}/ce_count")),
            ue_count: root.read_u64(format!("{base}/ue_count")),
            ce_noinfo_count: root.read_u64(format!("{base}/ce_noinfo_count")),
            ue_noinfo_count: root.read_u64(format!("{base}/ue_noinfo_count")),
            dimms,
            csrows,
            last_seen: None,
            last_ce_seen: None,
            last_ue_seen: None,
            name,
            index,
        });
    }
    Reading::Value(EdacSnapshot { controllers })
}
