//! What the Results view needs from the recordings, behind a trait: every stored test run, and the
//! comparison of two of them. The real implementation reads the store through `hypsicare-analyze`; the demo
//! implementation (see `demo.rs`) runs the very same code over a synthetic store. Every method may block, so
//! the view only calls them from jobs.

// The module is private to the view; its items are documented but not exported.
#![allow(unreachable_pub)]

use super::model::{ResultRow, ResultsData, Role, RunKey, date_text, kind_label, score_cells, split_name};
use crate::services::results_store::{ResultsStore, mark_baseline_in, store_of};
use crate::theme::SeriesKind;
use crate::widgets::graph::GraphPoint;
use crate::widgets::sanitize_inline;
use hypsicare_analyze::compare::{
    BaselineMark, CompareReport, CompareRequest, RunRef, baseline_marks, compare, find_stock_baseline,
};
use hypsicare_analyze::query::{TestEntry, TestState};
use hypsicare_analyze::{AnalyzeError, Query, Scope};
use hypsicare_core::{CancelToken, MetricId, Missing, Paths, Reading, TimeRange, Unavailable, Unit};
use hypsicare_store::{Bucket, BucketStatus, Store};

/// Buckets per graph side: enough for a smooth line, few enough to stay cheap.
const GRAPH_BUCKETS: usize = 48;

/// The source of results and comparisons.
pub trait ResultsProvider: Send + Sync {
    /// Reads every stored test run of every recording.
    ///
    /// # Errors
    /// The stored results could not be listed at all.
    fn load(&self, cancel: &CancelToken) -> Result<ResultsData, Missing>;

    /// Compares two stored runs.
    ///
    /// # Errors
    /// A run is not recorded (any more), or the recordings could not be read.
    fn compare(&self, baseline: &RunKey, candidate: &RunKey, cancel: &CancelToken) -> Result<Comparison, Missing>;

    /// The runs as Markdown (`hypsicare-report`'s shared wording), with identifiers replaced by `redactor`.
    ///
    /// # Errors
    /// A run is not recorded (any more), or the recordings could not be read.
    fn markdown(
        &self,
        keys: &[RunKey],
        redactor: &hypsicare_core::Redactor,
        cancel: &CancelToken,
    ) -> Result<String, Missing>;

    /// Adds the baseline mark `label` to the result `key` (started at `started_ms`, when known): the note
    /// goes into the saved copy of the result, so it works with no recording running.
    ///
    /// # Errors
    /// The result has no saved copy, or the copy could not be written.
    fn mark_baseline(
        &self,
        key: &RunKey,
        started_ms: Option<i64>,
        label: &str,
        cancel: &CancelToken,
    ) -> Result<(), Missing>;
}

/// One metric on both sides of a comparison, ready to draw: times are milliseconds from each run's own start.
#[derive(Debug, Clone, PartialEq)]
pub struct PairSeries {
    /// Legend text.
    pub label: &'static str,
    /// Colour family.
    pub kind: SeriesKind,
    /// The baseline side, or why it has none.
    pub baseline: Reading<Vec<GraphPoint>>,
    /// The candidate side, or why it has none.
    pub candidate: Reading<Vec<GraphPoint>>,
}

/// One graph of the side-by-side view.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphPair {
    /// Title.
    pub title: &'static str,
    /// The unit of the axis.
    pub unit: Unit,
    /// The series on it.
    pub series: Vec<PairSeries>,
    /// A longer stretch without a sample than this is a gap, in milliseconds.
    pub gap_ms: f64,
}

/// A comparison with everything the view draws.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    /// The reference run.
    pub baseline: RunKey,
    /// The run under question.
    pub candidate: RunKey,
    /// The analysis (deltas, settings diff, errors, inventory changes, caveats).
    pub report: CompareReport,
    /// Metric graphs of both runs.
    pub graphs: Vec<GraphPair>,
    /// Length of the baseline run in milliseconds.
    pub baseline_len_ms: i64,
    /// Length of the candidate run in milliseconds.
    pub candidate_len_ms: i64,
    /// The newest recording marked `baseline: stock` made before the candidate started, if any.
    pub stock: Option<StockBaseline>,
    /// Whether the baseline's and the candidate's recording hold an inventory snapshot at all.
    pub inventory_recorded: (bool, bool),
    /// The Hypsicare version that recorded the baseline and the candidate, where the recording says.
    pub versions: [Option<String>; 2],
}

