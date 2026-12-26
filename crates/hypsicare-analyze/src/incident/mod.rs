//! Incident analysis: answers four questions about a window around an incident (a crash, a freeze, an
//! unexpected stop, or just a moment the user picked), with evidence for every claim and an explicit list of
//! what could not be examined.
//!
//! 1. **What changed?** Inventory (kernel, drivers, firmware), services, annotations and robust metric shifts.
//! 2. **What is the evidence?** Ranked [`Finding`]s. *Verified* means a deterministic mismatch, an explicit
//!    hardware-error report (machine check, uncorrectable memory error, fatal AER, a known hardware Xid,
//!    an I/O error) or an explicit kernel panic report, **as attributed to the kernel or a hardware channel
//!    by its collector**: the same words in a journal line, a log-file line, an annotation, a test or a
//!    network event are user-controlled text and never exceed *Uncertain*. *Suspected* means correlations and OS-level distress
//!    (out-of-memory kills, lockups, timeouts, thermal ramps). *Uncertain* means weak signals. Routine
//!    noise that earlier boots show at a similar rate is demoted.
//! 3. **What is missing?** Gaps, sensors that went silent, logs that were not read, history that scope hides.
//! 4. **Which tests would narrow it down?** Structured [`SuggestedTest`]s, never run by this crate.
//!
//! A quiet recording that merely stops is reported as *inconclusive*: nothing here claims a crash without
//! positive evidence (see [`crate::previous_run`] for the classification of how a recording ended).
//!
//! Clock-frequency changes are reported as descriptive observations and are never evidence: clocks move
//! with load and power state all the time. A sensor that was deliberately not read because its device was
//! asleep ([`Unavailable::Asleep`]) is not a lost sensor.

mod rules;
mod suggest;

pub use rules::{GroupKind, valid_block_device};
pub use suggest::{OfflineGuidance, SuggestedTest};

use crate::error::{AnalyzeError, Result};
use crate::inventory::Change;
use crate::previous_run::{CAVEAT_POWER_LOSS, CAVEAT_RECORDING_INTERRUPTION, scan_last_times};
use crate::query::window::MetricWindow;
use crate::query::{EventHit, GapItem, Query, ServiceChangeItem, SessionQuery, SnapshotPick, TestEntry, TestState};
use crate::recorder_notes::RecorderNotes;
use crate::stats::{finite, robust_shift, theil_sen_slope};
use hypsicare_core::{
    BootId, Confidence, EventFilter, EventOrigin, Evidence, Finding, MetricId, Novelty, SessionId, Severity, TimeRange,
    Unavailable, Unit, Verdict,
};
use hypsicare_store::SessionState;
use rules::Hit;
pub(crate) use rules::classify_event;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Events examined per analysis at most.
pub const MAX_ANALYSED_EVENTS: usize = 50_000;
/// Earlier boots consulted for "is this new?".
pub const MAX_HISTORY_BOOTS: usize = 8;
/// Events within this many milliseconds of the incident count as "near the incident".
pub const NEAR_INCIDENT_MS: i64 = 120_000;
/// A temperature rise at least this fast (degrees per minute) counts as a ramp.
pub const THERMAL_RAMP_C_PER_MIN: f64 = 3.0;
/// A ramp only matters above this temperature.
pub const THERMAL_RAMP_MIN_PEAK_C: f64 = 80.0;
/// A peak at or above this is reported even without a ramp.
pub const THERMAL_HOT_C: f64 = 95.0;
/// Memory pressure (PSI `some`/`full` average) at or above this percentage is reported.
pub const MEMORY_PRESSURE_PERCENT: f64 = 40.0;
/// RAM in use at or above this share of the total is reported as exhaustion.
pub const RAM_EXHAUSTION_FRACTION: f64 = 0.95;
/// Swap in use at or above this share of the swap size is reported as exhaustion.
pub const SWAP_EXHAUSTION_FRACTION: f64 = 0.90;
/// Video memory in use at or above this share of the total is reported as exhaustion.
pub const VRAM_EXHAUSTION_FRACTION: f64 = 0.97;
/// A supply voltage whose window mean falls this far (as a share) below its baseline median is a sag.
pub const VOLTAGE_SAG_FRACTION: f64 = 0.05;
/// Earlier boots whose metric levels are compared with the incident window.
pub const MAX_METRIC_HISTORY_BOOTS: usize = 4;
/// Only the last this many milliseconds of each earlier boot are read for the metric comparison.
pub const METRIC_HISTORY_TAIL_MS: i64 = 2 * 3_600_000;

/// What to analyse.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentRequest {
    /// The session.
    pub session: SessionId,
    /// The boot; default: the newest boot of the session.
    pub boot: Option<BootId>,
    /// The incident time (unix ms). Default: the last saved data (the later of the last metric sample and the
    /// newest event) if the boot did not end cleanly, otherwise no incident point (the last `before_minutes`
    /// are analysed).
    pub incident_ms: Option<i64>,
    /// Minutes before the incident that are analysed (default 10).
    pub before_minutes: u32,
    /// Minutes after the incident that are analysed (default 2).
    pub after_minutes: u32,
    /// Minutes before the analysed window that serve as the baseline (default 30).
    pub baseline_minutes: u32,
    /// At most this many findings are returned (default 12).
    pub max_findings: usize,
}

impl IncidentRequest {
    /// Defaults for `session`.
    #[must_use]
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            boot: None,
            incident_ms: None,
            before_minutes: 10,
            after_minutes: 2,
            baseline_minutes: 30,
            max_findings: 12,
        }
    }
}

/// The time ranges used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentWindows {
    /// The analysed window.
    pub incident: TimeRange,
    /// The baseline window before it (may be empty at the start of a boot).
    pub baseline: TimeRange,
    /// The incident point, if there is one.
    pub incident_point_ms: Option<i64>,
    /// Events within this many ms of the incident point are "near" it.
    pub near_ms: i64,
}

/// What a [`MetricShift`] was measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShiftBasis {
    /// The baseline window earlier in the same boot.
    BaselineWindow,
    /// The levels of the metric in earlier boots (one median per boot).
    EarlierBoots {
        /// How many earlier boots had the metric.
        boots: usize,
    },
}

/// A metric whose level differs between the baseline and the incident window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricShift {
    /// What it was compared with.
    pub basis: ShiftBasis,
    /// Metric.
    pub metric: MetricId,
    /// Unit.
    pub unit: Unit,
    /// Median of the baseline (of the per-boot medians for [`ShiftBasis::EarlierBoots`]).
    pub baseline_median: f64,
    /// Median of the incident window.
    pub window_median: f64,
    /// `window - baseline`.
    pub delta: f64,
    /// `delta` in robust standard deviations of the baseline (floored, finite).
    pub z: f64,
    /// Set when the shift must not be read as evidence (for example clock frequencies).
    pub note: Option<String>,
}

/// Inventory changes relevant to the incident.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventoryChanges {
    /// What was compared.
    pub compared: String,
    /// The changes (at most 60, notable ones first).
    pub changes: Vec<Change>,
    /// Number of notable changes in total.
    pub notable: u64,
}

/// Question 1: what changed.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct WhatChanged {
    /// Inventory differences (kernel, drivers, firmware, hardware).
    pub inventory: Option<InventoryChanges>,
    /// Service state changes in the analysed window (at most 50).
    pub services: Vec<ServiceChangeItem>,
    /// Metric level shifts (at most 20, largest first).
    pub metric_shifts: Vec<MetricShift>,
    /// Notes the user made in the window (at most 20).
    pub annotations: Vec<EventHit>,
}

/// A candidate explanation with what speaks for and against it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hypothesis {
    /// Short statement.
    pub title: String,
    /// Strongest supporting confidence, but never more than `Suspected`: a hypothesis is a candidate cause, and
    /// only the findings that support it can be verified.
    pub confidence: Confidence,
    /// Finding ids that support it.
    pub supported_by: Vec<String>,
    /// What speaks against it or weakens it.
    pub against: Vec<String>,
}

/// How far the evidence goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssessmentState {
    /// Nothing in the recording explains the incident.
    Inconclusive,
    /// Only weak signals.
    WeakSignalsOnly,
    /// Suspected causes exist; alternatives remain.
    SuspectedCause,
    /// At least one explicit hardware-error or kernel-failure report.
    VerifiedFaultReport,
}

/// The overall reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentAssessment {
    /// State.
    pub state: AssessmentState,
    /// One honest sentence.
    pub headline: String,
    /// Number of verified findings.
    pub verified: usize,
    /// Number of suspected findings.
    pub suspected: usize,
    /// Number of uncertain findings.
    pub uncertain: usize,
}

