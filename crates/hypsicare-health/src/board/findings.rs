//! Board findings: evidence from counters and sensor limits. Never a verdict, never about nominal-rail guesses.

use super::{BOARD_DISCLAIMER, BoardSnapshot, LastSeen, SensorChannel, SensorKind};
use crate::util::counted;
use hypsicare_core::{Confidence, Evidence, Finding, Novelty, Reading, Severity};

fn ev(description: String, last: Option<&LastSeen>) -> Evidence {
    let mut d = description;
    if let Some(l) = last {
        d.push_str(&format!("; last matching kernel event at {}", utc(l.ts.wall_ms)));
    }
    Evidence {
        description: d,
        events: last.map(|l| vec![l.origin.clone()]).unwrap_or_default(),
        metrics: Vec::new(),
        test: None,
    }
}

/// `2026-01-02 03:04:05 UTC`.
fn utc(wall_ms: i64) -> String {
    let t: String = hypsicare_core::time::format_rfc3339_ms(wall_ms).replace('T', " ").chars().take(19).collect();
    format!("{t} UTC")
}

/// A sensor value with the unit of its kind.
fn with_unit(kind: SensorKind, v: f64) -> String {
    match kind {
        SensorKind::Temperature => format!("{v:.1} \u{b0}C"),
        SensorKind::Fan => format!("{v:.0} RPM"),
        SensorKind::Voltage => format!("{v:.3} V"),
        SensorKind::Power => format!("{v:.1} W"),
        SensorKind::Current => format!("{v:.2} A"),
    }
}

/// What an alarm rests on: the flag, the reading, the limits the driver gives and where they were read.
fn alarm_text(ch: &SensorChannel, v: f64) -> String {
    let limits: Vec<String> = [("minimum", &ch.min), ("maximum", &ch.max), ("critical limit", &ch.crit)]
        .into_iter()
        .filter_map(|(name, r)| r.value().map(|l| format!("{name} {}", with_unit(ch.kind, *l))))
        .collect();
    let limits = if limits.is_empty() { "no limits reported".to_string() } else { limits.join(", ") };
    format!("alarm flag set, reading {}, {limits} ({})", with_unit(ch.kind, v), ch.source)
}

const NOTE: &str = "This is evidence worth investigating, not a verdict on the component.";

#[allow(clippy::too_many_arguments)]
fn finding(
    id: String,
    title: String,
    severity: Severity,
    confidence: Confidence,
    summary: &str,
    evidence: Evidence,
    missing: Vec<String>,
    next: &[&str],
    novelty: Novelty,
) -> Finding {
    Finding {
        id,
        title,
        confidence,
        severity,
        summary: format!("{summary} {NOTE}"),
        evidence: vec![evidence],
        missing,
        next_tests: next.iter().map(|s| (*s).to_string()).collect(),
        novelty,
    }
}

fn n(r: &Reading<u64>) -> Option<u64> {
    r.value().copied()
}