/// A recording the user marked as their restored stock settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StockBaseline {
    /// The recording.
    pub session: String,
    /// When the mark was made (unix ms).
    pub marked_ms: i64,
}

/// The real store of this user.
#[derive(Debug, Clone)]
pub struct RealProvider {
    paths: Paths,
}

impl RealProvider {
    /// A provider over the sessions directory of `paths`.
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self { paths }
    }
}

impl RealProvider {
    fn recordings(&self) -> Store {
        Store::new(&self.paths)
    }

    fn saved(&self) -> Store {
        store_of(&self.paths)
    }

    /// The store the session of `key` lives in: the saved results when they hold it, else the recordings.
    fn store_of_key(&self, key: &RunKey) -> Store {
        let saved = self.saved();
        if saved.session_info(&key.session).is_ok() { saved } else { self.recordings() }
    }

    /// The saved copy of the run `key` names, when the run is in a recording.
    fn saved_copy(&self, key: &RunKey, cancel: &CancelToken) -> Result<Option<RunKey>, Missing> {
        let found = ResultsStore::at(self.saved().sessions_dir()).find(&key.run, None, cancel)?;
        Ok(found.map(|session| RunKey { session, run: key.run.clone() }))
    }
}

impl ResultsProvider for RealProvider {
    fn load(&self, cancel: &CancelToken) -> Result<ResultsData, Missing> {
        let mut data = load_from(&self.recordings(), cancel)?;
        let saved = self.saved();
        // a results directory that does not exist yet has nothing to show: that is not a problem
        if saved.sessions_dir().is_dir() {
            match load_labelled(&saved, cancel, SAVED_RESULT) {
                Ok(s) => merge_saved(&mut data, s),
                Err(e) => data.notes.push(format!("The saved results could not be read: {e}")),
            }
        }
        Ok(data)
    }

    fn compare(&self, baseline: &RunKey, candidate: &RunKey, cancel: &CancelToken) -> Result<Comparison, Missing> {
        let (sb, sc) = (self.store_of_key(baseline), self.store_of_key(candidate));
        if sb.sessions_dir() == sc.sessions_dir() {
            return compare_in(&sb, baseline, candidate, cancel);
        }
        // one run is in a recording and the other only a saved result: compare the saved copies of both
        // (they hold no sensor readings, which the graphs then say)
        let saved = self.saved();
        let pick = |k: &RunKey| -> Result<RunKey, Missing> {
            if saved.session_info(&k.session).is_ok() {
                return Ok(k.clone());
            }
            self.saved_copy(k, cancel)?.ok_or_else(|| {
                Missing::unsupported(
                    "one run is in a recording and the other is a saved result, and this run has no saved copy \
                     (it was recorded before results were saved separately): pick two runs from the same place",
                )
            })
        };
        compare_in(&saved, &pick(baseline)?, &pick(candidate)?, cancel)
    }

    fn markdown(
        &self,
        keys: &[RunKey],
        redactor: &hypsicare_core::Redactor,
        cancel: &CancelToken,
    ) -> Result<String, Missing> {
        let mut out = String::new();
        for k in keys {
            out.push_str(&markdown_in(&self.store_of_key(k), std::slice::from_ref(k), redactor, cancel)?);
        }
        Ok(out)
    }