/// The report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncidentReport {
    /// Session analysed.
    pub session: SessionId,
    /// Boot analysed.
    pub boot_id: Option<BootId>,
    /// The ranges used.
    pub windows: IncidentWindows,
    /// Question 1.
    pub what_changed: WhatChanged,
    /// Question 2: ranked findings.
    pub findings: Vec<Finding>,
    /// Question 3: what is missing or could not be examined.
    pub missing: Vec<String>,
    /// Question 4: structured follow-up tests.
    pub suggested_tests: Vec<SuggestedTest>,
    /// Question 4, part two: tests the application cannot run itself (for example a memory tester that
    /// boots on its own), as advice.
    pub offline_guidance: Vec<OfflineGuidance>,
    /// The overall reading.
    pub assessment: IncidentAssessment,
    /// Candidate explanations, strongest first.
    pub hypotheses: Vec<Hypothesis>,
    /// Fixed statements about the limits of this kind of analysis.
    pub caveats: Vec<String>,
    /// Things looked at and deliberately not used as evidence, with the reason.
    pub excluded: Vec<String>,
}

/// Inputs of the novelty decision for one kind of event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NoveltyInputs {
    pub(crate) near_incident: bool,
    pub(crate) earlier_boots: usize,
    pub(crate) earlier_boots_with_event: usize,
    pub(crate) current_rate_per_hour: f64,
    pub(crate) earlier_mean_rate_per_hour: f64,
    pub(crate) rate_factor: f64,
}

/// The novelty decision. This is a local mirror of `decide_novelty` in
/// `hypsicare-sysmgmt/src/stability/analysis.rs` (line 222 at the time of writing): this crate must not
/// depend on sysmgmt (the MCP server links both). Near an incident wins; no history or never seen before is
/// `New`; seen in at least half of the earlier boots at a rate no more than `rate_factor` times the earlier
/// average is `Routine`; everything else is `Repeated`.
pub(crate) fn decide_novelty(i: &NoveltyInputs) -> Novelty {
    if i.near_incident {
        Novelty::NearIncident
    } else if i.earlier_boots == 0 || i.earlier_boots_with_event == 0 {
        Novelty::New
    } else if i.earlier_boots_with_event * 2 >= i.earlier_boots
        && i.current_rate_per_hour <= i.rate_factor * i.earlier_mean_rate_per_hour
    {
        Novelty::Routine
    } else {
        Novelty::Repeated
    }
}

fn conf_rank(c: Confidence) -> u8 {
    match c {
        Confidence::Verified => 0,
        Confidence::Suspected => 1,
        Confidence::Uncertain => 2,
        Confidence::Unknown => 3,
    }
}

fn novelty_rank(n: Novelty) -> u8 {
    match n {
        Novelty::NearIncident => 0,
        Novelty::New => 1,
        Novelty::Repeated => 2,
        Novelty::Routine => 3,
        Novelty::Unknown => 4,
    }
}

fn more_severe(a: Severity, b: Severity) -> Severity {
    if a.as_syslog() <= b.as_syslog() { a } else { b }
}

fn hours(range: TimeRange) -> f64 {
    (range.len_ms().max(0) as f64 / 3_600_000.0).max(1.0)
}

struct EarlierBoot {
    counts: BTreeMap<GroupKind, u64>,
    hours: f64,
}

type EarlierSpan = (i64, SessionId, TimeRange, BootId);

/// Up to [`MAX_HISTORY_BOOTS`] boots visible in scope that started before `boot_start_ms`, oldest first.
fn earlier_spans(q: &Query, sq: &SessionQuery, boot_start_ms: i64) -> Result<Vec<EarlierSpan>> {
    let mut spans: Vec<EarlierSpan> = Vec::new();
    for s in sq.boot_spans()? {
        if s.start.wall_ms < boot_start_ms {
            spans.push((s.start.wall_ms, sq.id().clone(), s.range(), s.boot_id));
        }
    }
    for s in q.earlier_sessions(sq.id())? {
        let Ok(other) = q.session(&s.id) else { continue };
        for b in other.boot_spans()? {
            if b.start.wall_ms < boot_start_ms {
                spans.push((b.start.wall_ms, s.id.clone(), b.range(), b.boot_id));
            }
        }
    }
    spans.sort_by(|a, b| (a.0, &a.1, &a.3).cmp(&(b.0, &b.1, &b.3)));
    spans.dedup_by(|a, b| a.1 == b.1 && a.3 == b.3);
    let keep = spans.len().saturating_sub(MAX_HISTORY_BOOTS);
    Ok(spans.into_iter().skip(keep).collect())
}

/// Counts of recognised event kinds in up to [`MAX_HISTORY_BOOTS`] earlier boots visible in scope.
fn earlier_boots(
    q: &Query,
    sq: &SessionQuery,
    boot_start_ms: i64,
    missing: &mut Vec<String>,
) -> Result<Vec<EarlierBoot>> {
    let spans = earlier_spans(q, sq, boot_start_ms)?;
    let mut out = Vec::new();
    let all_tags: Vec<hypsicare_core::EventTag> = ALL_KINDS.iter().flat_map(|k| k.tags().iter().copied()).collect();
    for (_, id, range, boot) in spans {
        let Ok(other) = q.session(&id) else { continue };
        let filter = EventFilter { range: Some(range), tags: all_tags.clone(), ..EventFilter::any() };
        let (hits, truncated) = other.collect_events(&filter, 20_000)?;
        if truncated {
            missing.push(format!("history of boot {boot} was truncated at 20000 events"));
        }
        let mut counts: BTreeMap<GroupKind, u64> = BTreeMap::new();
        for h in hits {
            if h.event.boot_id.as_ref().is_some_and(|b| b != &boot) {
                continue;
            }
            if let Some(hit) = classify_event(&h.event) {
                *counts.entry(hit.kind).or_insert(0) += 1;
            }
        }
        out.push(EarlierBoot { counts, hours: hours(range) });
    }
    Ok(out)
}

pub(crate) const ALL_KINDS: [GroupKind; 20] = [
    GroupKind::MachineCheck,
    GroupKind::MemoryUncorrected,
    GroupKind::MemoryCorrected,
    GroupKind::PcieFatal,
    GroupKind::PcieNonFatal,
    GroupKind::PcieCorrected,
    GroupKind::GpuXid,
    GroupKind::GpuReset,
    GroupKind::StorageIoError,
    GroupKind::StorageTimeout,
    GroupKind::FilesystemError,
    GroupKind::OutOfMemory,
    GroupKind::ThermalEvent,
    GroupKind::Lockup,
    GroupKind::Watchdog,
    GroupKind::Panic,
    GroupKind::UnitFailed,
    GroupKind::ProcessCrash,
    GroupKind::KernelWarn,
    GroupKind::LinkDown,
];

struct Group {
    kind: GroupKind,
    detail: Option<String>,
    strength: Confidence,
    meaning: Option<&'static str>,
    count: u64,
    severity: Severity,
    first_ms: i64,
    last_ms: i64,
    origins: Vec<EventOrigin>,
    near: bool,
    also_in_baseline: u64,
}

