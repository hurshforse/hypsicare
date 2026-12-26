//! Comparison of two test runs, or of two recorded runs (sessions or boots): scores, parameters, errors,
//! metric levels and inventory, with an overclocking summary.
//!
//! The *baseline* is the run the user trusts or wants to improve on; the *candidate* is the run under
//! question. Differences are reported both ways without judgement, except the single list of
//! **instability signals**, which holds only things that indicate real failure: new verified mismatches,
//! hardware-error reports (machine check, uncorrectable memory error, fatal PCIe error), kernel panics,
//! lockups and watchdogs, GPU resets and Xid errors, and a worse test verdict. Higher clocks, higher
//! temperatures, higher power and thermal throttling are neutral observations (throttling is a performance
//! limiter, not instability). "No instability signals" never means "stable".

use crate::error::{AnalyzeError, Result};
use crate::incident::{ALL_KINDS, GroupKind, classify_event};
use crate::inventory::Change;
use crate::query::{InventoryDiff, Query, SessionQuery, SnapshotPick, TestEntry, TestState};
use crate::stats::finite;
use hypsicare_core::{
    BootId, EventFilter, MetricId, SessionId, Stats, TestKind, TestRunId, TimeRange, Unit, Verdict, scene_revision,
    view_was_moved,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Most metric deltas returned.
pub const MAX_METRIC_DELTAS: usize = 40;
/// Spans differing by more than this factor are flagged as not like-for-like.
pub const DURATION_MISMATCH_FACTOR: f64 = 1.25;

/// One side of a comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunRef {
    /// A recorded test run.
    Test {
        /// Session that holds it.
        session: SessionId,
        /// Run id.
        run: TestRunId,
    },
    /// A recorded session (or one boot of it).
    Session {
        /// Session.
        session: SessionId,
        /// Boot; default: the whole session.
        boot: Option<BootId>,
    },
}

impl RunRef {
    fn session(&self) -> &SessionId {
        match self {
            Self::Test { session, .. } | Self::Session { session, .. } => session,
        }
    }
}

/// What to compare.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareRequest {
    /// The reference run.
    pub baseline: RunRef,
    /// The run under question.
    pub candidate: RunRef,
}

/// Facts about one side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSummary {
    /// What was compared.
    pub reference: RunRef,
    /// Short label.
    pub label: String,
    /// The time span covered (unix ms).
    pub span: TimeRange,
    /// Boot, if one is known.
    pub boot_id: Option<BootId>,
    /// Test kind (test runs only).
    pub kind: Option<TestKind>,
    /// Verdict (test runs only); an unfinished run shows `Interrupted`.
    pub verdict: Option<Verdict>,
    /// Whether the run has a recorded result (test runs only).
    pub finished: Option<bool>,
}

/// A benchmark score on both sides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreDelta {
    /// Score name.
    pub name: String,
    /// Unit text.
    pub unit: String,
    /// Baseline value.
    pub baseline: f64,
    /// Candidate value.
    pub candidate: f64,
    /// `candidate - baseline`.
    pub delta: f64,
    /// Relative change in percent; `None` for a zero baseline.
    pub percent: Option<f64>,
    /// Higher is better for this score.
    pub higher_is_better: bool,
    /// `Some(true)` better, `Some(false)` worse, `None` unchanged or not judged (see `not_comparable`).
    pub improved: Option<bool>,
    /// The two values come from different workloads: they are listed, with no verdict and no percentage.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_comparable: bool,
}

/// A parameter that differs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamDiff {
    /// Dotted path (`mode.per_core.dwell_ms`).
    pub path: String,
    /// Baseline value as JSON text; `None` if absent.
    pub baseline: Option<String>,
    /// Candidate value as JSON text; `None` if absent.
    pub candidate: Option<String>,
}

/// Errors on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorComparison {
    /// Verified mismatches on the baseline side: for a test run, its own count; for a recording, the sum
    /// over the test runs recorded inside it (`None` when the recording holds no test run, because then
    /// nothing was checked, which is not the same as zero errors).
    pub baseline_errors: Option<u64>,
    /// Verified mismatches on the candidate side (same rules).
    pub candidate_errors: Option<u64>,
    /// Number of test runs the baseline count adds up (1 for a test run).
    pub baseline_tests: u64,
    /// Number of test runs the candidate count adds up (1 for a test run).
    pub candidate_tests: u64,
    /// Time to first error on the baseline side, milliseconds.
    pub baseline_first_error_ms: Option<u64>,
    /// Time to first error on the candidate side.
    pub candidate_first_error_ms: Option<u64>,
}