    fn mark_baseline(
        &self,
        key: &RunKey,
        started_ms: Option<i64>,
        label: &str,
        cancel: &CancelToken,
    ) -> Result<(), Missing> {
        let saved = self.saved();
        let session = if saved.session_info(&key.session).is_ok() {
            key.session.clone()
        } else {
            ResultsStore::at(saved.sessions_dir()).find(&key.run, started_ms, cancel)?.ok_or_else(|| {
                Missing::unsupported(
                    "this result has no saved copy to mark (it was recorded before results were saved separately)",
                )
            })?
        };
        mark_baseline_in(&saved, &session, label, now_ms())
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// What the Session column says of a result that is not part of a recording.
pub const SAVED_RESULT: &str = "saved result";

/// Adds the rows of the saved results to `data`. A run that a recording holds as well keeps its recording
/// row (it has the sensor readings); the saved copy only lends its baseline tag when the row has none.
fn merge_saved(data: &mut ResultsData, saved: ResultsData) {
    data.notes.extend(saved.notes);
    for row in saved.rows {
        match data.rows.iter_mut().find(|r| r.key.run == row.key.run) {
            Some(existing) => {
                if existing.tag.is_none() {
                    existing.tag = row.tag;
                }
            }
            None => data.rows.push(row),
        }
    }
    data.rows.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then_with(|| b.session.cmp(&a.session)));
}

/// The runs `keys` as Markdown, one after the other.
///
/// # Errors
/// A run is not recorded (any more), or a recording cannot be read.
pub fn markdown_in(
    store: &Store,
    keys: &[RunKey],
    redactor: &hypsicare_core::Redactor,
    cancel: &CancelToken,
) -> Result<String, Missing> {
    let q = Query::new(store, Scope::All).with_cancel(cancel.clone());
    let mut out = String::new();
    for k in keys {
        let tests = q.session(&k.session).and_then(|s| s.tests()).map_err(|e| analyze_missing(&e))?;
        let entry = tests
            .tests
            .iter()
            .find(|t| t.run == k.run)
            .ok_or_else(|| Missing::not_present(format!("run {} in session {}", k.run.0, k.session)))?;
        out.push_str(&hypsicare_report::snippet::test_entry_to_markdown(entry, Some(redactor)));
        out.push('\n');
    }
    Ok(out)
}

fn cancelled() -> Missing {
    Missing::error("cancelled")
}

fn analyze_missing(e: &AnalyzeError) -> Missing {
    Missing::error(e.to_string())
}

/// Reads every test run of every recording in `store`. A recording that cannot be read is named in the
/// notes and the others are still shown.
///
/// # Errors
/// The recordings could not be listed, or the job was cancelled.
pub fn load_from(store: &Store, cancel: &CancelToken) -> Result<ResultsData, Missing> {
    load_labelled(store, cancel, "")
}

/// [`load_from`] where every row's Session column says `label` instead of the session id (when not empty).
fn load_labelled(store: &Store, cancel: &CancelToken, label: &str) -> Result<ResultsData, Missing> {
    let q = Query::new(store, Scope::All).with_cancel(cancel.clone());
    let sessions = q.list_sessions().map_err(|e| analyze_missing(&e))?;
    let mut data = ResultsData { sessions: sessions.len(), ..ResultsData::default() };
    for s in &sessions {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let sq = match q.session(&s.id) {
            Ok(sq) => sq,
            Err(e) => {
                data.notes.push(format!("Recording {} could not be opened: {e}", s.id));
                continue;
            }
        };
        let tag = match baseline_marks(&q, &s.id) {
            Ok(marks) => tag_of(&marks),
            Err(e) => {
                data.notes.push(format!("Baseline marks of {} could not be read: {e}", s.id));
                None
            }
        };
        let session_text = s.id.to_string();
        match sq.tests() {
            Ok(r) => {
                if r.skipped_frames > 0 {
                    data.notes.push(format!(
                        "Recording {}: {} skipped; a damaged result can make a finished run look unfinished.",
                        s.id,
                        crate::widgets::chips::count(r.skipped_frames, "damaged frame was", "damaged frames were")
                    ));
                }
                if r.withheld > 0 {
                    data.notes.push(format!(
                        "Recording {}: {} withheld by the sharing scope.",
                        s.id,
                        crate::widgets::chips::count(r.withheld, "run is", "runs are")
                    ));
                }
                data.rows.extend(
                    r.tests
                        .iter()
                        .map(|t| row_from(if label.is_empty() { &session_text } else { label }, &s.id, t, tag.clone())),
                );
            }
            Err(e) => data.notes.push(format!("Test results of {} could not be read: {e}", s.id)),
        }
    }
    data.rows.sort_by(|a, b| b.started_ms.cmp(&a.started_ms).then_with(|| b.session.cmp(&a.session)));
    Ok(data)
}

/// The tag text of a recording from its baseline marks (the newest wins).
fn tag_of(marks: &[BaselineMark]) -> Option<String> {
    marks.last().map(|m| {
        let label = sanitize_inline(&m.label, 40);
        if label.is_empty() { "baseline".to_string() } else { format!("baseline: {label}") }
    })
}

fn row_from(session_text: &str, session: &hypsicare_core::SessionId, t: &TestEntry, tag: Option<String>) -> ResultRow {
    let raw_name =
        t.name.clone().or_else(|| t.kind.map(|k| kind_label(k).to_string())).unwrap_or_else(|| t.run.0.clone());
    let (test, preset) = split_name(&sanitize_inline(&raw_name, 80));
    let span = t.span();
    let started_ms = t.started.or(t.last_seen).map(|x| x.wall_ms);
    let finished = t.ended.is_some();
    let (score, score_value, score_hover) = score_cells(&t.scores, &t.notes);
    ResultRow {
        key: RunKey { session: session.clone(), run: t.run.clone() },
        started_ms,
        date: date_text(started_ms),
        test,
        kind: t.kind,
        preset: preset.unwrap_or("\u{2014}").to_string(),
        verdict: t.verdict.clone(),
        provisional: t.state == TestState::Running,
        score,
        score_value,
        score_hover,
        duration_ms: span.map(|r| u64::try_from(r.end_ms.saturating_sub(r.start_ms)).unwrap_or(0)),
        duration_open: !finished,
        view_moved: hypsicare_core::view_was_moved(&t.notes),
        session: session_text.to_string(),
        tag,
        errors: t.error_count,
        role: Role::None,
    }
}

/// Compares two stored runs and gathers their metric graphs.
///
/// # Errors
/// A run is not recorded, a recording cannot be read, or the job was cancelled.
pub fn compare_in(
    store: &Store,
    baseline: &RunKey,
    candidate: &RunKey,
    cancel: &CancelToken,
) -> Result<Comparison, Missing> {
    let q = Query::new(store, Scope::All).with_cancel(cancel.clone());
    let rb = RunRef::Test { session: baseline.session.clone(), run: baseline.run.clone() };
    let rc = RunRef::Test { session: candidate.session.clone(), run: candidate.run.clone() };
    let report =
        compare(&q, &CompareRequest { baseline: rb, candidate: rc.clone() }).map_err(|e| analyze_missing(&e))?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let stock = find_stock_baseline(&q, &rc)
        .ok()
        .flatten()
        .map(|(r, m)| StockBaseline { session: session_of(&r), marked_ms: m.at_ms });
    let inventory_recorded = (has_inventory(&q, baseline), has_inventory(&q, candidate));
    let graphs = graphs_for(&q, baseline, candidate, report.baseline.span, report.candidate.span, cancel);
    Ok(Comparison {
        baseline: baseline.clone(),
        candidate: candidate.clone(),
        baseline_len_ms: report.baseline.span.end_ms.saturating_sub(report.baseline.span.start_ms),
        candidate_len_ms: report.candidate.span.end_ms.saturating_sub(report.candidate.span.start_ms),
        versions: [
            version_of(store, baseline, report.baseline.span.start_ms, cancel),
            version_of(store, candidate, report.candidate.span.start_ms, cancel),
        ],
        report,
        graphs,
        stock,
        inventory_recorded,
    })
}

/// The Hypsicare version that was writing the recording of `key` when the run started at `at_ms`; `None` when
/// the recording does not say.
fn version_of(store: &Store, key: &RunKey, at_ms: i64, cancel: &CancelToken) -> Option<String> {
    let starts = store.open_session(&key.session).ok()?.session_starts(cancel).ok()?;
    let start = starts.iter().rev().find(|s| s.ts.wall_ms <= at_ms).or_else(|| starts.first())?;
    Some(sanitize_inline(&start.app_version, 30)).filter(|v| !v.is_empty())
}

/// Whether the recording of `key` holds at least one inventory snapshot.
fn has_inventory(q: &Query, key: &RunKey) -> bool {
    q.session(&key.session).and_then(|sq| sq.inventory()).is_ok_and(|l| !l.entries.is_empty())
}

fn session_of(r: &RunRef) -> String {
    match r {
        RunRef::Test { session, .. } | RunRef::Session { session, .. } => session.to_string(),
    }
}

/// One graph: its title, unit, and its series with candidate metric ids (the first that was recorded wins).
struct GroupSpec {
    title: &'static str,
    unit: Unit,
    series: &'static [SeriesSpec],
}

struct SeriesSpec {
    label: &'static str,
    kind: SeriesKind,
    /// Exact ids, tried in order.
    ids: &'static [&'static str],
    /// If none of `ids` exists: the first id with this prefix and suffix.
    pattern: Option<(&'static str, &'static str)>,
}