/// Builds the incident report.
///
/// All data is read through `q`, so nothing outside its scope can appear in the report; history that the
/// scope hides is reported under `missing`, never as "new".
///
/// # Errors
/// [`AnalyzeError::OutOfScope`], [`AnalyzeError::UnknownSession`], [`AnalyzeError::NotApplicable`] (the
/// session holds no time or the boot is unknown), store failures and cancellation.
pub fn build_incident(q: &Query, req: &IncidentRequest) -> Result<IncidentReport> {
    let sq = q.session(&req.session)?;
    let summary = sq.summary();
    let spans = sq.boot_spans()?;
    let span = match &req.boot {
        Some(b) => Some(spans.iter().find(|s| &s.boot_id == b).ok_or_else(|| {
            AnalyzeError::NotApplicable(format!("boot {b} was not recorded in session {}", req.session))
        })?),
        None => spans.last(),
    };
    let boot_range = match span {
        Some(s) => s.range(),
        None => summary
            .span
            .ok_or_else(|| AnalyzeError::NotApplicable("the session holds no records with a time".into()))?,
    };
    let boot_id = span.map(|s| s.boot_id.clone()).or_else(|| req.boot.clone());
    let is_last = span.is_none_or(|s| s.is_last);
    let ended_cleanly = is_last && matches!(summary.state, Some(SessionState::EndedCleanly(_)));
    // A recording that is still being written has not ended at all: nothing is "interrupted" in it.
    let live = is_last && (sq.is_active() || matches!(summary.state, Some(SessionState::Active)));
    if let Some(ms) = req.incident_ms
        && (ms < boot_range.start_ms || ms >= boot_range.end_ms)
    {
        return Err(AnalyzeError::InvalidRequest(format!(
            "the incident time {} lies outside the recorded boot ({} to {})",
            hypsicare_core::time::format_rfc3339_ms(ms),
            hypsicare_core::time::format_rfc3339_ms(boot_range.start_ms),
            hypsicare_core::time::format_rfc3339_ms(boot_range.end_ms.saturating_sub(1)),
        )));
    }
    let mut missing: Vec<String> = Vec::new();
    let mut excluded: Vec<String> = Vec::new();
    if !q.scope().is_all() {
        missing.push(format!("the sharing scope ({}) limits what was examined", q.scope().describe()));
    }
    if live {
        missing.push("the session is still being recorded; the analysed window ends at the latest saved record".into());
    }

    // Windows.
    let (last_sample, last_record) =
        if is_last { (sq.last_sample(), sq.last_record()) } else { scan_last_times(&sq, boot_range)? };
    // The end of the recording is its last saved *data*: a recording can go on writing events long after the
    // metrics stopped (events-only mode, metrics switched off), and a default analysis anchored at the last
    // sample would never look at that tail.
    let last_data = crate::previous_run::last_data_time(&sq, boot_range, last_sample)?.or(last_record);
    let last_ms = last_data.map(|t| t.wall_ms);
    if let (Some(smp), Some(end)) = (last_sample, last_data) {
        let silent = end.wall_ms.saturating_sub(smp.wall_ms);
        let interval = span.map_or(1000, |s| i64::try_from(s.metrics_interval_ms).unwrap_or(i64::MAX));
        if silent > interval.saturating_mul(3).max(60_000) {
            missing.push(format!(
                "metric samples stopped {} before the recording ended (events were still being saved): the analysed window ends at the last saved event, and no metric samples lie in its last part",
                crate::previous_run::human_ms(silent)
            ));
        }
    }
    let notes = RecorderNotes::scan(&sq, boot_range)?;
    missing.extend(notes.missing_lines("boot"));
    let point = req.incident_ms.or(if ended_cleanly || live { None } else { last_ms });
    let anchor = point.or(last_ms).unwrap_or(boot_range.end_ms.saturating_sub(1));
    let before = i64::from(req.before_minutes.max(1)) * 60_000;
    let after = if point.is_some() { i64::from(req.after_minutes) * 60_000 } else { 0 };
    let win_start = anchor.saturating_sub(before).max(boot_range.start_ms);
    let win_end = anchor.saturating_add(after).saturating_add(1).min(boot_range.end_ms.max(anchor.saturating_add(1)));
    let incident_win = TimeRange::new(win_start, win_end.max(win_start));
    let base_start = win_start.saturating_sub(i64::from(req.baseline_minutes.max(1)) * 60_000).max(boot_range.start_ms);
    let baseline_win = TimeRange::new(base_start, win_start);
    if baseline_win.len_ms() < 60_000 {
        missing.push("the boot has less than a minute of data before the analysed window, so there is no baseline to compare with".into());
    }
    let windows = IncidentWindows {
        incident: incident_win,
        baseline: baseline_win,
        incident_point_ms: point,
        near_ms: NEAR_INCIDENT_MS,
    };

    // Events.
    let filter = EventFilter { range: Some(TimeRange::new(base_start, win_end)), ..EventFilter::any() };
    let (hits, truncated) = sq.collect_events(&filter, MAX_ANALYSED_EVENTS)?;
    if truncated {
        missing.push(format!("more than {MAX_ANALYSED_EVENTS} events lie in the window; only the first were examined"));
    }
    let in_boot =
        |e: &hypsicare_core::Event| boot_id.as_ref().is_none_or(|b| e.boot_id.as_ref().is_none_or(|eb| eb == b));
    let mut groups: BTreeMap<(GroupKind, Option<String>), Group> = BTreeMap::new();
    let mut baseline_counts: BTreeMap<(GroupKind, Option<String>), u64> = BTreeMap::new();
    let mut annotations: Vec<EventHit> = Vec::new();
    for h in hits {
        if !in_boot(&h.event) {
            continue;
        }
        let ms = h.event.ts.wall_ms;
        if crate::timeline::is_annotation_event(&h.event) && incident_win.contains(ms) && annotations.len() < 20 {
            annotations.push(h.clone());
        }
        let Some(Hit { kind, strength, detail, meaning }) = classify_event(&h.event) else { continue };
        let key = (kind, detail.clone());
        if !incident_win.contains(ms) {
            if baseline_win.contains(ms) {
                *baseline_counts.entry(key).or_insert(0) += 1;
            }
            continue;
        }
        let near = point.is_some_and(|p| (ms - p).abs() <= NEAR_INCIDENT_MS);
        let g = groups.entry(key).or_insert_with(|| Group {
            kind,
            detail,
            strength,
            meaning,
            count: 0,
            severity: h.event.severity,
            first_ms: ms,
            last_ms: ms,
            origins: Vec::new(),
            near: false,
            also_in_baseline: 0,
        });
        if conf_rank(strength) < conf_rank(g.strength) {
            g.strength = strength;
            g.meaning = meaning;
        }
        g.count += 1;
        g.severity = more_severe(g.severity, h.event.severity);
        g.first_ms = g.first_ms.min(ms);
        g.last_ms = g.last_ms.max(ms);
        g.near |= near;
        if g.origins.len() < 10 {
            g.origins.push(h.event.origin.clone());
        }
    }
    for (k, g) in &mut groups {
        g.also_in_baseline = baseline_counts.get(k).copied().unwrap_or(0);
    }

    // History for novelty.
    let history =
        if groups.is_empty() { Vec::new() } else { earlier_boots(q, &sq, boot_range.start_ms, &mut missing)? };
    if !groups.is_empty() && history.is_empty() {
        missing.push(
            "no earlier boot is visible, so whether these reports are new or routine for this machine cannot be judged"
                .into(),
        );
    }

    // Findings from events.
    let mut findings: Vec<Finding> = Vec::new();
    let mut tests_out: Vec<SuggestedTest> = Vec::new();
    let mut offline: Vec<OfflineGuidance> = Vec::new();
    let window_hours = hours(TimeRange::new(base_start, win_end));
    for g in groups.values() {
        let underlying: Option<Novelty> = if history.is_empty() {
            None
        } else {
            let with: Vec<&EarlierBoot> =
                history.iter().filter(|b| b.counts.get(&g.kind).copied().unwrap_or(0) > 0).collect();
            let mean_rate = if with.is_empty() {
                0.0
            } else {
                with.iter().map(|b| b.counts[&g.kind] as f64 / b.hours).sum::<f64>() / with.len() as f64
            };
            Some(decide_novelty(&NoveltyInputs {
                near_incident: false,
                earlier_boots: history.len(),
                earlier_boots_with_event: with.len(),
                current_rate_per_hour: g.count as f64 / window_hours,
                earlier_mean_rate_per_hour: mean_rate,
                rate_factor: 3.0,
            }))
        };
        // Near the incident wins for display; the underlying decision still decides "routine".
        let novelty = if g.near { Novelty::NearIncident } else { underlying.unwrap_or(Novelty::Unknown) };
        let routine = underlying == Some(Novelty::Routine);
        let mut confidence = g.strength;
        let mut notes: Vec<String> = Vec::new();
        let mut novelty = novelty;
        if routine && !matches!(g.strength, Confidence::Verified) {
            confidence = Confidence::Uncertain;
            excluded.push(format!(
                "{}: seen in earlier boots at a similar rate, so it is not treated as evidence",
                g.kind.slug()
            ));
        } else if routine {
            // An explicit report stays what it is (verified), but a report this machine logs in every boot is not
            // what explains *this* incident: it does not drive the assessment and says so.
            novelty = Novelty::Routine;
            notes.push("verified report, but routine on this machine: earlier boots log it at a similar rate, so it does not by itself explain this incident".into());
            excluded.push(format!(
                "{}: a verified report, but seen in earlier boots at a similar rate, so it is not treated as the explanation",
                g.kind.slug()
            ));
        }
        if matches!(g.kind, GroupKind::StorageIoError | GroupKind::StorageTimeout) && g.detail.is_none() {
            notes.push("the log line does not name a usable device, so no device-specific test is suggested".into());
        }
        if g.kind == GroupKind::GpuXid && g.meaning.is_none() {
            notes.push("this Xid code is not in this build's table of known codes".into());
        }
        let id = match &g.detail {
            Some(d) => format!("{}.{}", g.kind.slug(), d),
            None => g.kind.slug().to_string(),
        };
        let label = g.meaning.unwrap_or("the system logged this kind of report");
        let detail_text = g.detail.as_deref().map(|d| format!(" ({d})")).unwrap_or_default();
        let mut summary = format!(
            "{label}{detail_text}: {} between {} and {}. This is what the log says happened; it does not by itself show which part is at fault.",
            crate::counted(g.count, "report", "reports"),
            hypsicare_core::time::format_rfc3339_ms(g.first_ms),
            hypsicare_core::time::format_rfc3339_ms(g.last_ms),
        );
        if g.also_in_baseline > 0 {
            summary.push_str(&format!(
                " The same kind of report also appears {} in the {} before.",
                crate::counted(g.also_in_baseline, "time", "times"),
                crate::counted(req.baseline_minutes, "minute", "minutes")
            ));
        }
        // A routine report earns no test. Kinds that are weak signals by nature (a link drop, a crashed
        // program, a failed unit) still get their cheap follow-up so the user has a next step.
        let weak_kind = matches!(
            g.kind,
            GroupKind::LinkDown | GroupKind::ProcessCrash | GroupKind::UnitFailed | GroupKind::PcieCorrected
        );
        if !routine && (confidence != Confidence::Uncertain || weak_kind) {
            suggest::for_finding(g.kind, g.detail.as_deref(), &id, &mut tests_out);
            if confidence != Confidence::Uncertain {
                suggest::offline_for(g.kind, &id, &mut offline);
            }
        }
        let next_tests = tests_out.iter().filter(|t| t.for_findings.contains(&id)).map(|t| t.id.clone()).collect();
        findings.push(Finding {
            id: id.clone(),
            title: title_of(g),
            confidence,
            severity: g.severity,
            summary,
            evidence: vec![Evidence {
                description: crate::counted(g.count, "matching log event", "matching log events"),
                events: g.origins.clone(),
                metrics: Vec::new(),
                test: None,
            }],
            missing: notes,
            next_tests,
            novelty,
        });
    }

    // Metrics.
    let mut shifts = metric_findings(&sq, &windows, &mut findings, &mut tests_out, &mut missing, &mut excluded)?;
    shifts.extend(earlier_boot_shifts(q, &sq, boot_range.start_ms, &windows, &mut missing)?);

    // Tests recorded in the window.
    test_findings(&sq, &windows, &mut findings, &mut tests_out, &mut offline, &mut missing)?;

    // Services, inventory, gaps, recovery.
    let mut services = sq.service_changes(Some(incident_win))?;
    service_findings(&services, &mut findings, &mut tests_out);
    services.truncate(50);
    let inventory = inventory_changes(q, &sq, &mut missing)?;
    let gaps = sq.gaps(Some(TimeRange::new(base_start, win_end)))?;
    for g in gaps.gaps.iter().take(10) {
        missing.push(describe_gap(g));
    }
    if gaps.skipped_frames > 0 {
        missing.push(format!(
            "{} could not be read; some gaps may be missing from this report",
            crate::counted(gaps.skipped_frames, "damaged gap record", "damaged gap records")
        ));
    }
    match &summary.recovery {
        Some(r) if is_last && r.newest_segment_torn_bytes > 0 => missing.push(format!(
            "the last write of the recording is incomplete ({} bytes unreadable at its end): the very last data was not saved. A killed recorder, a full disk or a machine that stopped each leave this; it does not say which",
            r.newest_segment_torn_bytes
        )),
        None => missing.push(
            "how the recording ended (end record, torn final write) lies outside the shared view and is not shown"
                .into(),
        ),
        _ => {}
    }
    missing
        .push("only events the recorder stored were examined; the system journal itself was not consulted here".into());

    // Rank and trim.
    let mut seen = BTreeSet::new();
    findings.retain(|f| seen.insert(f.id.clone()));
    findings.sort_by(|a, b| {
        (conf_rank(a.confidence), novelty_rank(a.novelty), a.severity.as_syslog(), &a.id).cmp(&(
            conf_rank(b.confidence),
            novelty_rank(b.novelty),
            b.severity.as_syslog(),
            &b.id,
        ))
    });
    if findings.len() > req.max_findings {
        missing.push(format!(
            "{} left out (limit {})",
            crate::counted(findings.len() - req.max_findings, "lower-ranked finding was", "lower-ranked findings were"),
            req.max_findings
        ));
        findings.truncate(req.max_findings);
    }
    let kept: BTreeSet<String> = findings.iter().map(|f| f.id.clone()).collect();
    let mut suggested: Vec<SuggestedTest> = tests_out
        .into_iter()
        .filter_map(|mut t| {
            t.for_findings.retain(|f| kept.contains(f));
            (!t.for_findings.is_empty()).then_some(t)
        })
        .collect();
    suggested.sort_by(|a, b| a.id.cmp(&b.id));
    for f in &mut findings {
        f.next_tests.retain(|t| suggested.iter().any(|s| &s.id == t));
    }

    let assessment = assess(&findings, ended_cleanly, live);
    offline.retain_mut(|g| {
        g.for_findings.retain(|f| kept.contains(f));
        !g.for_findings.is_empty()
    });
    offline.sort_by(|a, b| a.id.cmp(&b.id));
    let hypotheses = hypotheses(&findings);
    let mut caveats = vec!["A log line or a metric shows what the system reported at that time. It does not prove which component is at fault.".to_string()];
    if !ended_cleanly && is_last && !live {
        caveats.push(CAVEAT_RECORDING_INTERRUPTION.to_string());
        caveats.push(CAVEAT_POWER_LOSS.to_string());
    }
    missing.sort();
    missing.dedup();
    excluded.sort();
    excluded.dedup();

    shifts.sort_by(|a, b| {
        (a.note.is_some(), -a.z.abs())
            .partial_cmp(&(b.note.is_some(), -b.z.abs()))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.metric.cmp(&b.metric))
    });
    shifts.truncate(20);
    annotations.sort_by_key(|h| h.event.ts);

    Ok(IncidentReport {
        session: req.session.clone(),
        boot_id,
        windows,
        what_changed: WhatChanged { inventory, services, metric_shifts: shifts, annotations },
        findings,
        missing,
        suggested_tests: suggested,
        offline_guidance: offline,
        assessment,
        hypotheses,
        caveats,
        excluded,
    })
}