/// Level of one metric on both sides (over the sides' own spans).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDelta {
    /// Metric.
    pub metric: MetricId,
    /// Unit.
    pub unit: Unit,
    /// Baseline statistics.
    pub baseline: Stats,
    /// Candidate statistics.
    pub candidate: Stats,
    /// Mean difference.
    pub mean_delta: f64,
    /// Maximum difference.
    pub max_delta: f64,
    /// Mean difference in percent; `None` for a zero baseline.
    pub mean_percent: Option<f64>,
}

/// A neutral observation (never a verdict).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// What differs, in words.
    pub text: String,
    /// Metric id or inventory path it comes from.
    pub source: String,
}

/// Something that indicates real failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstabilitySignal {
    /// What was found.
    pub text: String,
    /// Count on the baseline side.
    pub baseline_count: u64,
    /// Count on the candidate side.
    pub candidate_count: u64,
}

/// Overall reading of the overclocking comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverclockVerdict {
    /// The candidate shows more failure indicators than the baseline.
    MoreInstabilitySignals,
    /// No more failure indicators than the baseline. Not a proof of stability.
    NoNewInstabilitySignals,
    /// The runs cannot be compared like for like.
    NotComparable,
}

/// The overclocking summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverclockSummary {
    /// Neutral differences in clocks, voltages, power, temperatures, throttling and relevant settings.
    pub observations: Vec<Observation>,
    /// The only failure indicators.
    pub instability_signals: Vec<InstabilitySignal>,
    /// Reading.
    pub verdict: OverclockVerdict,
    /// One honest sentence.
    pub statement: String,
}

/// Marker that starts an annotation which declares a recording to be a baseline. The text after the marker
/// is the label. `baseline:stock` declares the settings to be the user's restored stock settings.
pub const BASELINE_MARKER: &str = "baseline:";
/// The label (after [`BASELINE_MARKER`]) that means "stock settings restored by the user".
pub const BASELINE_STOCK_LABEL: &str = "stock";

/// A baseline mark the user placed on a recording with an annotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineMark {
    /// Session the annotation lives in.
    pub session: SessionId,
    /// When the annotation was made (unix ms).
    pub at_ms: i64,
    /// Label the user gave (after the marker), trimmed and capped at 80 characters.
    pub label: String,
    /// `true` for the `stock` label: the user declares the settings in this recording to be stock.
    pub stock: bool,
    /// Where the annotation is stored.
    pub origin: hypsicare_core::EventOrigin,
}

/// The baseline marks of one session, oldest first. A mark is an annotation (a note added to the timeline)
/// whose text starts with [`BASELINE_MARKER`] (case-insensitive).
///
/// # Errors
/// [`AnalyzeError::OutOfScope`], [`AnalyzeError::UnknownSession`], store failures and cancellation.
pub fn baseline_marks(q: &Query, session: &SessionId) -> Result<Vec<BaselineMark>> {
    let sq = q.session(session)?;
    let mut f = EventFilter::any();
    f.sources = vec![hypsicare_core::EventSource::Recorder];
    let (hits, _) = sq.collect_events(&f, 5000)?;
    let mut out: Vec<BaselineMark> = hits
        .into_iter()
        .filter(|h| crate::timeline::is_annotation_event(&h.event))
        .filter_map(|h| {
            let text = h.event.message.trim();
            let head = text.get(..BASELINE_MARKER.len())?;
            head.eq_ignore_ascii_case(BASELINE_MARKER).then(|| {
                let label: String =
                    text[BASELINE_MARKER.len()..].trim().chars().take(crate::trust::KEEP_TEXT_CHARS).collect();
                BaselineMark {
                    session: session.clone(),
                    at_ms: h.event.ts.wall_ms,
                    stock: label.eq_ignore_ascii_case(BASELINE_STOCK_LABEL),
                    label,
                    origin: h.event.origin.clone(),
                }
            })
        })
        .collect();
    out.sort_by(|a, b| (a.at_ms, &a.origin.locator).cmp(&(b.at_ms, &b.origin.locator)));
    Ok(out)
}