const GROUPS: &[GroupSpec] = &[
    GroupSpec {
        title: "Temperature",
        unit: Unit::Celsius,
        series: &[
            SeriesSpec {
                label: "CPU package",
                kind: SeriesKind::Temperature,
                ids: &["cpu.package.0.temp", "cpu.package.0.tctl", "hwmon.k10temp.tctl", "hwmon.coretemp.package_id_0"],
                pattern: None,
            },
            SeriesSpec {
                label: "GPU",
                kind: SeriesKind::Gpu,
                ids: &["gpu.0.temp", "gpu.0.temp_junction"],
                pattern: None,
            },
        ],
    },
    GroupSpec {
        title: "Power",
        unit: Unit::Watts,
        series: &[
            SeriesSpec {
                label: "CPU package",
                kind: SeriesKind::Power,
                ids: &["cpu.rapl.package_0.power"],
                pattern: Some(("cpu.rapl.package", ".power")),
            },
            SeriesSpec { label: "GPU", kind: SeriesKind::Gpu, ids: &["gpu.0.power"], pattern: None },
        ],
    },
    GroupSpec {
        title: "Clocks",
        unit: Unit::Hertz,
        series: &[
            SeriesSpec { label: "CPU core 0", kind: SeriesKind::Cpu, ids: &["cpu.core.0.freq"], pattern: None },
            SeriesSpec { label: "GPU core", kind: SeriesKind::Gpu, ids: &["gpu.0.clock.core"], pattern: None },
        ],
    },
    GroupSpec {
        title: "Throttling",
        unit: Unit::Count,
        series: &[SeriesSpec {
            label: "CPU thermal throttle events",
            kind: SeriesKind::Fan,
            ids: &["thermal.throttle.core.count"],
            pattern: None,
        }],
    },
];