fn describe_gap(g: &GapItem) -> String {
    format!(
        "the recording has a gap from {} to {} ({} s): {}",
        hypsicare_core::time::format_rfc3339_ms(g.from_ms),
        hypsicare_core::time::format_rfc3339_ms(g.to_ms),
        g.duration_ms / 1000,
        crate::trust::keep(&g.reason).replace(['\n', '\r'], " ")
    )
}

fn title_of(g: &Group) -> String {
    let base = match g.kind {
        GroupKind::MachineCheck => "Machine-check exception reported",
        GroupKind::MemoryUncorrected => "Uncorrectable memory error reported",
        GroupKind::MemoryCorrected => "Corrected memory errors reported",
        GroupKind::PcieFatal => "Fatal PCIe error reported",
        GroupKind::PcieNonFatal => "PCIe error reported",
        GroupKind::PcieCorrected => "Corrected PCIe errors reported",
        GroupKind::GpuXid => "GPU driver reported an Xid error",
        GroupKind::GpuReset => "GPU or driver reset",
        GroupKind::StorageIoError => "Storage I/O error reported",
        GroupKind::StorageTimeout => "Storage timeouts or resets",
        GroupKind::FilesystemError => "Filesystem error reported",
        GroupKind::OutOfMemory => "Out-of-memory kills",
        GroupKind::ThermalEvent => "Thermal limit reported",
        GroupKind::Lockup => "Kernel lockup or stall reported",
        GroupKind::Watchdog => "Watchdog fired",
        GroupKind::Panic => "Kernel panic or oops reported",
        GroupKind::UnitFailed => "A service failed",
        GroupKind::ProcessCrash => "A process crashed",
        GroupKind::KernelWarn => "Kernel warning",
        GroupKind::LinkDown => "A network link went down",
    };
    match (&g.detail, g.kind) {
        (Some(d), GroupKind::GpuXid) => format!("{base} (code {d})"),
        (Some(d), _) => format!("{base} ({d})"),
        (None, _) => base.to_string(),
    }
}

