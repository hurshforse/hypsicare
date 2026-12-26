//! Highlighting rules: [`DriveHealth`] to [`Finding`]s.
//!
//! Wording rule: findings describe what the drive *reported* and call it "evidence worth investigating".
//! They never say a drive is bad, failing or healthy, and confidence never exceeds `Suspected`, even when
//! the drive's own SMART status says FAILED: that is the drive's claim, not a verdict we establish.

use super::health::{CriticalWarningBit, DriveHealth, DriveProtocol, SelfTestResult, SmartAssessment};
use super::nvme::NvmeHwmonTemps;
use crate::HEALTH_DISCLAIMER;
use crate::util::counted;
use hypsicare_core::{Confidence, Evidence, Finding, Novelty, Reading, Severity};
use std::collections::HashSet;

/// Extra inputs for [`assess_drive`].
#[derive(Debug, Clone, Copy, Default)]
pub struct FindingContext<'a> {
    /// An earlier reading of the same drive. Needed to judge trends (rising CRC errors, new reallocations)
    /// and to tell `New` from `Repeated` findings. Without it every finding is `New` and trend rules say so.
    pub previous: Option<&'a DriveHealth>,
    /// Tool-free NVMe temperature, used when the drive log has none.
    pub hwmon: Option<&'a NvmeHwmonTemps>,
}

const NOTE: &str = "This is evidence worth investigating, not a verdict on the drive.";

struct Builder<'a> {
    dev: String,
    novelty_of: &'a dyn Fn(&str) -> Novelty,
    out: Vec<Finding>,
}

impl Builder<'_> {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        rule: &str,
        title: String,
        severity: Severity,
        confidence: Confidence,
        summary: String,
        evidence: String,
        missing: Vec<String>,
        next_tests: &[&str],
    ) {
        let id = format!("health.{}.{rule}", self.dev);
        self.out.push(Finding {
            novelty: (self.novelty_of)(rule),
            id,
            title,
            confidence,
            severity,
            summary: format!("{summary} {NOTE}"),
            evidence: vec![Evidence { description: evidence, events: Vec::new(), metrics: Vec::new(), test: None }],
            missing,
            next_tests: next_tests.iter().map(|s| (*s).to_string()).collect(),
        });
    }
}

fn rule_ids(h: &DriveHealth) -> HashSet<String> {
    let none = |_: &str| Novelty::New;
    let mut b = Builder { dev: dev_name(h), novelty_of: &none, out: Vec::new() };
    run_rules(h, &FindingContext::default(), &mut b);
    b.out.iter().filter_map(|f| f.id.rsplit('.').next().map(str::to_string)).collect()
}

fn dev_name(h: &DriveHealth) -> String {
    h.device.clone().unwrap_or_else(|| "drive".to_string())
}

fn count(r: &Reading<u64>) -> Option<u64> {
    r.value().copied()
}

fn model(h: &DriveHealth) -> String {
    h.identity.model.value().map_or_else(|| dev_name(h), Clone::clone)
}

const SCAN_HINT: &str =
    "Run a SMART extended self-test through the helper (the app asks first) and re-read the attributes";
const BACKUP_HINT: &str = "Make sure important data on this drive is backed up";
const SNAPSHOT_HINT: &str =
    "Re-read the health data later and compare: a changing counter says more than a constant one";