/// The metric ids a recording holds, or the reason it could not be listed.
fn catalogue_ids(q: &Query, key: &RunKey) -> Result<Vec<String>, Missing> {
    let sq = q.session(&key.session).map_err(|e| analyze_missing(&e))?;
    let cat = sq.catalogue().map_err(|e| analyze_missing(&e))?;
    Ok(cat.into_iter().map(|m| m.id.0).collect())
}

fn pick_id(spec: &SeriesSpec, have: &[String]) -> Option<String> {
    spec.ids.iter().find(|id| have.iter().any(|h| h == **id)).map(|s| (*s).to_string()).or_else(|| {
        let (pre, suf) = spec.pattern?;
        have.iter().find(|h| h.starts_with(pre) && h.ends_with(suf)).cloned()
    })
}

fn points_of(q: &Query, key: &RunKey, id: &str, span: TimeRange) -> Reading<Vec<GraphPoint>> {
    let sq = match q.session(&key.session) {
        Ok(sq) => sq,
        Err(e) => return Reading::Unavailable(analyze_missing(&e)),
    };
    let res = match sq.series(&MetricId::new(id), Some(span), GRAPH_BUCKETS) {
        Ok(r) => r,
        Err(e) => return Reading::Unavailable(analyze_missing(&e)),
    };
    let points = bucket_points(&res.series.buckets, span.start_ms);
    if points.iter().any(|p| p.v.is_some()) {
        Reading::new(points)
    } else {
        Reading::Unavailable(Missing::with_detail(
            points.iter().find_map(|p| p.why).unwrap_or(Unavailable::NotSampled),
            "no value was recorded while this run was going",
        ))
    }
}