fn metric_floor(unit: Unit, baseline_median: f64) -> f64 {
    let rel = 0.05 * baseline_median.abs();
    match unit {
        Unit::Celsius => 1.0,
        Unit::Watts | Unit::Percent => 2.0,
        Unit::Rpm => 50.0,
        Unit::Bytes => (0.02 * baseline_median.abs()).max(1_048_576.0),
        _ => rel.max(1e-9),
    }
}

fn metric_findings(
    sq: &SessionQuery,
    w: &IncidentWindows,
    findings: &mut Vec<Finding>,
    tests_out: &mut Vec<SuggestedTest>,
    missing: &mut Vec<String>,
    excluded: &mut Vec<String>,
) -> Result<Vec<MetricShift>> {
    let range = TimeRange::new(w.baseline.start_ms, w.incident.end_ms);
    let mw = sq.metric_window(range, 600, &|_| true)?;
    if mw.skipped_frames > 0 {
        let damaged = crate::counted(mw.skipped_frames, "damaged metric frame was", "damaged metric frames were");
        missing.push(format!("{damaged} skipped"));
    }
    let mut shifts = Vec::new();
    for (id, acc) in &mw.metrics {
        let unit = acc.entry.unit;
        let base: Vec<f64> = acc.means_in(&mw, &w.baseline).into_iter().map(|p| p.1).collect();
        let win_pts = acc.means_in(&mw, &w.incident);
        if win_pts.is_empty() {
            if base.is_empty() {
                continue;
            }
            let only_asleep = acc.unavailable.iter().all(|(k, n)| *k == Unavailable::Asleep || *n == 0);
            if only_asleep && acc.unavailable.values().sum::<u64>() > 0 {
                excluded.push(format!("{id}: not read in the window because its device was asleep (deliberately not read, not a lost sensor)"));
            } else {
                let why: Vec<String> =
                    acc.unavailable.iter().filter(|(_, n)| **n > 0).map(|(k, n)| format!("{k:?} x{n}")).collect();
                missing.push(format!(
                    "{id} had values before the window but none inside it{}",
                    if why.is_empty() { String::new() } else { format!(" ({})", why.join(", ")) }
                ));
            }
            continue;
        }
        let win: Vec<f64> = win_pts.iter().map(|p| p.1).collect();
        if let Some(bm) = crate::stats::median(&base)
            && let Some(sh) = robust_shift(&base, &win, metric_floor(unit, bm))
        {
            let floor = metric_floor(unit, bm);
            if let (Some(delta), Some(z)) = (finite(sh.delta), finite(sh.z))
                && z.abs() >= 6.0
                && delta.abs() >= 3.0 * floor
            {
                shifts.push(MetricShift {
                    basis: ShiftBasis::BaselineWindow,
                    metric: id.clone(),
                    unit,
                    baseline_median: sh.baseline_median,
                    window_median: sh.window_median,
                    delta,
                    z,
                    note: (unit == Unit::Hertz)
                        .then(|| "clock frequency changes are descriptive only and are never evidence".to_string()),
                });
            }
        }
        let peak = acc.extremes_in(&mw, &w.incident);
        match unit {
            Unit::Celsius => {
                let t0 = win_pts.first().map_or(0, |p| p.0);
                let pts: Vec<(f64, f64)> = win_pts.iter().map(|(t, v)| ((*t - t0) as f64 / 1000.0, *v)).collect();
                let per_min = theil_sen_slope(&pts).map(|s| s * 60.0).and_then(finite);
                let peak_c = peak.map(|p| p.1);
                let ramp = per_min.is_some_and(|r| r >= THERMAL_RAMP_C_PER_MIN)
                    && peak_c.is_some_and(|p| p >= THERMAL_RAMP_MIN_PEAK_C);
                let hot = peak_c.is_some_and(|p| p >= THERMAL_HOT_C);
                if (ramp || hot)
                    && let Some(pc) = peak_c
                {
                    let fid = format!("thermal-ramp.{}", stable_id(id));
                    let text = match per_min {
                        Some(r) if ramp => format!(
                            "{id} rose about {r:.1} degrees C per minute and peaked at {pc:.1} degrees C in the analysed window."
                        ),
                        _ => format!("{id} reached {pc:.1} degrees C in the analysed window."),
                    };
                    suggest::for_thermal_ramp(&fid, tests_out);
                    let next =
                        tests_out.iter().filter(|t| t.for_findings.contains(&fid)).map(|t| t.id.clone()).collect();
                    findings.push(Finding {
                        id: fid,
                        title: format!("High or rising temperature ({id})"),
                        confidence: Confidence::Suspected,
                        severity: Severity::Warning,
                        summary: format!(
                            "{text} A temperature trend can contribute to a stop; it does not show that it caused it."
                        ),
                        evidence: vec![Evidence {
                            description: "temperature samples".into(),
                            events: Vec::new(),
                            metrics: vec![(id.clone(), w.incident)],
                            test: None,
                        }],
                        missing: vec!["the sensor's own limit for this device was not read".into()],
                        next_tests: next,
                        novelty: Novelty::Unknown,
                    });
                }
            }
            Unit::Percent if id.as_str().contains("psi.memory") => {
                if let Some((_, hi)) = peak
                    && hi >= MEMORY_PRESSURE_PERCENT
                {
                    findings.push(Finding {
                        id: format!("memory-pressure.{}", stable_id(id)),
                        title: format!("Heavy memory pressure ({id})"),
                        confidence: Confidence::Suspected,
                        severity: Severity::Warning,
                        summary: format!(
                            "{id} reached {hi:.0} percent: tasks spent that much time stalled waiting for memory."
                        ),
                        evidence: vec![Evidence {
                            description: "memory pressure samples".into(),
                            events: Vec::new(),
                            metrics: vec![(id.clone(), w.incident)],
                            test: None,
                        }],
                        missing: Vec::new(),
                        next_tests: Vec::new(),
                        novelty: Novelty::Unknown,
                    });
                }
            }
            Unit::Volts => {
                let name = id.as_str();
                if ["vcore", "core", "vid", "vddgfx", "gpu"].iter().any(|k| name.contains(k)) {
                    excluded.push(format!(
                        "{id}: a core voltage follows the load and clock state all the time; its changes are not evidence"
                    ));
                } else if base.len() >= 5
                    && let Some(bm) = crate::stats::median(&base)
                    && bm > 0.5
                    && let Some(low) = win.iter().copied().filter(|v| v.is_finite()).reduce(f64::min)
                    && (bm - low) / bm >= VOLTAGE_SAG_FRACTION
                {
                    let fid = format!("voltage-sag.{}", stable_id(id));
                    findings.push(Finding {
                        id: fid,
                        title: format!("Supply voltage dipped ({id})"),
                        confidence: Confidence::Uncertain,
                        severity: Severity::Notice,
                        summary: format!(
                            "{id} averaged {low:.3} V in its lowest stretch of the window, against a median of {bm:.3} V before ({:.1} percent lower). Supply rails dip under load; a dip is context, not proof of a failing supply.",
                            (bm - low) / bm * 100.0
                        ),
                        evidence: vec![Evidence {
                            description: "voltage samples".into(),
                            events: Vec::new(),
                            metrics: vec![(id.clone(), w.incident)],
                            test: None,
                        }],
                        missing: vec![
                            "the sensor's resolution and calibration are unknown; many boards report rails with a few percent error".into(),
                        ],
                        next_tests: Vec::new(),
                        novelty: Novelty::Unknown,
                    });
                }
            }
            Unit::None if id.as_str().starts_with("net.") && id.as_str().ends_with(".carrier") => {
                if let (Some(bm), Some((lo, _))) = (crate::stats::median(&base), peak)
                    && bm >= 1.0
                    && lo <= 0.0
                {
                    let stable = stable_id(id);
                    let seg_id = stable.trim_start_matches("net.").trim_end_matches(".carrier");
                    // The id keeps the opaque segment; the title names the interface by its label ("<name>
                    // carrier ...") when the segment is a hash, so a renamed interface stays recognisable.
                    let named =
                        acc.entry.label.split_whitespace().next().filter(|_| MetricId::is_opaque_segment(seg_id, "if"));
                    let seg = named
                        .map_or_else(|| id.as_str().trim_start_matches("net.").trim_end_matches(".carrier"), |n| n);
                    let fid = format!("network-dropout.{}", safe_id_part(seg_id));
                    suggest::for_finding(GroupKind::LinkDown, None, &fid, tests_out);
                    let next =
                        tests_out.iter().filter(|t| t.for_findings.contains(&fid)).map(|t| t.id.clone()).collect();
                    findings.push(Finding {
                        id: fid,
                        title: format!("Network link dropped ({seg})"),
                        confidence: Confidence::Uncertain,
                        severity: Severity::Notice,
                        summary: format!(
                            "The carrier of {seg} read down in the window after being up before. A dropped link can be a cable, a switch, the adapter or a power-saving feature; the recording does not say which."
                        ),
                        evidence: vec![Evidence {
                            description: "link carrier samples".into(),
                            events: Vec::new(),
                            metrics: vec![(id.clone(), w.incident)],
                            test: None,
                        }],
                        missing: vec!["why the link dropped is not in the metrics".into()],
                        next_tests: next,
                        novelty: Novelty::Unknown,
                    });
                }
            }
            Unit::Rpm => {
                if let (Some(bm), Some((_, hi))) = (crate::stats::median(&base), peak)
                    && bm >= 300.0
                    && hi <= 0.0
                {
                    findings.push(Finding {
                        id: format!("fan-stopped.{}", stable_id(id)),
                        title: format!("A fan reported 0 RPM ({id})"),
                        confidence: Confidence::Uncertain,
                        severity: Severity::Warning,
                        summary: format!(
                            "{id} read 0 RPM for the whole window after running at about {bm:.0} RPM before."
                        ),
                        evidence: vec![Evidence {
                            description: "fan speed samples".into(),
                            events: Vec::new(),
                            metrics: vec![(id.clone(), w.incident)],
                            test: None,
                        }],
                        missing: vec![
                            "a 0 reading can also be a sensor fault or a fan that is deliberately off".into(),
                        ],
                        next_tests: Vec::new(),
                        novelty: Novelty::Unknown,
                    });
                }
            }
            _ => {}
        }
    }
    exhaustion_findings(&mw, w, findings);
    Ok(shifts)
}