/// Finds the user's stock-settings baseline for `candidate`: the newest recording, at or before the
/// candidate's own session, that carries a `baseline:stock` mark made before the candidate started. Returns
/// `None` if the user never marked one inside the scope. The candidate is never its own baseline.
///
/// # Errors
/// As [`baseline_marks`].
pub fn find_stock_baseline(q: &Query, candidate: &RunRef) -> Result<Option<(RunRef, BaselineMark)>> {
    let cand_session = candidate.session().clone();
    let cand_start = resolve(q, candidate)?.summary.span.start_ms;
    let mut sessions: Vec<SessionId> =
        q.list_sessions()?.into_iter().map(|s| s.id).filter(|i| i <= &cand_session).collect();
    sessions.reverse();
    for id in sessions {
        let marks = baseline_marks(q, &id)?;
        let best = marks.into_iter().rfind(|m| m.stock && m.at_ms < cand_start);
        if let Some(m) = best {
            let same_run = id == cand_session && matches!(candidate, RunRef::Session { boot: None, .. });
            if !same_run {
                return Ok(Some((RunRef::Session { session: id, boot: None }, m)));
            }
        }
    }
    Ok(None)
}

/// The comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompareReport {
    /// The user's baseline mark when the baseline recording carries one (`baseline:stock` and the like).
    /// `None` when the caller simply chose a baseline.
    pub baseline_mark: Option<BaselineMark>,
    /// Baseline facts.
    pub baseline: RunSummary,
    /// Candidate facts.
    pub candidate: RunSummary,
    /// Benchmark scores found on both sides.
    pub scores: Vec<ScoreDelta>,
    /// Parameter differences (empty for two sessions).
    pub params: Vec<ParamDiff>,
    /// Error comparison.
    pub errors: ErrorComparison,
    /// Metric level differences, largest relative change first (at most [`MAX_METRIC_DELTAS`]).
    pub metrics: Vec<MetricDelta>,
    /// Inventory differences between the two sides' sessions.
    pub inventory: Option<Vec<Change>>,
    /// Overclocking summary.
    pub overclock: OverclockSummary,
    /// Reasons the two sides are not like for like.
    pub not_like_for_like: Vec<String>,
    /// What could not be compared.
    pub missing: Vec<String>,
    /// Fixed statements about the limits of this comparison.
    pub caveats: Vec<String>,
}

struct Side {
    sq: SessionQuery,
    summary: RunSummary,
    test: Option<TestEntry>,
}

fn resolve(q: &Query, r: &RunRef) -> Result<Side> {
    let sq = q.session(r.session())?;
    match r {
        RunRef::Test { run, .. } => {
            let t = sq.tests()?.tests.into_iter().find(|t| &t.run == run).ok_or_else(|| {
                AnalyzeError::NotApplicable(format!("test run {} is not recorded in session {}", run.0, sq.id()))
            })?;
            let span = t
                .span()
                .ok_or_else(|| AnalyzeError::NotApplicable(format!("test run {} has no recorded time", run.0)))?;
            let summary = RunSummary {
                reference: r.clone(),
                label: t
                    .name
                    .clone()
                    .unwrap_or_else(|| run.0.clone())
                    .chars()
                    .take(crate::trust::KEEP_TEXT_CHARS)
                    .collect(),
                span,
                boot_id: None,
                kind: t.kind,
                verdict: Some(t.verdict.clone()),
                finished: Some(t.state == TestState::Finished),
            };
            Ok(Side { sq, summary, test: Some(t) })
        }
        RunRef::Session { session, boot } => {
            let spans = sq.boot_spans()?;
            let (span, boot_id) = match boot {
                Some(b) => {
                    let s = spans.iter().find(|s| &s.boot_id == b).ok_or_else(|| {
                        AnalyzeError::NotApplicable(format!("boot {b} was not recorded in session {session}"))
                    })?;
                    (s.range(), Some(b.clone()))
                }
                None => (
                    sq.span().ok_or_else(|| {
                        AnalyzeError::NotApplicable(format!("session {session} holds no records with a time"))
                    })?,
                    None,
                ),
            };
            let summary = RunSummary {
                reference: r.clone(),
                label: format!("session {session}"),
                span,
                boot_id,
                kind: None,
                verdict: None,
                finished: None,
            };
            Ok(Side { sq, summary, test: None })
        }
    }
}

