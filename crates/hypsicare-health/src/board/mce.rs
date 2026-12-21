//! Machine-check and related counts. The kernel exposes counts as per-CPU interrupt counters in
//! `/proc/interrupts` (`MCE`, `MCP`, `THR`, `DFR`, `TRM`), not in `/sys/devices/system/machinecheck`,
//! which holds configuration only. mcelog/rasdaemon presence is detected from their files.

use super::LastSeen;
use hypsicare_core::{Missing, Reading, SysRoot};
use serde::{Deserialize, Serialize};

/// Counts from `/proc/interrupts`, summed over CPUs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MceCounts {
    /// `MCE`: machine check exceptions (an actual hardware error report). Evidence.
    pub exceptions: Reading<u64>,
    /// Per-CPU `MCE` counts as `(cpu number, count)`, keyed by the CPU numbers of the `/proc/interrupts`
    /// header (offline CPUs have no column, so the position is not the CPU number), for spotting one core.
    pub exceptions_per_cpu: Reading<Vec<(u32, u64)>>,
    /// `MCP`: machine check polls. Routine polling; **not** an error count, never used as evidence.
    pub polls: Reading<u64>,
    /// `THR`: threshold APIC interrupts (corrected-error threshold crossed).
    pub threshold_interrupts: Reading<u64>,
    /// `DFR`: deferred error interrupts (AMD).
    pub deferred_interrupts: Reading<u64>,
    /// `TRM`: thermal event interrupts.
    pub thermal_events: Reading<u64>,
}

/// Which error-logging tools look installed (presence only; nothing is run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MceTools {
    /// `rasdaemon` binary found.
    pub rasdaemon_installed: bool,
    /// rasdaemon event database found (`/var/lib/rasdaemon/ras-mc_event.db`): it holds timestamps.
    pub rasdaemon_database: bool,
    /// `mcelog` binary found.
    pub mcelog_installed: bool,
    /// `/dev/mcelog` or an mcelog log file found.
    pub mcelog_log: bool,
}

/// Everything about machine checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineCheckInfo {
    /// Number of `machinecheckN` CPU directories in sysfs (`NotPresent` on kernels without MCE support).
    pub sysfs_cpus: Reading<u64>,
    /// Number of `bank*` entries of machinecheck0.
    pub banks: Reading<u64>,
    /// `check_interval` (seconds) of machinecheck0.
    pub check_interval_s: Reading<u64>,
    /// `ignore_ce` of machinecheck0: when 1 corrected errors are not reported at all.
    pub ignore_ce: Reading<u64>,
    /// `dont_log_ce` of machinecheck0.
    pub dont_log_ce: Reading<u64>,
    /// `cmci_disabled` of machinecheck0.
    pub cmci_disabled: Reading<u64>,
    /// Counts.
    pub counts: MceCounts,
    /// Tool presence.
    pub tools: MceTools,
    /// Latest correlated kernel event, if events were supplied.
    pub last_seen: Option<LastSeen>,
}

/// CPU numbers of the `CPU0 CPU2 ...` header row, `None` when there is no such row.
fn cpu_header(text: &str) -> Option<Vec<u32>> {
    text.lines().find_map(|l| {
        let toks: Vec<&str> = l.split_whitespace().collect();
        if toks.is_empty() {
            return None;
        }
        toks.iter()
            .map(|t| {
                t.strip_prefix("CPU").filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
            })
            .collect::<Option<Vec<u32>>>()
    })
}

fn row(text: &str, key: &str) -> Reading<(u64, Vec<u64>)> {
    let prefix = format!("{key}:");
    for line in text.lines() {
        let t = line.trim_start();
        let Some(rest) = t.strip_prefix(&prefix) else { continue };
        let per: Vec<u64> = rest.split_whitespace().map_while(|tok| tok.parse::<u64>().ok()).collect();
        if per.is_empty() {
            return Reading::Unavailable(Missing::error(format!("/proc/interrupts: {key} row has no counts")));
        }
        let total = per.iter().fold(0u64, |a, c| a.saturating_add(*c));
        return Reading::Value((total, per));
    }
    Reading::Unavailable(Missing::unsupported(format!(
        "/proc/interrupts has no {key} row (not an x86 kernel, or the vector is not in use)"
    )))
}