/// Keeps `[A-Za-z0-9_.:@-]`, replaces everything else, and caps the length: names that come from the system
/// (interfaces, units) go into finding ids.
/// The id a finding carries for a metric: ids recorded by earlier builds (mount points, interface and chip
/// names inside them) are rewritten to the opaque form a current build writes, so a finding id never embeds a
/// name the redactor would have to find inside a longer id.
fn stable_id(id: &MetricId) -> String {
    MetricId::rewrite_legacy(id.as_str()).unwrap_or_else(|| id.as_str().to_string())
}

fn safe_id_part(s: &str) -> String {
    s.chars()
        .take(64)
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '@' | '-') { c } else { '_' })
        .collect()
}

/// Unit names, states and other device- or log-supplied text shown in titles and summaries: kept whole (cost
/// bound only), one line, and not rewritten. A systemd-escaped name (`dev-disk-by\x2did-...`) must reach the
/// redactor as it is, and the redactor must see all of it before any consumer cuts it for display.
fn shown(s: &str) -> String {
    crate::trust::keep(s).replace(['\n', '\r'], " ")
}

/// A stable, opaque id part for untrusted text that must not appear in an id: 16 hex digits (FNV-1a of the text).
fn id_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// `true` for a state that is the failed state: the recorder writes `failed/failed` (active state / sub state).
fn is_failed_state(to: &str) -> bool {
    to.split('/').next().is_some_and(|a| a.trim().eq_ignore_ascii_case("failed"))
}

/// Share of `total` that `used` reached in `range`, as `(peak share, rising share per minute)`.
fn fill_level(mw: &MetricWindow, used: &str, total: &str, range: &TimeRange) -> Option<(f64, Option<f64>)> {
    let u = mw.metrics.get(&MetricId::new(used))?;
    let t = mw.metrics.get(&MetricId::new(total))?;
    let cap = t.extremes_in(mw, range)?.1;
    if !cap.is_finite() || cap <= 0.0 {
        return None;
    }
    let pts = u.means_in(mw, range);
    let peak = u.extremes_in(mw, range)?.1 / cap;
    let t0 = pts.first().map_or(0, |p| p.0);
    let xy: Vec<(f64, f64)> = pts.iter().map(|(x, v)| ((*x - t0) as f64 / 1000.0, v / cap)).collect();
    let slope = theil_sen_slope(&xy).map(|s| s * 60.0).and_then(finite);
    finite(peak).map(|p| (p, slope))
}

/// Memory, swap and video-memory exhaustion: the level reached and whether it was still rising.
fn exhaustion_findings(mw: &MetricWindow, w: &IncidentWindows, findings: &mut Vec<Finding>) {
    let mut push = |id: String, title: String, what: &str, metric: &str, peak: f64, slope: Option<f64>| {
        let rising = slope.filter(|s| *s >= 0.005).map_or(String::new(), |s| {
            format!(", still rising by about {:.1} percentage points per minute", s * 100.0)
        });
        findings.push(Finding {
            id,
            title,
            confidence: Confidence::Suspected,
            severity: Severity::Warning,
            summary: format!(
                "{what} reached {:.0} percent of its capacity in the analysed window{rising}. Running out of memory can make a system stall or kill programs; the metric does not say which program used it.",
                peak * 100.0
            ),
            evidence: vec![Evidence {
                description: "memory level samples".into(),
                events: Vec::new(),
                metrics: vec![(MetricId::new(metric), w.incident)],
                test: None,
            }],
            missing: vec!["which process held the memory is not in these metrics".into()],
            next_tests: Vec::new(),
            novelty: Novelty::Unknown,
        });
    };
    if let Some((p, s)) = fill_level(mw, "mem.used", "mem.total", &w.incident)
        && p >= RAM_EXHAUSTION_FRACTION
    {
        push("memory-exhaustion.ram".into(), "RAM nearly full".into(), "Memory in use", "mem.used", p, s);
    }
    if let Some((p, s)) = fill_level(mw, "swap.used", "swap.total", &w.incident)
        && p >= SWAP_EXHAUSTION_FRACTION
    {
        push("memory-exhaustion.swap".into(), "Swap nearly full".into(), "Swap in use", "swap.used", p, s);
    }
    let vram_prefixes: Vec<String> =
        mw.metrics.keys().filter_map(|k| k.as_str().strip_suffix(".vram.used").map(str::to_string)).take(8).collect();
    for prefix in vram_prefixes {
        let (used, total) = (format!("{prefix}.vram.used"), format!("{prefix}.vram.total"));
        if let Some((p, s)) = fill_level(mw, &used, &total, &w.incident)
            && p >= VRAM_EXHAUSTION_FRACTION
        {
            push(
                format!("vram-exhaustion.{}", safe_id_part(&prefix)),
                format!("Video memory nearly full ({prefix})"),
                "Video memory in use",
                &used,
                p,
                s,
            );
        }
    }
}

/// Service state changes become findings: a unit that entered the failed state, and (as one weak, ranked
/// last finding) the other changes inside the window. Unit names are untrusted and sanitised for ids.
fn service_findings(services: &[ServiceChangeItem], findings: &mut Vec<Finding>, tests_out: &mut Vec<SuggestedTest>) {
    let origin = |s: &ServiceChangeItem| EventOrigin::new(s.provenance.source.clone(), s.provenance.locator.clone());
    let mut failed: BTreeMap<String, Vec<&ServiceChangeItem>> = BTreeMap::new();
    for s in services.iter().filter(|s| is_failed_state(&s.to)) {
        failed.entry(shown(&s.unit)).or_default().push(s);
    }
    for (unit, items) in &failed {
        let fid = format!("unit-failed.{}", id_hash(unit));
        suggest::for_finding(GroupKind::UnitFailed, None, &fid, tests_out);
        let next = tests_out.iter().filter(|t| t.for_findings.contains(&fid)).map(|t| t.id.clone()).collect();
        findings.push(Finding {
            id: fid,
            title: format!("A service failed ({unit})"),
            confidence: Confidence::Uncertain,
            severity: Severity::Notice,
            summary: format!(
                "{unit} entered the failed state {} in the window. A failed service is usually a software problem; it matters here only because of when it happened.",
                crate::counted(items.len(), "time", "times")
            ),
            evidence: vec![Evidence {
                description: "service state changes".into(),
                events: items.iter().take(10).map(|s| origin(s)).collect(),
                metrics: Vec::new(),
                test: None,
            }],
            missing: vec!["why the unit failed is in its own log, which this report does not read".into()],
            next_tests: next,
            novelty: Novelty::Unknown,
        });
    }
    let others: Vec<&ServiceChangeItem> = services.iter().filter(|s| !is_failed_state(&s.to)).collect();
    if !others.is_empty() {
        let list: Vec<String> = others
            .iter()
            .take(5)
            .map(|s| format!("{}: {} to {}", shown(&s.unit), shown(&s.from), shown(&s.to)))
            .collect();
        findings.push(Finding {
            id: "service-changes".into(),
            title: "Services changed state".into(),
            confidence: Confidence::Uncertain,
            severity: Severity::Info,
            summary: format!(
                "{} in the window (first: {}). Services start and stop during normal use; they are listed because they fall in the window.",
                crate::counted(others.len(), "service state change", "service state changes"),
                list.join("; ")
            ),
            evidence: vec![Evidence {
                description: "service state changes".into(),
                events: others.iter().take(10).map(|s| origin(s)).collect(),
                metrics: Vec::new(),
                test: None,
            }],
            missing: Vec::new(),
            next_tests: Vec::new(),
            novelty: Novelty::Unknown,
        });
    }
}