fn flatten(v: &serde_json::Value, prefix: &str, out: &mut BTreeMap<String, String>) {
    match v {
        serde_json::Value::Object(m) => {
            if m.is_empty() && !prefix.is_empty() {
                out.insert(prefix.to_string(), "{}".into());
            }
            for (k, x) in m {
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(x, &p, out);
            }
        }
        serde_json::Value::Array(a) => {
            for (i, x) in a.iter().enumerate().take(64) {
                flatten(x, &format!("{prefix}[{i}]"), out);
            }
        }
        other => {
            out.insert(prefix.to_string(), other.to_string());
        }
    }
}

fn param_diffs(a: &TestEntry, b: &TestEntry) -> Vec<ParamDiff> {
    let (Some(sa), Some(sb)) = (&a.spec, &b.spec) else { return Vec::new() };
    let (mut fa, mut fb) = (BTreeMap::new(), BTreeMap::new());
    flatten(&sa.params, "", &mut fa);
    flatten(&sb.params, "", &mut fb);
    let mut out = Vec::new();
    for k in fa.keys().chain(fb.keys()).collect::<BTreeSet<_>>() {
        if fa.get(k) != fb.get(k) {
            out.push(ParamDiff { path: k.clone(), baseline: fa.get(k).cloned(), candidate: fb.get(k).cloned() });
        }
    }
    if sa.duration_limit != sb.duration_limit {
        out.push(ParamDiff {
            path: "duration_limit".into(),
            baseline: sa.duration_limit.map(|d| format!("{} s", d.as_secs())),
            candidate: sb.duration_limit.map(|d| format!("{} s", d.as_secs())),
        });
    }
    out
}

fn percent(base: f64, delta: f64) -> Option<f64> {
    (base != 0.0).then(|| delta / base.abs() * 100.0).and_then(finite)
}

fn signal_kind(k: GroupKind) -> Option<&'static str> {
    Some(match k {
        GroupKind::MachineCheck => "machine-check exceptions",
        GroupKind::MemoryUncorrected => "uncorrectable memory errors",
        GroupKind::PcieFatal => "fatal PCIe errors",
        GroupKind::Panic => "kernel panics or oopses",
        GroupKind::Lockup => "kernel lockups or stalls",
        GroupKind::Watchdog => "watchdog resets",
        GroupKind::GpuXid => "GPU Xid reports",
        GroupKind::GpuReset => "GPU or driver resets",
        _ => return None,
    })
}

/// Verified-mismatch count of one side and the number of test runs it adds up. A test side is its own run;
/// a recording side sums the runs recorded inside its span (none: no count, never zero).
fn side_errors(s: &Side) -> Result<(Option<u64>, u64)> {
    if let Some(t) = &s.test {
        return Ok((Some(t.error_count), 1));
    }
    let span = s.summary.span;
    let runs = s.sq.tests()?.tests;
    let inside: Vec<&TestEntry> = runs.iter().filter(|t| t.span().is_some_and(|sp| sp.overlaps(&span))).collect();
    if inside.is_empty() {
        return Ok((None, 0));
    }
    Ok((Some(inside.iter().fold(0_u64, |n, t| n.saturating_add(t.error_count))), inside.len() as u64))
}

type EventCounts = (BTreeMap<GroupKind, u64>, u64);

fn count_events(sq: &SessionQuery, range: TimeRange, boot: Option<&BootId>) -> Result<EventCounts> {
    let tags: Vec<hypsicare_core::EventTag> = ALL_KINDS.iter().flat_map(|k| k.tags().iter().copied()).collect();
    let filter = EventFilter { range: Some(range), tags, ..EventFilter::any() };
    let (hits, truncated) = sq.collect_events(&filter, 50_000)?;
    let mut counts = BTreeMap::new();
    for h in hits {
        if boot.is_some_and(|b| h.event.boot_id.as_ref().is_some_and(|eb| eb != b)) {
            continue;
        }
        if let Some(hit) = classify_event(&h.event) {
            *counts.entry(hit.kind).or_insert(0) += 1;
        }
    }
    Ok((counts, u64::from(truncated)))
}