/// Parses the machine-check rows of `/proc/interrupts`.
#[must_use]
pub fn parse_interrupts_mce(text: &str) -> MceCounts {
    let total = |k: &str| row(text, k).map(|(t, _)| t);
    MceCounts {
        exceptions: total("MCE"),
        exceptions_per_cpu: row(text, "MCE").and_then(|(_, p)| match cpu_header(text) {
            Some(cpus) if cpus.len() == p.len() => Reading::Value(cpus.into_iter().zip(p).collect()),
            Some(cpus) => Reading::Unavailable(Missing::error(format!(
                "/proc/interrupts: MCE row has {} counts but the header names {} CPUs",
                p.len(),
                cpus.len()
            ))),
            None => Reading::Unavailable(Missing::error(
                "/proc/interrupts has no CPU header row; counts cannot be attributed to CPU numbers",
            )),
        }),
        polls: total("MCP"),
        threshold_interrupts: total("THR"),
        deferred_interrupts: total("DFR"),
        thermal_events: total("TRM"),
    }
}

/// Reads machine-check information.
#[must_use]
pub fn read_machine_check(root: &SysRoot) -> MachineCheckInfo {
    const MC: &str = "/sys/devices/system/machinecheck";
    let counts = match root.read_to_string("/proc/interrupts") {
        Reading::Value(t) => parse_interrupts_mce(&t),
        Reading::Unavailable(m) => {
            let r = || Reading::<u64>::Unavailable(m.clone());
            MceCounts {
                exceptions: r(),
                exceptions_per_cpu: Reading::Unavailable(m.clone()),
                polls: r(),
                threshold_interrupts: r(),
                deferred_interrupts: r(),
                thermal_events: r(),
            }
        }
    };
    let dirs = root.list_dir(MC);
    let sysfs_cpus = dirs.clone().map(|n| {
        n.iter()
            .filter(|d| {
                d.strip_prefix("machinecheck").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
            })
            .count() as u64
    });
    let banks = root.list_dir(format!("{MC}/machinecheck0")).map(|n| {
        n.iter()
            .filter(|d| d.strip_prefix("bank").is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit())))
            .count() as u64
    });
    let any = |paths: &[&str]| paths.iter().any(|p| root.exists(p));
    MachineCheckInfo {
        sysfs_cpus,
        banks,
        check_interval_s: root.read_u64(format!("{MC}/machinecheck0/check_interval")),
        ignore_ce: root.read_u64(format!("{MC}/machinecheck0/ignore_ce")),
        dont_log_ce: root.read_u64(format!("{MC}/machinecheck0/dont_log_ce")),
        cmci_disabled: root.read_u64(format!("{MC}/machinecheck0/cmci_disabled")),
        counts,
        tools: MceTools {
            rasdaemon_installed: any(&["/usr/sbin/rasdaemon", "/usr/bin/rasdaemon", "/sbin/rasdaemon"]),
            rasdaemon_database: any(&["/var/lib/rasdaemon/ras-mc_event.db"]),
            mcelog_installed: any(&["/usr/sbin/mcelog", "/usr/bin/mcelog", "/sbin/mcelog"]),
            mcelog_log: any(&["/dev/mcelog", "/var/log/mcelog"]),
        },
        last_seen: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INT: &str = "            CPU0       CPU1       CPU2\n  0:          7          0          0  IO-APIC   2-edge      timer\n TRM:          0          0          2  Thermal event interrupts\n THR:          0          0          0  Threshold APIC interrupts\n DFR:          0          0          0  Deferred Error APIC interrupts\n MCE:          0          1          0  Machine check exceptions\n MCP:         18         18         18  Machine check polls\n";

    #[test]
    fn sums_rows_and_keeps_per_cpu() {
        let c = parse_interrupts_mce(INT);
        assert_eq!(c.exceptions, Reading::Value(1));
        assert_eq!(c.exceptions_per_cpu, Reading::Value(vec![(0, 0), (1, 1), (2, 0)]));
        assert_eq!(c.polls, Reading::Value(54));
        assert_eq!(c.thermal_events, Reading::Value(2));
        assert_eq!(c.deferred_interrupts, Reading::Value(0));
    }

    #[test]
    fn missing_rows_are_unsupported_never_zero() {
        let c = parse_interrupts_mce("            CPU0\n  0: 1 timer\n");
        assert!(c.exceptions.is_unavailable());
        assert!(c.polls.is_unavailable());
        let c = parse_interrupts_mce(" MCE: x y z Machine check exceptions\n");
        assert!(c.exceptions.is_unavailable());
    }
}