/// Metric levels in the incident window against the levels in earlier boots (one median per boot over the
/// last two hours of each). Needs at least three earlier boots that have the metric; fewer is reported under
/// `missing`, not guessed.
fn earlier_boot_shifts(
    q: &Query,
    sq: &SessionQuery,
    boot_start_ms: i64,
    w: &IncidentWindows,
    missing: &mut Vec<String>,
) -> Result<Vec<MetricShift>> {
    let spans = earlier_spans(q, sq, boot_start_ms)?;
    let spans: Vec<_> = spans.into_iter().rev().take(MAX_METRIC_HISTORY_BOOTS).collect();
    let cur = sq.metric_window(w.incident, 120, &|_| true)?;
    if spans.is_empty() {
        missing.push("no earlier boot is visible, so metric levels were not compared with earlier sessions".into());
        return Ok(Vec::new());
    }
    let mut per_metric: BTreeMap<MetricId, Vec<f64>> = BTreeMap::new();
    for (_, id, range, _) in &spans {
        let Ok(other) = q.session(id) else { continue };
        let tail =
            TimeRange::new(range.end_ms.saturating_sub(METRIC_HISTORY_TAIL_MS).max(range.start_ms), range.end_ms);
        let mw = other.metric_window(tail, 240, &|e| cur.metrics.contains_key(&e.id))?;
        for (mid, acc) in &mw.metrics {
            let means: Vec<f64> = acc.means_in(&mw, &tail).into_iter().map(|p| p.1).collect();
            if let Some(m) = crate::stats::median(&means) {
                per_metric.entry(mid.clone()).or_default().push(m);
            }
        }
    }
    let mut out = Vec::new();
    let mut too_few = 0_usize;
    for (mid, medians) in &per_metric {
        let Some(acc) = cur.metrics.get(mid) else { continue };
        let win: Vec<f64> = acc.means_in(&cur, &w.incident).into_iter().map(|p| p.1).collect();
        if win.is_empty() {
            continue;
        }
        if medians.len() < 3 {
            too_few += 1;
            continue;
        }
        let Some(bm) = crate::stats::median(medians) else { continue };
        let floor = metric_floor(acc.entry.unit, bm);
        if let Some(sh) = robust_shift(medians, &win, floor)
            && let (Some(delta), Some(z)) = (finite(sh.delta), finite(sh.z))
            && z.abs() >= 6.0
            && delta.abs() >= 3.0 * floor
        {
            out.push(MetricShift {
                basis: ShiftBasis::EarlierBoots { boots: medians.len() },
                metric: mid.clone(),
                unit: acc.entry.unit,
                baseline_median: sh.baseline_median,
                window_median: sh.window_median,
                delta,
                z,
                note: Some(if acc.entry.unit == Unit::Hertz {
                    "clock frequency changes are descriptive only and are never evidence".to_string()
                } else {
                    "earlier boots may have run a different workload; a level difference alone is context".to_string()
                }),
            });
        }
    }
    if too_few > 0 {
        missing.push(format!(
            "{} data in fewer than three earlier boots and {} not compared with earlier sessions",
            crate::counted(too_few, "metric has", "metrics have"),
            if too_few == 1 { "was" } else { "were" }
        ));
    }
    Ok(out)
}