/// Rank of the verdicts that say something about the hardware or the link under test. `None` for a verdict
/// that does not: a user stop, a stop condition or crash recovery (`Interrupted`), a test that could not
/// run correctly (`Failed`), missing prerequisites (`Unsupported`) and verdicts this build does not know
/// say nothing about the hardware.
fn verdict_rank(v: &Verdict) -> Option<u8> {
    match v {
        Verdict::CompletedNoErrors => Some(0),
        Verdict::ProblemsDetected { .. } => Some(2),
        Verdict::VerifiedErrors { .. } => Some(3),
        _ => None,
    }
}

fn verdict_words(v: &Verdict) -> String {
    match v {
        Verdict::Interrupted { reason } => format!("was interrupted ({})", crate::trust::keep(reason)),
        Verdict::Failed { reason } => {
            format!("could not run correctly ({})", crate::trust::keep(reason))
        }
        Verdict::Unsupported { reason } => format!("could not start ({})", crate::trust::keep(reason)),
        _ => "has a verdict this version does not know".to_string(),
    }
}

fn unit_name(u: Unit) -> &'static str {
    match u {
        Unit::Hertz => "frequency",
        Unit::Volts => "voltage",
        Unit::Watts => "power",
        Unit::Celsius => "temperature",
        _ => "level",
    }
}

fn describe_level(unit: Unit, v: f64) -> String {
    match unit {
        Unit::Hertz => format!("{:.0} MHz", v / 1e6),
        Unit::Volts => format!("{v:.3} V"),
        Unit::Watts => format!("{v:.1} W"),
        Unit::Celsius => format!("{v:.1} C"),
        _ => format!("{v:.3}"),
    }
}

/// The overclocking observation for one notable inventory change. The values of identifying fields (serial
/// numbers, SSIDs, ...) stay in the structured `inventory` changes, where their path names the field. In
/// running text no redaction rule could recognise them again, so the sentence only says that they differ.
fn change_observation(c: &Change) -> Observation {
    let text = if hypsicare_core::Redactor::is_sensitive_path(&c.path) {
        format!("setting or configuration differs: {} (identifying value changed; see the inventory changes)", c.path)
    } else {
        format!(
            "setting or configuration differs: {} ({} to {})",
            c.path,
            c.old.as_deref().unwrap_or("absent"),
            c.new.as_deref().unwrap_or("absent")
        )
    };
    Observation { text, source: c.path.clone() }
}