/// The points of a series, from the start of the run. A bucket is missing when the recording says so (an
/// unreadable value, a recorded gap). One that simply lies between two samples, as in a run shorter than
/// the buckets are many, is no point at all; a long stretch of them is a gap by [`gap_threshold`].
fn bucket_points(buckets: &[Bucket], start_ms: i64) -> Vec<GraphPoint> {
    let point = |b: &Bucket| {
        let t = ((b.start_ms + b.end_ms) / 2 - start_ms) as f64;
        match (&b.stats, b.status()) {
            (Some(s), _) if s.avg.is_finite() => Some(GraphPoint::value(t, s.avg)),
            (None, BucketStatus::NoSamples) => None,
            _ => Some(GraphPoint::missing(t, b.unavailable.unwrap_or(Unavailable::NotSampled))),
        }
    };
    buckets.iter().filter_map(point).collect()
}

/// How far apart the values of these series may lie before the space between them is a gap: two and a half
/// times the usual distance (the median) of the series sampled least often.
fn gap_threshold(series: &[PairSeries]) -> f64 {
    let sides = series.iter().flat_map(|s| [&s.baseline, &s.candidate]).filter_map(Reading::value);
    let usual = sides.filter_map(|points| {
        let times: Vec<f64> = points.iter().filter(|p| p.v.is_some()).map(|p| p.t).collect();
        let mut apart: Vec<f64> = times.windows(2).map(|w| w[1] - w[0]).collect();
        apart.sort_by(f64::total_cmp);
        apart.get(apart.len() / 2).copied()
    });
    (2.5 * usual.fold(0.0, f64::max)).max(1000.0)
}