fn run_rules(h: &DriveHealth, ctx: &FindingContext<'_>, b: &mut Builder<'_>) {
    let m = model(h);
    let prev = ctx.previous;
    let no_baseline = || vec!["no earlier reading of this drive to compare against".to_string()];

    // 1. The drive's own overall self-assessment.
    if h.assessment.value() == Some(&SmartAssessment::ReportsFailed) {
        b.push(
            "smart_status",
            format!(
                "{m}: drive reports its SMART overall-health self-assessment as failing (evidence worth investigating)"
            ),
            Severity::Error,
            Confidence::Suspected,
            "The drive's firmware reports a failing overall-health self-assessment. This is the drive's own claim; \
             the attribute and log details below show what it is based on."
                .into(),
            "smart_status.passed = false (or smartctl exit status bit 3)".into(),
            Vec::new(),
            &[BACKUP_HINT, SCAN_HINT],
        );
    }

    // 2. ATA attributes that the drive flags as failed.
    if let Some(attrs) = h.ata_attributes.value() {
        let now: Vec<String> = attrs
            .iter()
            .filter(|a| a.when_failed.as_deref().is_some_and(|w| w.eq_ignore_ascii_case("FAILING_NOW")))
            .map(|a| format!("{} (id {})", a.name, a.id))
            .collect();
        if !now.is_empty() {
            b.push(
                "attribute_failing_now",
                format!("{m}: SMART attribute at or below its threshold now: {} (evidence worth investigating)", now.join(", ")),
                Severity::Error,
                Confidence::Suspected,
                "The drive reports that normalised attribute values are at or below the manufacturer's failure threshold.".into(),
                format!("when_failed = FAILING_NOW for {}", now.join(", ")),
                Vec::new(),
                &[BACKUP_HINT, SCAN_HINT],
            );
        }
        let past: Vec<String> = attrs
            .iter()
            .filter(|a| a.when_failed.as_deref().is_some_and(|w| w.to_ascii_lowercase().contains("past")))
            .map(|a| format!("{} (id {})", a.name, a.id))
            .collect();
        if !past.is_empty() {
            b.push(
                "attribute_failed_in_past",
                format!("{m}: SMART attribute was at or below its threshold in the past: {}", past.join(", ")),
                Severity::Notice,
                Confidence::Suspected,
                "The drive recorded that an attribute crossed its failure threshold earlier; it is not failing now."
                    .into(),
                format!("when_failed = In_the_past for {}", past.join(", ")),
                Vec::new(),
                &[SNAPSHOT_HINT],
            );
        }
    }

    // 3. Sector counters.
    if let Some(n) = count(&h.pending_sectors).filter(|n| *n > 0) {
        let rising = prev.and_then(|p| count(&p.pending_sectors)).is_some_and(|pn| n > pn);
        b.push(
            "pending_sectors",
            format!(
                "{m}: {} reported (evidence worth investigating)",
                counted(n, "current pending sector", "current pending sectors")
            ),
            Severity::Warning,
            Confidence::Suspected,
            format!(
                "The drive reports {} it could not read reliably and is waiting to remap or rewrite.{}",
                counted(n, "sector", "sectors"),
                if rising { " The count is higher than in the previous reading." } else { "" }
            ),
            format!("ATA attribute 197 Current_Pending_Sector raw = {n}"),
            if prev.is_none() { no_baseline() } else { Vec::new() },
            &[BACKUP_HINT, SCAN_HINT, SNAPSHOT_HINT],
        );
    }
    if let Some(n) = count(&h.offline_uncorrectable).filter(|n| *n > 0) {
        b.push(
            "offline_uncorrectable",
            format!(
                "{m}: {} reported (evidence worth investigating)",
                counted(n, "offline uncorrectable sector", "offline uncorrectable sectors")
            ),
            Severity::Warning,
            Confidence::Suspected,
            format!("The drive reports {} that its offline scan could not correct.", counted(n, "sector", "sectors")),
            format!("ATA attribute 198 Offline_Uncorrectable raw = {n}"),
            Vec::new(),
            &[BACKUP_HINT, SCAN_HINT],
        );
    }
    if let Some(n) = count(&h.reallocated_sectors).filter(|n| *n > 0) {
        let grew = prev.and_then(|p| count(&p.reallocated_sectors)).is_some_and(|pn| n > pn);
        b.push(
            "reallocated_sectors",
            format!("{m}: {} reported{}", counted(n, "reallocated sector", "reallocated sectors"), if grew { ", increased since the previous reading" } else { "" }),
            if grew { Severity::Warning } else { Severity::Notice },
            Confidence::Suspected,
            format!(
                "The drive has remapped {} to spare area. A small stable number is common; a growing one is more worth investigating.",
                counted(n, "sector", "sectors")
            ),
            format!("ATA attribute 5 Reallocated_Sector_Ct raw = {n}"),
            if prev.is_none() { no_baseline() } else { Vec::new() },
            &[SNAPSHOT_HINT, SCAN_HINT],
        );
    }

    // 4. Interface CRC errors: only a rising counter is evidence about the link.
    if let Some(n) = count(&h.crc_errors).filter(|n| *n > 0) {
        match prev.and_then(|p| count(&p.crc_errors)) {
            Some(pn) if n > pn => b.push(
                "crc_errors_rising",
                format!("{m}: interface CRC error count rose from {pn} to {n} (evidence worth investigating)"),
                Severity::Warning,
                Confidence::Suspected,
                "UDMA CRC errors count corrupted transfers on the SATA link (cable, connector, port or power), not media damage. \
                 A rising count suggests a link problem."
                    .into(),
                format!("ATA attribute 199 UDMA_CRC_Error_Count: {pn} -> {n}"),
                Vec::new(),
                &["Reseat or replace the SATA data cable and check the power connector, then watch whether the count still rises"],
            ),
            Some(_) => {}
            None => b.push(
                "crc_errors_present",
                format!("{m}: lifetime interface CRC error count is {n}, no baseline to tell whether it is rising"),
                Severity::Info,
                Confidence::Uncertain,
                "The counter is cumulative over the drive's life and never resets, so a non-zero value alone may be old.".into(),
                format!("ATA attribute 199 UDMA_CRC_Error_Count raw = {n}"),
                no_baseline(),
                &[SNAPSHOT_HINT],
            ),
        }
    }

    // 5. NVMe media / integrity.
    if let Some(n) = count(&h.media_errors).filter(|n| *n > 0) {
        b.push(
            "media_errors",
            format!(
                "{m}: {} reported (evidence worth investigating)",
                counted(n, "media and data integrity error", "media and data integrity errors")
            ),
            Severity::Warning,
            Confidence::Suspected,
            format!(
                "The NVMe controller reports {}.",
                counted(n, "unrecovered data-integrity or media error", "unrecovered data-integrity or media errors")
            ),
            format!("NVMe SMART log media_errors = {n}"),
            if prev.is_none() { no_baseline() } else { Vec::new() },
            &[BACKUP_HINT, SCAN_HINT, SNAPSHOT_HINT],
        );
    }

    // 6. Wear.
    if let Some(p) = h.wear.percentage_used.value().copied().filter(|p| *p >= 90.0) {
        b.push(
            "wear",
            format!("{m}: drive reports {p:.0} % of its rated endurance used"),
            Severity::Warning,
            Confidence::Suspected,
            "The drive's own endurance estimate is near or past its rated limit. Many drives keep working beyond 100 %, but the margin is gone.".into(),
            format!("NVMe SMART log percentage_used = {p:.0}"),
            Vec::new(),
            &[BACKUP_HINT, "Plan a replacement before relying on it for important data"],
        );
    } else if let Some(r) = h.wear.ata_life_remaining_pct.value().copied().filter(|r| *r <= 10.0) {
        let attr = h.wear.ata_wear_attribute.value().cloned().unwrap_or_default();
        b.push(
            "wear",
            format!("{m}: wear attribute {attr} reports {r:.0} % life remaining"),
            Severity::Warning,
            Confidence::Suspected,
            "The SSD's own wear indicator is near its end.".into(),
            format!("ATA attribute {attr} normalised value = {r:.0}"),
            Vec::new(),
            &[BACKUP_HINT, "Plan a replacement before relying on it for important data"],
        );
    }
    if let (Some(s), Some(t)) = (h.wear.available_spare_pct.value(), h.wear.spare_threshold_pct.value())
        && s < t
    {
        b.push(
            "spare_low",
            format!("{m}: available spare {s:.0} % is below the drive's threshold {t:.0} %"),
            Severity::Warning,
            Confidence::Suspected,
            "The controller reports that spare blocks have dropped under the level the manufacturer set for a warning."
                .into(),
            format!("available_spare = {s:.0}, available_spare_threshold = {t:.0}"),
            Vec::new(),
            &[BACKUP_HINT],
        );
    }

    // 7. NVMe critical warning bits.
    if let Some(bits) = h.critical_warning_bits().into_value().filter(|b| !b.is_empty()) {
        let serious = bits
            .iter()
            .any(|x| matches!(x, CriticalWarningBit::ReliabilityDegraded | CriticalWarningBit::ReadOnlyMode));
        let list: Vec<&str> = bits.iter().map(|x| x.describe()).collect();
        b.push(
            "critical_warning",
            format!(
                "{m}: NVMe critical {} set (evidence worth investigating)",
                if bits.len() == 1 { "warning flag" } else { "warning flags" }
            ),
            if serious { Severity::Error } else { Severity::Warning },
            Confidence::Suspected,
            format!("The controller sets critical-warning bits: {}.", list.join("; ")),
            format!("critical_warning = 0x{:02x}", h.critical_warning.value().copied().unwrap_or(0)),
            Vec::new(),
            &[BACKUP_HINT, SCAN_HINT],
        );
    }

    // 8. Temperature against the drive's own limits.
    let hw = ctx.hwmon;
    let temp = h.temperature_c.value().copied().or_else(|| hw.and_then(|t| t.composite_c.value().copied()));
    if let Some(t) = temp {
        let mut limits: Vec<(&str, f64, bool)> = Vec::new();
        let nvme = h.identity.protocol == DriveProtocol::Nvme;
        for (label, r, crit) in [
            (
                if nvme { "NVMe critical composite temperature threshold (CCTEMP)" } else { "critical temperature" },
                &h.temperature_limits.critical_c,
                true,
            ),
            (
                if nvme { "NVMe warning composite temperature threshold (WCTEMP)" } else { "temperature limit" },
                &h.temperature_limits.warning_c,
                false,
            ),
            ("recommended operating maximum", &h.temperature_limits.operating_max_c, false),
        ] {
            if let Some(v) = r.value() {
                limits.push((label, *v, crit));
            }
        }
        if let Some(hwm) = hw {
            if let Some(v) = hwm.crit_c.value() {
                limits.push(("critical temperature (hwmon)", *v, true));
            }
            if let Some(v) = hwm.max_c.value() {
                limits.push(("maximum temperature (hwmon)", *v, false));
            }
        }
        if let Some((label, lim, crit)) =
            limits.iter().filter(|(_, v, _)| t >= *v).max_by(|a, b| a.2.cmp(&b.2).then(a.1.total_cmp(&b.1))).copied()
        {
            b.push(
                "temperature_over_limit",
                format!("{m}: {t:.0} \u{b0}C is at or above the drive-reported {label} ({lim:.0} \u{b0}C)"),
                if crit { Severity::Error } else { Severity::Warning },
                Confidence::Suspected,
                "The drive's temperature reached a limit that the drive itself reports. Check airflow, heatsink contact and ambient temperature.".into(),
                format!("current {t:.1} \u{b0}C >= {label} {lim:.1} \u{b0}C"),
                Vec::new(),
                &["Check airflow/heatsink and read the temperature again under idle conditions"],
            );
        }
    }
    if hw.and_then(|t| t.alarm.value().copied()) == Some(true) {
        b.push(
            "temperature_alarm",
            format!("{m}: the NVMe hwmon driver reports a temperature alarm"),
            Severity::Warning,
            Confidence::Suspected,
            "The kernel driver exposes an alarm flag for the composite temperature.".into(),
            "hwmon temp1_alarm = 1".into(),
            Vec::new(),
            &["Check airflow/heatsink and read the temperature again"],
        );
    }
    let over_time = [
        ("warning_temp_time", &h.nvme_log.value().map(|l| l.warning_temp_time_min.clone())),
        ("critical_comp_time", &h.nvme_log.value().map(|l| l.critical_comp_time_min.clone())),
    ];
    for (name, r) in over_time {
        if let Some(n) = r.as_ref().and_then(count).filter(|n| *n > 0) {
            b.push(
                name,
                format!("{m}: the drive recorded {} above its {} composite temperature", counted(n, "minute", "minutes"), if name.starts_with("warning") { "warning" } else { "critical" }),
                if name.starts_with("critical") { Severity::Warning } else { Severity::Notice },
                Confidence::Suspected,
                "This is a lifetime counter kept by the drive; it says the drive ran hot at some point, not that it is hot now.".into(),
                format!("NVMe SMART log {name} = {n} min"),
                Vec::new(),
                &["Check airflow/heatsink"],
            );
        }
    }

    // 9. Error log.
    if let Some(n) = count(&h.error_log_count).filter(|n| *n > 0) {
        let nvme = h.nvme_log.is_value();
        b.push(
            "error_log",
            format!("{m}: the drive's error log has {}", counted(n, "entry", "entries")),
            if nvme { Severity::Info } else { Severity::Notice },
            if nvme { Confidence::Uncertain } else { Confidence::Suspected },
            if nvme {
                "NVMe error-log entries also record harmless events such as commands with invalid fields, so the count alone says little.".to_string()
            } else {
                "The ATA error log records commands the drive failed. The entries show what kind of error and when.".to_string()
            },
            format!("error log count = {n}"),
            if prev.is_none() { no_baseline() } else { Vec::new() },
            &[SNAPSHOT_HINT],
        );
    }

    // 10. Self-test history.
    if let Some(hist) = h.self_tests.history.value() {
        let failed: Vec<_> = hist.iter().filter(|e| matches!(e.result, SelfTestResult::Failed(_))).collect();
        if !failed.is_empty() {
            let detail: Vec<String> = failed
                .iter()
                .map(|e| {
                    let why = if let SelfTestResult::Failed(w) = &e.result { w.as_str() } else { "" };
                    let at = e.lifetime_hours.value().map_or_else(String::new, |h| format!(" at {h} power-on hours"));
                    let lba = e.failing_lba.value().map_or_else(String::new, |l| format!(", first error at LBA {l}"));
                    format!("{} - {why}{at}{lba}", e.kind_text)
                })
                .collect();
            b.push(
                "self_test_failed",
                format!(
                    "{m}: {} a failure (evidence worth investigating)",
                    counted(failed.len() as u64, "self-test log entry reports", "self-test log entries report")
                ),
                Severity::Warning,
                Confidence::Suspected,
                "The drive's self-test log records tests that ended with a failure status.".into(),
                detail.join("; "),
                Vec::new(),
                &[BACKUP_HINT, SCAN_HINT],
            );
        }
    }

    // 11. Unsafe shutdowns: only a trend means anything, and it is about power/crashes more than the drive.
    if let (Some(n), Some(pn)) = (count(&h.unsafe_shutdowns), prev.and_then(|p| count(&p.unsafe_shutdowns)))
        && n > pn
    {
        b.push(
                "unsafe_shutdowns_rising",
                format!("{m}: unsafe shutdown count rose by {} since the previous reading", n - pn),
                Severity::Info,
                Confidence::Uncertain,
                "The drive saw power removed without a shutdown command. Crashes, power loss or hard resets cause this; it is not a drive defect by itself.".into(),
                format!("unsafe shutdowns {pn} -> {n}"),
                Vec::new(),
                &[],
            );
    }
}