fn test_findings(
    sq: &SessionQuery,
    w: &IncidentWindows,
    findings: &mut Vec<Finding>,
    tests_out: &mut Vec<SuggestedTest>,
    offline: &mut Vec<OfflineGuidance>,
    missing: &mut Vec<String>,
) -> Result<()> {
    let tests = sq.tests()?;
    if tests.skipped_frames > 0 {
        let damaged = crate::counted(tests.skipped_frames, "damaged test record was", "damaged test records were");
        missing.push(format!("{damaged} skipped"));
    }
    for t in tests.tests {
        let Some(span) = t.span() else { continue };
        if !span.overlaps(&w.incident) {
            continue;
        }
        let name = t.name.clone().unwrap_or_else(|| t.run.0.clone());
        let name: String = crate::trust::keep(&name);
        let ev = |desc: String| Evidence {
            description: desc,
            events: vec![t.origin()],
            metrics: Vec::new(),
            test: Some(t.run.clone()),
        };
        match (&t.verdict, t.state) {
            (Verdict::VerifiedErrors { count }, TestState::Finished) => {
                let first =
                    t.time_to_first_error_ms.map(|ms| format!(", the first after {} s", ms / 1000)).unwrap_or_default();
                let fid = format!("test-verified-errors.{}", t.run.0);
                push_rerun(&t, &fid, tests_out);
                if t.kind == Some(hypsicare_core::TestKind::Ram) {
                    suggest::offline_memtest(&fid, offline);
                }
                let mismatches = crate::counted(*count, "mismatch", "mismatches");
                findings.push(Finding {
                    id: fid.clone(),
                    title: format!("Test \"{name}\" found verified errors"),
                    confidence: Confidence::Verified,
                    severity: Severity::Error,
                    summary: format!("The test compared results with known answers and recorded {mismatches}{first}. A mismatch is a deterministic fact; which component caused it is not shown by the test alone."),
                    evidence: vec![ev(crate::counted(*count, "verified mismatch", "verified mismatches"))],
                    missing: Vec::new(),
                    next_tests: vec![format!("rerun.{}", t.run.0)],
                    novelty: Novelty::NearIncident,
                });
            }
            (Verdict::ProblemsDetected { count }, TestState::Finished) => {
                findings.push(Finding {
                    id: format!("test-problems.{}", t.run.0),
                    title: format!("Test \"{name}\" detected problems"),
                    confidence: Confidence::Suspected,
                    severity: Severity::Warning,
                    summary: format!(
                        "The test finished and reported {}.",
                        crate::counted(
                            *count,
                            "problem that is not a known-answer mismatch",
                            "problems that are not known-answer mismatches"
                        )
                    ),
                    evidence: vec![ev(crate::counted(*count, "problem", "problems"))],
                    missing: Vec::new(),
                    next_tests: Vec::new(),
                    novelty: Novelty::NearIncident,
                });
                findings.extend(t.findings.iter().cloned());
            }
            (Verdict::Failed { reason }, TestState::Finished) => {
                let reason: String = crate::trust::keep(reason);
                findings.push(Finding {
                    id: format!("test-failed.{}", t.run.0),
                    title: format!("Test \"{name}\" could not run correctly"),
                    confidence: Confidence::Uncertain,
                    severity: Severity::Notice,
                    summary: format!("The test itself failed ({reason}); this says nothing about the hardware."),
                    evidence: vec![ev("the test reported a failure of its own".into())],
                    missing: Vec::new(),
                    next_tests: Vec::new(),
                    novelty: Novelty::NearIncident,
                });
            }
            (_, TestState::Unfinished) => {
                if t.error_count > 0 {
                    let fid = format!("test-verified-errors.{}", t.run.0);
                    push_rerun(&t, &fid, tests_out);
                    findings.push(Finding {
                        id: fid,
                        title: format!("Test \"{name}\" recorded errors before the recording ended"),
                        confidence: Confidence::Verified,
                        severity: Severity::Error,
                        summary: format!(
                            "{} counted before the recording ended; the test never produced a result.{}",
                            crate::counted(t.error_count, "verified mismatch was", "verified mismatches were"),
                            if t.error_count > t.mismatches.len() as u64 {
                                format!(
                                    " Only {} of them {} itemised in the recording (the list is capped or some records were not saved).",
                                    t.mismatches.len(),
                                    if t.mismatches.len() == 1 { "is" } else { "are" }
                                )
                            } else {
                                String::new()
                            }
                        ),
                        evidence: vec![ev(format!(
                            "{} saved, {} counted",
                            crate::counted(t.mismatches.len(), "mismatch record", "mismatch records"),
                            t.error_count
                        ))],
                        missing: vec!["the test has no final result".into()],
                        next_tests: vec![format!("rerun.{}", t.run.0)],
                        novelty: Novelty::NearIncident,
                    });
                } else {
                    findings.push(Finding {
                        id: format!("test-unfinished.{}", t.run.0),
                        title: format!("Test \"{name}\" was running when the recording ended"),
                        confidence: Confidence::Uncertain,
                        severity: Severity::Notice,
                        summary: "The test has no result because the recording ended while it was running. Its outcome is unknown; running a test under load can make a marginal system stop, but this recording does not show that it did.".into(),
                        evidence: vec![ev("no result record".into())],
                        missing: vec!["the test's outcome".into()],
                        next_tests: Vec::new(),
                        novelty: Novelty::NearIncident,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn push_rerun(t: &TestEntry, finding_id: &str, out: &mut Vec<SuggestedTest>) {
    let (Some(kind), Some(spec)) = (t.kind, t.spec.clone()) else { return };
    let id = format!("rerun.{}", t.run.0);
    if out.iter().any(|s| s.id == id) {
        return;
    }
    out.push(SuggestedTest {
        id,
        kind,
        spec,
        rationale: "Running the same test again shows whether the errors repeat and how soon.".into(),
        for_findings: vec![finding_id.to_string()],
        needs_user_approval: true,
    });
}

fn inventory_changes(q: &Query, sq: &SessionQuery, missing: &mut Vec<String>) -> Result<Option<InventoryChanges>> {
    let this = sq.inventory()?;
    let readable = this.entries.iter().filter(|e| e.snapshot.is_some()).count();
    let prev = q.earlier_sessions(sq.id())?.into_iter().rev().find(|s| {
        q.session(&s.id)
            .and_then(|x| x.inventory())
            .map(|l| l.entries.iter().any(|e| e.snapshot.is_some()))
            .unwrap_or(false)
    });
    let (diff, label) = match (&prev, readable) {
        (Some(p), r) if r > 0 => (
            q.inventory_diff((&p.id, SnapshotPick::Last), (sq.id(), SnapshotPick::Last))?,
            format!("last snapshot of session {} against last snapshot of this session", p.id),
        ),
        (None, r) if r >= 2 => (
            q.inventory_diff((sq.id(), SnapshotPick::First), (sq.id(), SnapshotPick::Last))?,
            "first against last snapshot of this session".to_string(),
        ),
        _ => {
            missing.push("no pair of inventory snapshots is available, so hardware, driver and firmware changes could not be compared".into());
            return Ok(None);
        }
    };
    missing.extend(diff.missing.iter().cloned());
    let mut changes = diff.changes;
    changes.sort_by(|a, b| (!a.notable, &a.path).cmp(&(!b.notable, &b.path)));
    changes.truncate(60);
    Ok(Some(InventoryChanges { compared: label, changes, notable: diff.notable }))
}

fn assess(findings: &[Finding], ended_cleanly: bool, live: bool) -> IncidentAssessment {
    let count = |c: Confidence| findings.iter().filter(|f| f.confidence == c).count();
    let (verified, suspected, uncertain) =
        (count(Confidence::Verified), count(Confidence::Suspected), count(Confidence::Uncertain));
    // A verified report that earlier boots log at a similar rate is routine on this machine: it is a real
    // report, but it does not make the headline "explicit fault reports".
    let verified_driving =
        findings.iter().filter(|f| f.confidence == Confidence::Verified && f.novelty != Novelty::Routine).count();
    let (state, headline) = if verified_driving > 0 {
        (AssessmentState::VerifiedFaultReport, "The recording holds explicit fault reports (see the verified findings). They identify what the system reported, not necessarily which part is failing.".to_string())
    } else if suspected > 0 {
        (AssessmentState::SuspectedCause, "Suspected, not proven: the recording shows signs of distress that fit the incident, and other explanations remain open.".to_string())
    } else if verified > 0 {
        (
            AssessmentState::WeakSignalsOnly,
            "The recording holds explicit fault reports, but each of them is routine on this machine (earlier boots log the same at a similar rate), so they do not explain this incident.".to_string(),
        )
    } else if uncertain > 0 {
        (
            AssessmentState::WeakSignalsOnly,
            "Only weak signals were found; they do not explain the incident.".to_string(),
        )
    } else if ended_cleanly {
        (AssessmentState::Inconclusive, "Inconclusive: nothing in the analysed window indicates a problem.".to_string())
    } else if live {
        (
            AssessmentState::Inconclusive,
            "Inconclusive: the recording is still running and nothing in the analysed window indicates a problem."
                .to_string(),
        )
    } else {
        (AssessmentState::Inconclusive, "Inconclusive: nothing in the recording explains why it ended. A recording that stops without an end record does not by itself show a crash.".to_string())
    };
    IncidentAssessment { state, headline, verified, suspected, uncertain }
}

fn category(id: &str) -> Option<&'static str> {
    const TABLE: [(&str, &str); 20] = [
        ("out-of-memory", "Memory exhaustion"),
        ("memory-pressure", "Memory exhaustion"),
        ("memory-exhaustion", "Memory exhaustion"),
        ("vram-exhaustion", "Memory exhaustion"),
        ("network-dropout", "Network problem"),
        ("link-down", "Network problem"),
        ("voltage-sag", "Power delivery problem"),
        ("thermal", "Overheating or a cooling problem"),
        ("fan-stopped", "Overheating or a cooling problem"),
        ("gpu-", "GPU or GPU-driver fault"),
        ("storage-", "Storage fault"),
        ("filesystem-error", "Storage fault"),
        ("machine-check", "Hardware error reported by CPU, memory or PCIe"),
        ("memory-", "Hardware error reported by CPU, memory or PCIe"),
        ("pcie-", "Hardware error reported by CPU, memory or PCIe"),
        ("kernel-panic", "Kernel failure or system hang"),
        ("lockup", "Kernel failure or system hang"),
        ("watchdog", "Kernel failure or system hang"),
        // Only a deterministic mismatch or detected problems reproduce a fault; a test that merely did not
        // finish or could not run says nothing about the hardware.
        ("test-verified-errors", "A fault reproduced by a test"),
        ("test-problems", "A fault reproduced by a test"),
    ];
    TABLE.iter().find(|(p, _)| id.starts_with(p)).map(|(_, c)| *c)
}

fn hypotheses(findings: &[Finding]) -> Vec<Hypothesis> {
    let mut by: BTreeMap<&'static str, Vec<&Finding>> = BTreeMap::new();
    for f in findings {
        if let Some(c) = category(&f.id) {
            by.entry(c).or_default().push(f);
        }
    }
    let mut out: Vec<(bool, Hypothesis)> = by
        .into_iter()
        .map(|(title, fs)| {
            // A hypothesis is a candidate cause, never a verified one: only its supporting reports are verified.
            let strongest =
                fs.iter().map(|f| f.confidence).min_by_key(|c| conf_rank(*c)).unwrap_or(Confidence::Uncertain);
            let confidence = if strongest == Confidence::Verified { Confidence::Suspected } else { strongest };
            let mut against = Vec::new();
            if strongest != Confidence::Verified {
                against.push("no deterministic check or explicit hardware-error report supports it".to_string());
            } else {
                against.push(
                    "the supporting reports are verified, but a report does not show which part is at fault"
                        .to_string(),
                );
            }
            if fs.iter().any(|f| f.novelty == Novelty::Routine) {
                against.push("part of the evidence is routine on this machine".to_string());
            }
            if fs.iter().all(|f| f.novelty == Novelty::Unknown) {
                against.push("no earlier boot was available to compare with".to_string());
            }
            let routine_only = fs.iter().all(|f| f.novelty == Novelty::Routine);
            if routine_only {
                against.push("every supporting report is routine on this machine".to_string());
            }
            (
                routine_only,
                Hypothesis {
                    title: title.to_string(),
                    confidence,
                    supported_by: fs.iter().map(|f| f.id.clone()).collect(),
                    against,
                },
            )
        })
        .collect();
    out.sort_by(|(ar, a), (br, b)| {
        (*ar, conf_rank(a.confidence), std::cmp::Reverse(a.supported_by.len()), &a.title).cmp(&(
            *br,
            conf_rank(b.confidence),
            std::cmp::Reverse(b.supported_by.len()),
            &b.title,
        ))
    });
    out.into_iter().map(|(_, h)| h).collect()
}