fn graphs_for(
    q: &Query,
    baseline: &RunKey,
    candidate: &RunKey,
    bspan: TimeRange,
    cspan: TimeRange,
    cancel: &CancelToken,
) -> Vec<GraphPair> {
    let missing_side = |e: &Missing| Reading::<Vec<GraphPoint>>::Unavailable(e.clone());
    let (bids, cids) = (catalogue_ids(q, baseline), catalogue_ids(q, candidate));
    let mut out = Vec::new();
    for g in GROUPS {
        let mut series = Vec::new();
        for s in g.series {
            if cancel.is_cancelled() {
                return out;
            }
            let side = |ids: &Result<Vec<String>, Missing>, key: &RunKey, span: TimeRange| match ids {
                Err(e) => missing_side(e),
                Ok(have) => match pick_id(s, have) {
                    Some(id) => points_of(q, key, &id, span),
                    None => Reading::Unavailable(Missing::not_present(format!(
                        "{} was not recorded in this recording",
                        s.label
                    ))),
                },
            };
            series.push(PairSeries {
                label: s.label,
                kind: s.kind,
                baseline: side(&bids, baseline, bspan),
                candidate: side(&cids, candidate, cspan),
            });
        }
        let gap_ms = gap_threshold(&series);
        out.push(GraphPair { title: g.title, unit: g.unit, series, gap_ms });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_picked_in_order_then_by_pattern() {
        let spec = &GROUPS[1].series[0];
        let have = vec!["cpu.rapl.package_1.power".to_string(), "x".to_string()];
        assert_eq!(pick_id(spec, &have).as_deref(), Some("cpu.rapl.package_1.power"));
        let have = vec!["cpu.rapl.package_0.power".to_string(), "cpu.rapl.package_1.power".to_string()];
        assert_eq!(pick_id(spec, &have).as_deref(), Some("cpu.rapl.package_0.power"));
        assert_eq!(pick_id(spec, &["nothing".to_string()]), None);
        // The core and DRAM sub-domains are parts of a package, never "CPU package power".
        let have = vec!["cpu.rapl.core_0.power".to_string(), "cpu.rapl.dram_0.power".to_string()];
        assert_eq!(pick_id(spec, &have), None);
        let t = &GROUPS[0].series[0];
        assert_eq!(pick_id(t, &["hwmon.k10temp.tctl".to_string()]).as_deref(), Some("hwmon.k10temp.tctl"));
    }

    #[test]
    fn a_missing_sessions_directory_is_an_empty_result_not_an_error() {
        let dir = std::env::temp_dir().join(format!("hypsicare-results-none-{}", std::process::id()));
        let store = Store::at(dir.join("sessions"));
        let d = load_from(&store, &CancelToken::new()).expect("empty");
        assert!(d.rows.is_empty() && d.sessions == 0 && d.notes.is_empty());
    }

    #[test]
    fn tags_name_the_label_or_just_the_baseline() {
        assert_eq!(tag_of(&[]), None);
    }

    /// Buckets over a run of `len_ms` with a sample every `step_ms`, as the store builds them.
    fn buckets(len_ms: i64, step_ms: i64, lost: impl Fn(i64) -> bool) -> Vec<Bucket> {
        let n = GRAPH_BUCKETS as i64;
        let width = (len_ms + n - 1) / n;
        (0..n)
            .map(|i| {
                let (start_ms, end_ms) = (i * width, (i + 1) * width);
                let count = (start_ms..end_ms).filter(|t| t % step_ms == 0 && !lost(*t)).count() as u64;
                Bucket {
                    start_ms,
                    end_ms,
                    stats: (count > 0).then_some(hypsicare_store::BucketStats {
                        min: 1.0,
                        max: 1.0,
                        avg: 1.0,
                        n: count,
                    }),
                    missing: 0,
                    unavailable: None,
                    in_gap: false,
                }
            })
            .collect()
    }

    fn gaps_in(points: Vec<GraphPoint>) -> usize {
        let pair = PairSeries {
            label: "x",
            kind: SeriesKind::Cpu,
            baseline: Reading::Value(points.clone()),
            candidate: Reading::Unavailable(Missing::not_present("x")),
        };
        crate::widgets::graph::segment(&points, gap_threshold(&[pair])).gaps.len()
    }

    /// Fewer samples than buckets left every other bucket empty, and the line fell apart into dots.
    #[test]
    fn a_short_run_draws_one_line_and_a_real_hole_stays_a_gap() {
        for (len, step) in [(120_000, 5_000), (30_000, 5_000), (30_000, 1_000), (300_000, 5_000), (3_600_000, 1_000)] {
            let whole = bucket_points(&buckets(len, step, |_| false), 0);
            assert!(whole.iter().all(|p| p.v.is_some()), "{len} ms every {step} ms: {whole:?}");
            assert_eq!(gaps_in(whole), 0, "{len} ms every {step} ms");
        }
        let hole = |t: i64| (40_000..75_000).contains(&t);
        assert_eq!(gaps_in(bucket_points(&buckets(120_000, 5_000, hole), 0)), 1, "nothing was sampled for 35 s");
        // the recording says why a value is missing: that is shown, however short it is
        let mut b = buckets(300_000, 5_000, |_| false);
        (b[10].stats, b[10].missing, b[10].unavailable) = (None, 1, Some(Unavailable::PermissionDenied));
        (b[20].stats, b[20].in_gap) = (None, true);
        let points = bucket_points(&b, 0);
        let why: Vec<_> = points.iter().filter_map(|p| p.why).collect();
        assert_eq!(why, [Unavailable::PermissionDenied, Unavailable::NotSampled]);
        assert_eq!(gaps_in(points), 2);
    }
}