/// Compares two runs.
///
/// Both sides are read through `q` and therefore inside its scope. Data that exists on one side only is
/// reported under `missing`, never treated as zero.
///
/// # Errors
/// [`AnalyzeError::OutOfScope`], [`AnalyzeError::UnknownSession`], [`AnalyzeError::NotApplicable`] (run or
/// boot not recorded, no time), store failures and cancellation.
pub fn compare(q: &Query, req: &CompareRequest) -> Result<CompareReport> {
    let a = resolve(q, &req.baseline)?;
    let b = resolve(q, &req.candidate)?;
    let mut not_like: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();

    if let (Some(ta), Some(tb)) = (&a.test, &b.test) {
        if ta.kind != tb.kind {
            not_like.push("the two tests are of different kinds; scores and errors are not comparable".into());
        }
    } else if a.test.is_some() != b.test.is_some() {
        not_like.push("one side is a single test run and the other a whole recording".into());
    }
    let (la, lb) = (a.summary.span.len_ms().max(1) as f64, b.summary.span.len_ms().max(1) as f64);
    if la.max(lb) / la.min(lb) > DURATION_MISMATCH_FACTOR {
        not_like.push(
            "the two runs differ in length by more than 25 percent; averages and counts are not directly comparable"
                .into(),
        );
    }

    // A run whose view was moved drew a different picture than an untouched one.
    let mut moved = false;
    for (name, side) in [("baseline", &a), ("candidate", &b)] {
        if side.test.as_ref().is_some_and(|t| view_was_moved(&t.notes)) {
            moved = true;
            not_like.push(format!(
                "the view was moved during the {name} run; its frame rates describe a different picture"
            ));
        }
    }

    // Two Hypsi Bench runs are only comparable when both drew the same recorded scene, or neither records one.
    let mut other_scene = false;
    if let (Some(ta), Some(tb)) = (&a.test, &b.test)
        && ta.kind == tb.kind
        && matches!(ta.kind, Some(TestKind::GpuMooseBench | TestKind::GpuStress))
    {
        let (ra, rb) = (scene_revision(&ta.notes), scene_revision(&tb.notes));
        if ra != rb {
            other_scene = true;
            let why = match (ra, rb) {
                (Some(x), Some(y)) => {
                    format!("the two runs drew different Hypsi Bench scenes (revision {x} and revision {y})")
                }
                (None, _) => "the baseline run does not record which Hypsi Bench scene it drew".to_string(),
                (_, None) => "the candidate run does not record which Hypsi Bench scene it drew".to_string(),
            };
            not_like.push(format!("{why}; the scores are listed without saying better or worse"));
        }
    }

    // Scores.
    let mut scores = Vec::new();
    if let (Some(ta), Some(tb)) = (&a.test, &b.test) {
        if ta.kind == tb.kind {
            for sa in &ta.scores {
                if moved && matches!(sa.unit.as_str(), "fps" | "ms") {
                    continue;
                }
                match tb.scores.iter().find(|s| s.name == sa.name) {
                    Some(sb) => {
                        let delta = sb.value - sa.value;
                        let Some(delta) = finite(delta) else { continue };
                        let improved =
                            if delta == 0.0 || other_scene { None } else { Some((delta > 0.0) == sa.higher_is_better) };
                        scores.push(ScoreDelta {
                            name: sa.name.clone(),
                            unit: sa.unit.clone(),
                            baseline: sa.value,
                            candidate: sb.value,
                            delta,
                            percent: if other_scene { None } else { percent(sa.value, delta) },
                            higher_is_better: sa.higher_is_better,
                            improved,
                            not_comparable: other_scene,
                        });
                    }
                    None => missing.push(format!("score {} exists only on the baseline side", sa.name)),
                }
            }
            for sb in &tb.scores {
                if !ta.scores.iter().any(|s| s.name == sb.name) {
                    missing.push(format!("score {} exists only on the candidate side", sb.name));
                }
            }
        }
        for t in [ta, tb] {
            if t.state != TestState::Finished {
                missing.push(format!("test {} has no recorded result; its scores and errors are incomplete", t.run.0));
            }
        }
    }
    if moved {
        missing.push("frame rates and frame times are not compared, because the view was moved during a run".into());
    }
    scores.sort_by(|x, y| x.name.cmp(&y.name));
    let params = match (&a.test, &b.test) {
        (Some(ta), Some(tb)) => param_diffs(ta, tb),
        _ => Vec::new(),
    };
    let (ea_n, ea_t) = side_errors(&a)?;
    let (eb_n, eb_t) = side_errors(&b)?;
    let errors = ErrorComparison {
        baseline_errors: ea_n,
        candidate_errors: eb_n,
        baseline_tests: ea_t,
        candidate_tests: eb_t,
        baseline_first_error_ms: a.test.as_ref().and_then(|t| t.time_to_first_error_ms),
        candidate_first_error_ms: b.test.as_ref().and_then(|t| t.time_to_first_error_ms),
    };
    for (name, n, t, side) in [("baseline", ea_n, ea_t, &a), ("candidate", eb_n, eb_t, &b)] {
        if n.is_none() {
            missing.push(format!("the {name} recording holds no test run, so it has no verified-error count"));
        } else if side.test.is_none() {
            not_like.push(format!(
                "the {name} error count adds up {} recorded inside the session; it is not a single run's count",
                crate::counted(t, "test run", "test runs")
            ));
        }
    }

    // Metrics.
    let (ca, cb) = (a.sq.catalogue()?, b.sq.catalogue()?);
    let ids_b: BTreeSet<&MetricId> = cb.iter().map(|m| &m.id).collect();
    let mut metrics: Vec<MetricDelta> = Vec::new();
    for m in &ca {
        if !ids_b.contains(&m.id) {
            continue;
        }
        let (sa, sb) = (a.sq.stats(&m.id, Some(a.summary.span))?, b.sq.stats(&m.id, Some(b.summary.span))?);
        match (sa, sb) {
            (Some(x), Some(y)) => {
                let (Some(md), Some(xd)) = (finite(y.avg - x.avg), finite(y.max - x.max)) else { continue };
                metrics.push(MetricDelta {
                    metric: m.id.clone(),
                    unit: m.unit,
                    mean_percent: percent(x.avg, md),
                    baseline: x,
                    candidate: y,
                    mean_delta: md,
                    max_delta: xd,
                });
            }
            _ => missing.push(format!("{} has no values on one of the two sides", m.id)),
        }
    }
    let one_sided = ca.len().abs_diff(cb.len());
    if one_sided > 0 || ca.iter().any(|m| !cb.iter().any(|n| n.id == m.id)) {
        missing.push("some metrics exist on one side only and are not compared".into());
    }
    metrics.sort_by(|x, y| {
        let rx = x.mean_percent.map_or(0.0, f64::abs);
        let ry = y.mean_percent.map_or(0.0, f64::abs);
        ry.partial_cmp(&rx).unwrap_or(std::cmp::Ordering::Equal).then_with(|| x.metric.cmp(&y.metric))
    });
    metrics.truncate(MAX_METRIC_DELTAS);

    // Inventory.
    // A test run is compared with the configuration in force when it started; a whole recording with its
    // first (same session) or last snapshot.
    let pick = |s: &Side, whole: SnapshotPick| match &s.test {
        Some(_) => SnapshotPick::AtOrBefore { ms: s.summary.span.start_ms },
        None => whole,
    };
    let same_session = a.sq.id() == b.sq.id();
    let inv: Option<InventoryDiff> = Some(q.inventory_diff(
        (a.sq.id(), pick(&a, if same_session { SnapshotPick::First } else { SnapshotPick::Last })),
        (b.sq.id(), pick(&b, SnapshotPick::Last)),
    )?);
    let inventory = inv.map(|d| {
        missing.extend(d.missing.iter().cloned());
        d.changes
    });

    // Overclocking summary.
    let mut observations: Vec<Observation> = Vec::new();
    for m in &metrics {
        if !matches!(m.unit, Unit::Hertz | Unit::Volts | Unit::Watts | Unit::Celsius) {
            continue;
        }
        let Some(p) = m.mean_percent else { continue };
        if p.abs() < 1.0 {
            continue;
        }
        observations.push(Observation {
            text: format!(
                "{} {}: mean {} to {} ({p:+.1} percent); peak {} to {}",
                m.metric,
                unit_name(m.unit),
                describe_level(m.unit, m.baseline.avg),
                describe_level(m.unit, m.candidate.avg),
                describe_level(m.unit, m.baseline.max),
                describe_level(m.unit, m.candidate.max),
            ),
            source: m.metric.as_str().to_string(),
        });
    }
    if let Some(ch) = &inventory {
        for c in ch.iter().filter(|c| c.notable).take(20) {
            observations.push(change_observation(c));
        }
    }
    let (ea, trunc_a) = count_events(&a.sq, a.summary.span, a.summary.boot_id.as_ref())?;
    let (eb, trunc_b) = count_events(&b.sq, b.summary.span, b.summary.boot_id.as_ref())?;
    if trunc_a + trunc_b > 0 {
        missing.push("event counts were truncated at 50000 events on at least one side".into());
    }
    let (th_a, th_b) = (
        ea.get(&GroupKind::ThermalEvent).copied().unwrap_or(0),
        eb.get(&GroupKind::ThermalEvent).copied().unwrap_or(0),
    );
    if th_a != th_b {
        observations.push(Observation {
            text: format!("thermal-limit reports: {th_a} to {th_b} (throttling limits performance; it is not by itself instability)"),
            source: "events".into(),
        });
    }
    let mut signals: Vec<InstabilitySignal> = Vec::new();
    for kind in ALL_KINDS {
        let Some(text) = signal_kind(kind) else { continue };
        let (x, y) = (ea.get(&kind).copied().unwrap_or(0), eb.get(&kind).copied().unwrap_or(0));
        if y > x {
            signals.push(InstabilitySignal {
                text: format!("more {text} on the candidate side"),
                baseline_count: x,
                candidate_count: y,
            });
        }
    }
    if let (Some(x), Some(y)) = (errors.baseline_errors, errors.candidate_errors)
        && y > x
    {
        signals.push(InstabilitySignal {
            text: "more verified mismatches against known answers on the candidate side".into(),
            baseline_count: x,
            candidate_count: y,
        });
    }
    if let (Some(x), Some(y)) = (errors.baseline_first_error_ms, errors.candidate_first_error_ms)
        && y < x
    {
        signals.push(InstabilitySignal {
            text: "the first verified error came sooner on the candidate side".into(),
            baseline_count: 1,
            candidate_count: 1,
        });
    }
    if let (Some(va), Some(vb)) = (&a.summary.verdict, &b.summary.verdict) {
        match (verdict_rank(va), verdict_rank(vb)) {
            (Some(x), Some(y)) if y > x => signals.push(InstabilitySignal {
                text: "the candidate test has a worse verdict than the baseline test".into(),
                baseline_count: 0,
                candidate_count: 1,
            }),
            _ => {}
        }
        // A user stop, a test that broke itself and missing prerequisites are not instability signals:
        // the side is simply not comparable on its verdict.
        for (name, v) in [("baseline", va), ("candidate", vb)] {
            if verdict_rank(v).is_none() {
                not_like.push(format!("the {name} test {}; its verdict cannot be compared", verdict_words(v)));
            }
        }
    }
    let (verdict, statement) = if !not_like.is_empty() && signals.is_empty() {
        (
            OverclockVerdict::NotComparable,
            "The runs are not like for like, so absence of instability signals says little.".to_string(),
        )
    } else if !signals.is_empty() {
        (OverclockVerdict::MoreInstabilitySignals, "The candidate shows more failure indicators than the baseline. Neutral differences such as higher clocks or temperatures are listed separately.".to_string())
    } else {
        (OverclockVerdict::NoNewInstabilitySignals, "No additional failure indicators were found on the candidate side. This does not show that the settings are stable: only longer, varied testing can build that confidence.".to_string())
    };
    observations.sort_by(|x, y| x.source.cmp(&y.source).then_with(|| x.text.cmp(&y.text)));
    missing.sort();
    missing.dedup();

    let baseline_mark = baseline_marks(q, a.sq.id())?.into_iter().rfind(|m| m.at_ms < a.summary.span.end_ms);
    let statement = match &baseline_mark {
        Some(m) if m.stock => {
            format!("The baseline is the user's marked stock-settings recording. {statement}")
        }
        Some(m) => format!("The baseline is the user's marked recording \"{}\". {statement}", m.label),
        None => statement,
    };
    Ok(CompareReport {
        baseline_mark,
        baseline: a.summary,
        candidate: b.summary,
        scores,
        params,
        errors,
        metrics,
        inventory,
        overclock: OverclockSummary { observations, instability_signals: signals, verdict, statement },
        not_like_for_like: not_like,
        missing,
        caveats: vec![
            "Differences are reported as measured; a difference alone does not say which setting caused it.".into(),
            "Absence of failure indicators in a finite run is not evidence of stability.".into(),
        ],
    })
}

#[cfg(test)]
mod change_observation_tests {
    use super::*;
    use crate::inventory::{ChangeClass, ChangeKind};

    fn change(path: &str, old: &str, new: &str) -> Change {
        Change {
            path: path.into(),
            kind: ChangeKind::Changed,
            old: Some(old.into()),
            new: Some(new.into()),
            class: ChangeClass::Other,
            notable: true,
        }
    }

    #[test]
    fn identifying_values_do_not_enter_the_running_text() {
        let o = change_observation(&change("bios.serial_number", "SNPLANT12345X", "SNPLANT99999Y"));
        assert!(!o.text.contains("SNPLANT"), "{}", o.text);
        assert_eq!(o.source, "bios.serial_number");
        let o = change_observation(&change("identity.ssid", "PlantedWifiNet", "Other"));
        assert!(!o.text.contains("Planted") && !o.text.contains("Other"), "{}", o.text);
    }

    #[test]
    fn ordinary_values_stay_in_the_running_text() {
        let o = change_observation(&change("kernel.release", "6.8", "6.9"));
        assert!(o.text.contains("6.8 to 6.9"), "{}", o.text);
    }
}