/// Builds findings from a board snapshot. With `previous`, counters that grew are reported as `Repeated`
/// and mention the increase; a counter that is non-zero but unchanged is `Repeated` with lower severity
/// (it may be old); without a baseline a non-zero counter is `New`. Counters are since boot (AER, MCE) or
/// since the controller was reset (EDAC), so "non-zero" never says when the error happened.
///
/// Voltage-rail guesses and sensor labels are never used to raise a finding.
#[must_use]
pub fn board_findings(snap: &BoardSnapshot, previous: Option<&BoardSnapshot>) -> Vec<Finding> {
    let mut out = Vec::new();
    let no_base = || vec!["no earlier snapshot to tell whether the counter is still rising".to_string()];
    let _ = BOARD_DISCLAIMER;

    // EDAC.
    if let Reading::Value(e) = &snap.edac {
        for c in &e.controllers {
            let prev_c =
                previous.and_then(|p| p.edac.value()).and_then(|pe| pe.controllers.iter().find(|x| x.index == c.index));
            let where_dimms = |ue: bool| -> String {
                let mut parts = Vec::new();
                for d in &c.dimms {
                    let cnt = if ue { n(&d.ue_count) } else { n(&d.ce_count) };
                    if cnt.is_some_and(|x| x > 0) {
                        parts.push(format!(
                            "{} ({})",
                            d.label.value().map_or(d.name.as_str(), String::as_str),
                            cnt.unwrap_or(0)
                        ));
                    }
                }
                for r in &c.csrows {
                    let cnt = if ue { n(&r.ue_count) } else { n(&r.ce_count) };
                    if cnt.is_some_and(|x| x > 0) {
                        parts.push(format!("{} ({})", r.name, cnt.unwrap_or(0)));
                    }
                }
                if parts.is_empty() { String::new() } else { format!("; per DIMM/row: {}", parts.join(", ")) }
            };
            if let Some(ue) = n(&c.ue_count).filter(|v| *v > 0) {
                out.push(finding(
                    format!("board.edac.{}.ue", c.name),
                    format!(
                        "Memory controller {}: {} reported (evidence worth investigating)",
                        c.name,
                        counted(ue, "uncorrected memory error", "uncorrected memory errors")
                    ),
                    Severity::Error,
                    Confidence::Suspected,
                    "The memory controller reports errors ECC could not correct.",
                    ev(format!("EDAC {}/ue_count = {ue}{}", c.name, where_dimms(true)), c.last_ue_seen.as_ref()),
                    if previous.is_none() { no_base() } else { Vec::new() },
                    &["Run a memory test (RAM test engine) and compare after reseating the DIMMs"],
                    if prev_c.and_then(|p| n(&p.ue_count)).is_some_and(|p| p > 0) {
                        Novelty::Repeated
                    } else {
                        Novelty::New
                    },
                ));
            }
            if let Some(ce) = n(&c.ce_count).filter(|v| *v > 0) {
                let grew = prev_c.and_then(|p| n(&p.ce_count)).filter(|p| ce > *p);
                out.push(finding(
                    format!("board.edac.{}.ce", c.name),
                    format!("Memory controller {}: {} reported{}", c.name, counted(ce, "corrected memory error", "corrected memory errors"), grew.map_or(String::new(), |p| format!(", up from {p}"))),
                    if grew.is_some() { Severity::Warning } else { Severity::Notice },
                    Confidence::Suspected,
                    "ECC corrected errors. A few are expected over time; a rising count on one DIMM is worth investigating.",
                    ev(format!("EDAC {}/ce_count = {ce}{}", c.name, where_dimms(false)), c.last_ce_seen.as_ref()),
                    if previous.is_none() { no_base() } else { Vec::new() },
                    &["Watch whether the count keeps rising", "Run a memory test"],
                    if prev_c.and_then(|p| n(&p.ce_count)).is_some_and(|p| p > 0) { Novelty::Repeated } else { Novelty::New },
                ));
            }
        }
    }

    // AER.
    if let Reading::Value(a) = &snap.aer {
        for d in &a.devices {
            let prev_d =
                previous.and_then(|p| p.aer.value()).and_then(|pa| pa.devices.iter().find(|x| x.address == d.address));
            let label =
                format!("{}{}", d.address, d.class_name.as_deref().map_or(String::new(), |c| format!(" ({c})")));
            for (kind, cur, prev_r, sev) in [
                ("fatal", &d.fatal, prev_d.map(|p| &p.fatal), Severity::Error),
                ("nonfatal", &d.nonfatal, prev_d.map(|p| &p.nonfatal), Severity::Warning),
                ("correctable", &d.correctable, prev_d.map(|p| &p.correctable), Severity::Notice),
            ] {
                let Some(c) = cur.value() else { continue };
                let total = c.effective_total();
                if total == 0 {
                    continue;
                }
                let prev_total = prev_r.and_then(|r| r.value()).map(super::AerCounters::effective_total);
                let rising = prev_total.is_some_and(|p| total > p);
                let sev = if kind == "correctable" && rising { Severity::Warning } else { sev };
                let detail: Vec<String> = c.non_zero().iter().map(|(k, v)| format!("{k}={v}")).collect();
                out.push(finding(
                    format!("board.aer.{}.{kind}", d.address.replace([':', '.'], "_")),
                    format!("PCIe {label}: {total} {kind} AER {} since boot{} (evidence worth investigating)", if total == 1 { "error" } else { "errors" }, if rising { ", still rising" } else { "" }),
                    sev,
                    if kind == "correctable" && !rising { Confidence::Uncertain } else { Confidence::Suspected },
                    match kind {
                        "fatal" => "The PCIe function or link reported fatal uncorrectable errors.",
                        "nonfatal" => "The PCIe function or link reported non-fatal uncorrectable errors.",
                        _ => "Corrected PCIe link errors (bad TLP/DLLP, replay timeouts). Low counts are common; a steadily rising count points at the link (slot, riser, cable, signal integrity).",
                    },
                    ev(format!("{} aer_dev_{kind}: {}{}", d.address, detail.join(", "), prev_total.map_or(String::new(), |p| format!(" (previous total {p})"))), match kind {
                        "fatal" => d.last_fatal_seen.as_ref(),
                        "nonfatal" => d.last_nonfatal_seen.as_ref(),
                        _ => d.last_correctable_seen.as_ref(),
                    }),
                    if previous.is_none() { no_base() } else { Vec::new() },
                    &["Reseat the card/drive and re-read the counters", "Check whether the counters keep rising under load"],
                    if prev_total.is_some_and(|p| p > 0) { Novelty::Repeated } else { Novelty::New },
                ));
            }
        }
    }

    // Machine check.
    let m = &snap.machine_check;
    let prev_m = previous.map(|p| &p.machine_check);
    let mut mc = |id: &str, title: String, sev: Severity, summary: &str, evid: String, cur: u64, prev: Option<u64>| {
        out.push(finding(
            format!("board.mce.{id}"),
            title,
            sev,
            Confidence::Suspected,
            summary,
            ev(evid, m.last_seen.as_ref()),
            {
                let mut miss = Vec::new();
                if previous.is_none() {
                    miss.extend(no_base());
                }
                if !m.tools.rasdaemon_database && !m.tools.mcelog_log {
                    miss.push("no rasdaemon database or mcelog log found: the error details (bank, address, time) are not available".to_string());
                }
                miss
            },
            &["Install/enable rasdaemon to record machine-check details, then re-check"],
            if prev.is_some_and(|p| p > 0) && cur > 0 { Novelty::Repeated } else { Novelty::New },
        ));
    };
    if let Some(v) = n(&m.counts.exceptions).filter(|v| *v > 0) {
        let per_cpu = m
            .counts
            .exceptions_per_cpu
            .value()
            .map(|p| {
                p.iter().filter(|(_, c)| *c > 0).map(|(cpu, c)| format!("cpu{cpu}={c}")).collect::<Vec<_>>().join(", ")
            })
            .unwrap_or_default();
        mc(
            "exceptions",
            format!(
                "{} since boot (evidence worth investigating)",
                counted(v, "machine check exception", "machine check exceptions")
            ),
            Severity::Error,
            "The CPU reported hardware errors through machine-check exceptions.",
            format!("/proc/interrupts MCE total = {v} ({per_cpu})"),
            v,
            prev_m.and_then(|p| n(&p.counts.exceptions)),
        );
    }
    if let Some(v) = n(&m.counts.deferred_interrupts).filter(|v| *v > 0) {
        mc(
            "deferred",
            format!(
                "{} since boot",
                counted(v, "deferred machine-check error interrupt", "deferred machine-check error interrupts")
            ),
            Severity::Warning,
            "The CPU (AMD) deferred error handling for hardware errors it could not immediately resolve.",
            format!("/proc/interrupts DFR total = {v}"),
            v,
            prev_m.and_then(|p| n(&p.counts.deferred_interrupts)),
        );
    }
    if let Some(v) = n(&m.counts.threshold_interrupts).filter(|v| *v > 0) {
        mc(
            "threshold",
            format!(
                "{} since boot",
                counted(v, "corrected-error threshold interrupt", "corrected-error threshold interrupts")
            ),
            Severity::Notice,
            "A corrected-error counter in a machine-check bank crossed its threshold.",
            format!("/proc/interrupts THR total = {v}"),
            v,
            prev_m.and_then(|p| n(&p.counts.threshold_interrupts)),
        );
    }
    if let Some(v) = n(&m.counts.thermal_events).filter(|v| *v > 0) {
        mc(
            "thermal",
            format!("{} since boot", counted(v, "CPU thermal event interrupt", "CPU thermal event interrupts")),
            Severity::Notice,
            "The CPU signalled thermal events (throttling or a thermal threshold crossing).",
            format!("/proc/interrupts TRM total = {v}"),
            v,
            prev_m.and_then(|p| n(&p.counts.thermal_events)),
        );
    }

    // hwmon limits and alarms (driver-reported limits only).
    if let Reading::Value(h) = &snap.hwmon {
        for chip in &h.chips {
            for ch in &chip.channels {
                let Some(v) = ch.value.value().copied() else { continue };
                let name = format!("{} {}", chip.name, ch.display_name);
                let uncertain = ch.mapping_confidence == Confidence::Uncertain;
                let id_base =
                    format!("board.hwmon.{}.{}", chip.id, ch.metric.as_str().rsplit('.').next().unwrap_or("channel"));
                if ch.alarm.value() == Some(&true) {
                    out.push(finding(
                        format!("{id_base}.alarm"),
                        format!("{name}: the driver reports an alarm (reading {})", with_unit(ch.kind, v)),
                        Severity::Warning,
                        if uncertain { Confidence::Uncertain } else { Confidence::Suspected },
                        "The hardware monitor chip flags this channel as outside its configured limits.",
                        ev(alarm_text(ch, v), None),
                        vec![ch.mapping_note.clone()],
                        &["Compare with another monitoring tool and check the cooling/power connection"],
                        Novelty::New,
                    ));
                } else if ch.kind == SensorKind::Temperature {
                    if let Some(crit) = ch.crit.value().filter(|c| v >= **c) {
                        out.push(finding(
                            format!("{id_base}.over_crit"),
                            format!("{name}: {v:.0} \u{b0}C is at or above the driver-reported critical limit {crit:.0} \u{b0}C"),
                            Severity::Error,
                            if uncertain { Confidence::Uncertain } else { Confidence::Suspected },
                            "The temperature reached the critical limit that the driver reports for this sensor.",
                            ev(format!("reading {v:.1} \u{b0}C, critical limit {crit:.1} \u{b0}C ({})", ch.source), None),
                            vec![ch.mapping_note.clone()],
                            &["Check cooling and re-read at idle"],
                            Novelty::New,
                        ));
                    } else if let Some(max) = ch.max.value().filter(|c| v >= **c) {
                        out.push(finding(
                            format!("{id_base}.over_max"),
                            format!(
                                "{name}: {v:.0} \u{b0}C is at or above the driver-reported maximum {max:.0} \u{b0}C"
                            ),
                            Severity::Warning,
                            if uncertain { Confidence::Uncertain } else { Confidence::Suspected },
                            "The temperature is at or above the maximum that the driver reports for this sensor.",
                            ev(format!("reading {v:.1} \u{b0}C, maximum {max:.1} \u{b0}C ({})", ch.source), None),
                            vec![ch.mapping_note.clone()],
                            &["Check cooling and re-read at idle"],
                            Novelty::New,
                        ));
                    }
                }
            }
        }
    }
    out.sort_by_key(|f| f.severity.as_syslog());
    out
}