/// Produces evidence-framed findings for one drive reading.
///
/// Rules: drive-reported failing status; attributes failing now / in the past; pending, offline
/// uncorrectable and reallocated sectors; rising (or non-zero, no baseline) CRC errors; NVMe media errors,
/// percentage used >= 90 (or SSD life remaining <= 10%), spare below threshold, critical-warning bits,
/// temperature at/over a drive-reported limit, time above temperature thresholds; error log entries; failed
/// self-tests; rising unsafe shutdowns. All wording is "evidence worth investigating"; confidence is at most
/// `Suspected`. Every finding carries the exact figures as [`Evidence`] and what is missing for a better judgement.
///
/// Novelty: with `ctx.previous` a finding whose rule also fired on the previous reading is `Repeated`, otherwise
/// `New`. Without a previous reading everything is `New` (first observation; the core type has no
/// "first observed" state).
#[must_use]
pub fn assess_drive(h: &DriveHealth, ctx: &FindingContext<'_>) -> Vec<Finding> {
    let prev_rules: Option<HashSet<String>> = ctx.previous.map(rule_ids);
    let novelty_of = |rule: &str| match &prev_rules {
        Some(set) if set.contains(rule) => Novelty::Repeated,
        _ => Novelty::New,
    };
    let mut b = Builder { dev: dev_name(h), novelty_of: &novelty_of, out: Vec::new() };
    run_rules(h, ctx, &mut b);
    let mut out = b.out;
    out.sort_by_key(|f| f.severity.as_syslog());
    out
}

/// Short text (the disclaimer) every UI shows next to these findings.
#[must_use]
pub fn disclaimer() -> &'static str {
    HEALTH_DISCLAIMER
}
