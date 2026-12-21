//! The data model of the Results view: one table row per stored test run, the filters, and the
//! select-two logic. Everything here is pure (no I/O, no drawing) so it is unit-tested.

// The module is private to the view; its items are documented but not exported.
#![allow(unreachable_pub)]

use crate::units::{format_seconds, format_utc_datetime};
use crate::widgets::{sanitize_inline, verdict_text};
use hypsicare_core::{Score, SessionId, TestKind, TestRunId, Verdict};
use std::cmp::Ordering;

/// The presets a Stability run writes into the test name after a middle dot (`CPU stress · Quick check`).
pub const PRESETS: [&str; 4] = ["Quick check", "Sustained", "Alternating load / idle", "Custom"];

/// Identifies one stored test run: the recording it is in and its run id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunKey {
    /// The recording.
    pub session: SessionId,
    /// The run inside it.
    pub run: TestRunId,
}

/// Which role a picked row plays in a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Not picked.
    None,
    /// The reference side.
    Baseline,
    /// The side under question.
    Candidate,
}

impl Role {
    /// The word the table shows.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Baseline => "baseline",
            Self::Candidate => "candidate",
        }
    }
}

/// One stored test run, with every text the table shows precomputed (cells are plain functions).
#[derive(Debug, Clone, PartialEq)]
pub struct ResultRow {
    /// Where the run lives.
    pub key: RunKey,
    /// Start (unix ms); `None` when no record carried a time.
    pub started_ms: Option<i64>,
    /// Date and time text.
    pub date: String,
    /// The test's name without its preset.
    pub test: String,
    /// The test kind, if the start record survived.
    pub kind: Option<TestKind>,
    /// The preset, or `—` when the name carries none.
    pub preset: String,
    /// The verdict (for a running or unfinished run: what the recording says, see `provisional`).
    pub verdict: Verdict,
    /// The run may still be running in a live recording: the verdict is not final and the table says so.
    pub provisional: bool,
    /// The first score as text, if the run has one.
    pub score: Option<String>,
    /// The first score's value, for sorting.
    pub score_value: Option<f64>,
    /// All scores, for the hover text.
    pub score_hover: String,
    /// Length of the run in milliseconds; for a run that did not end cleanly the time up to its last record.
    pub duration_ms: Option<u64>,
    /// The duration is a lower bound (no end was recorded).
    pub duration_open: bool,
    /// The recording id.
    pub session: String,
    /// The baseline tag of the recording (`baseline: stock`), if the user marked one.
    pub tag: Option<String>,
    /// Errors recorded.
    pub errors: u64,
    /// The role in the current comparison.
    pub role: Role,
}

impl ResultRow {
    /// The text the filter box matches: everything the row shows.
    #[must_use]
    pub fn search_text(&self) -> String {
        format!(
            "{} {} {} {} {} {} {}",
            self.date,
            self.test,
            self.preset,
            verdict_text(&self.verdict),
            self.score.as_deref().unwrap_or(""),
            self.session,
            self.tag.as_deref().unwrap_or("")
        )
    }

    /// The duration as table text.
    #[must_use]
    pub fn duration_text(&self) -> String {
        match self.duration_ms {
            Some(ms) => {
                let s = format_seconds(ms as f64 / 1000.0);
                if self.duration_open { format!("\u{2265} {s}") } else { s }
            }
            None => "\u{2014}".to_string(),
        }
    }
}

/// What a load of the stored results found.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResultsData {
    /// Every run, newest first.
    pub rows: Vec<ResultRow>,
    /// Recordings that were read.
    pub sessions: usize,
    /// Things that could not be read or were left out, in words (never silently dropped).
    pub notes: Vec<String>,
}

/// The verdict classes of the filter box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerdictFilter {
    /// Everything.
    #[default]
    All,
    /// `No errors detected`.
    NoErrors,
    /// `Errors verified`.
    Errors,
    /// `Problems detected`.
    Problems,
    /// `Interrupted`.
    Interrupted,
    /// `Could not run`.
    CouldNotRun,
    /// `Unsupported`.
    Unsupported,
}

impl VerdictFilter {
    /// All choices in menu order.
    pub const ALL: [VerdictFilter; 7] = [
        Self::All,
        Self::NoErrors,
        Self::Errors,
        Self::Problems,
        Self::Interrupted,
        Self::CouldNotRun,
        Self::Unsupported,
    ];

    /// The menu text: the verdict vocabulary itself.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All verdicts",
            Self::NoErrors => "No errors detected",
            Self::Errors => "Errors verified",
            Self::Problems => "Problems detected",
            Self::Interrupted => "Interrupted",
            Self::CouldNotRun => "Could not run",
            Self::Unsupported => "Unsupported",
        }
    }

    /// Whether `v` belongs to this class.
    #[must_use]
    pub fn matches(self, v: &Verdict) -> bool {
        match self {
            Self::All => true,
            Self::NoErrors => matches!(v, Verdict::CompletedNoErrors),
            Self::Errors => matches!(v, Verdict::VerifiedErrors { .. }),
            Self::Problems => matches!(v, Verdict::ProblemsDetected { .. }),
            Self::Interrupted => matches!(v, Verdict::Interrupted { .. }),
            Self::CouldNotRun => matches!(v, Verdict::Failed { .. }),
            Self::Unsupported => matches!(v, Verdict::Unsupported { .. }),
        }
    }
}

/// The filters besides the text box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Filters {
    /// Verdict class.
    pub verdict: VerdictFilter,
    /// Test kind; `None` means all.
    pub kind: Option<TestKind>,
}

impl Filters {
    /// Whether `row` passes.
    #[must_use]
    pub fn accepts(&self, row: &ResultRow) -> bool {
        self.verdict.matches(&row.verdict) && self.kind.is_none_or(|k| row.kind == Some(k))
    }

    /// `true` when nothing is filtered.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The name a kind goes by in the table when the name carries none.
#[must_use]
pub fn kind_label(kind: TestKind) -> &'static str {
    match kind {
        TestKind::CpuBench => "CPU benchmark",
        TestKind::CpuStress => "CPU stress",
        TestKind::Ram => "RAM test",
        TestKind::GpuMooseBench => "Moose Bench",
        TestKind::GpuStress => "GPU stress",
        TestKind::GpuCompute => "GPU compute",
        TestKind::Vram => "VRAM test",
        TestKind::StorageRead => "Storage read",
        TestKind::StorageIo => "Storage I/O",
        TestKind::StorageWrite => "Storage write",
        other => other.name(),
    }
}

/// The canonical preset a text names, in any of the spellings in use: the short name written into test
/// names (`Quick check`), the engines' label (`Quick check (5 min)`) and the older `Quick check \u{b7} 5 min` and
/// `load/idle` forms.
#[must_use]
pub fn canonical_preset(text: &str) -> Option<&'static str> {
    let t = text.trim().replace("load/idle", "load / idle").replace(" \u{b7} ", " ");
    PRESETS
        .iter()
        .find(|p| {
            t == **p
                || t.strip_prefix(**p).is_some_and(|rest| {
                    let r = rest.trim();
                    (r.starts_with('(') && r.ends_with(')')) || r.chars().next().is_some_and(|c| c.is_ascii_digit())
                })
        })
        .copied()
}

/// Splits `CPU stress · Quick check` into the test and its preset. A name without a known preset keeps its
/// whole text as the test and has no preset.
#[must_use]
pub fn split_name(name: &str) -> (String, Option<&'static str>) {
    // the preset is what follows the last separator that leaves a known preset: `X \u{b7} Quick check \u{b7} 5 min`
    // splits at the first dot, `X \u{b7} Quick check` at the only one
    for (i, sep) in name.rmatch_indices(" \u{b7} ") {
        if let Some(preset) = canonical_preset(&name[i + sep.len()..]) {
            return (name[..i].trim().to_string(), Some(preset));
        }
    }
    (name.trim().to_string(), None)
}

/// A score as text: no more digits than the value deserves.
#[must_use]
pub fn score_text(s: &Score) -> String {
    let v = if !s.value.is_finite() {
        "\u{2014}".to_string()
    } else if s.value.abs() >= 1000.0 {
        format!("{:.0}", s.value)
    } else if s.value.abs() >= 10.0 {
        format!("{:.1}", s.value)
    } else {
        format!("{:.2}", s.value)
    };
    let name = sanitize_inline(&s.name, 40);
    let unit = sanitize_inline(&s.unit, 20);
    if unit.is_empty() { format!("{name} {v}") } else { format!("{name} {v} {unit}") }
}

/// The table text of a start time.
#[must_use]
pub fn date_text(ms: Option<i64>) -> String {
    ms.map_or_else(|| "\u{2014}".to_string(), format_utc_datetime)
}

/// The two picks of a comparison, newest pick last. A third pick drops the oldest; picking a picked row
/// unpicks it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Picks {
    keys: Vec<RunKey>,
}

impl Picks {
    /// Toggles `key`.
    pub fn toggle(&mut self, key: RunKey) {
        if let Some(i) = self.keys.iter().position(|k| *k == key) {
            self.keys.remove(i);
            return;
        }
        if self.keys.len() == 2 {
            self.keys.remove(0);
        }
        self.keys.push(key);
    }

    /// Exchanges baseline and candidate.
    pub fn swap(&mut self) {
        self.keys.reverse();
    }

    /// Unpicks everything.
    pub fn clear(&mut self) {
        self.keys.clear();
    }

    /// Every picked run, baseline first.
    #[must_use]
    pub fn keys(&self) -> &[RunKey] {
        &self.keys
    }

    /// The reference side.
    #[must_use]
    pub fn baseline(&self) -> Option<&RunKey> {
        (self.keys.len() == 2).then(|| &self.keys[0])
    }

    /// The side under question.
    #[must_use]
    pub fn candidate(&self) -> Option<&RunKey> {
        (self.keys.len() == 2).then(|| &self.keys[1])
    }

    /// Both sides, if two rows are picked.
    #[must_use]
    pub fn pair(&self) -> Option<(RunKey, RunKey)> {
        Some((self.baseline()?.clone(), self.candidate()?.clone()))
    }

    /// How many rows are picked.
    #[must_use]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// `true` when nothing is picked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The role of a run: with a single pick it is the baseline-to-be.
    #[must_use]
    pub fn role(&self, key: &RunKey) -> Role {
        match self.keys.iter().position(|k| k == key) {
            Some(0) => Role::Baseline,
            Some(_) => Role::Candidate,
            None => Role::None,
        }
    }

    /// Drops picks that are no longer among `rows` (after a reload).
    pub fn retain_in(&mut self, rows: &[ResultRow]) {
        self.keys.retain(|k| rows.iter().any(|r| r.key == *k));
    }
}

/// Orders rows by start time; rows without a time sort first (oldest).
#[must_use]
pub fn by_date(a: &ResultRow, b: &ResultRow) -> Ordering {
    a.started_ms.cmp(&b.started_ms)
}

/// Orders rows by verdict text.
#[must_use]
pub fn by_verdict(a: &ResultRow, b: &ResultRow) -> Ordering {
    verdict_text(&a.verdict).cmp(&verdict_text(&b.verdict))
}

/// Orders rows by first score value; rows without a score sort first.
#[must_use]
pub fn by_score(a: &ResultRow, b: &ResultRow) -> Ordering {
    a.score_value.partial_cmp(&b.score_value).unwrap_or(Ordering::Equal)
}

/// Orders rows by duration; rows without one sort first.
#[must_use]
pub fn by_duration(a: &ResultRow, b: &ResultRow) -> Ordering {
    a.duration_ms.cmp(&b.duration_ms)
}

/// The session text of a run that no recording holds.
pub const NOT_RECORDED: &str = "not recorded";

impl ResultRow {
    /// A row for a run finished in this window that no recording holds (the recorder was not running, or has
    /// not stored it): shown with the session `not recorded`, and it cannot be compared (there is nothing
    /// to read its graphs from).
    #[must_use]
    pub fn from_unrecorded(r: &hypsicare_core::TestResult) -> Self {
        let (test, preset) = split_name(&crate::widgets::sanitize_inline(&r.spec.name, 80));
        let first = r.scores.first();
        let started = r.started.wall_ms;
        Self {
            key: RunKey { session: SessionId::new(0, 0), run: r.run.clone() },
            started_ms: Some(started),
            date: date_text(Some(started)),
            test,
            kind: Some(r.spec.kind),
            preset: preset.unwrap_or("\u{2014}").to_string(),
            verdict: r.verdict.clone(),
            provisional: false,
            score: first.map(score_text),
            score_value: first.map(|s| s.value).filter(|v| v.is_finite()),
            score_hover: r.scores.iter().map(score_text).collect::<Vec<_>>().join("\n"),
            duration_ms: Some(u64::try_from(r.ended.wall_ms.saturating_sub(started)).unwrap_or(0)),
            duration_open: false,
            session: NOT_RECORDED.to_string(),
            tag: None,
            errors: match &r.verdict {
                Verdict::VerifiedErrors { count } | Verdict::ProblemsDetected { count } => *count,
                _ => 0,
            },
            role: Role::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u32) -> RunKey {
        RunKey { session: SessionId::new(1_000 + i64::from(n), n), run: TestRunId(format!("run-{n}")) }
    }

    fn row(n: u32, v: Verdict, kind: TestKind) -> ResultRow {
        ResultRow {
            key: key(n),
            started_ms: Some(i64::from(n)),
            date: date_text(Some(i64::from(n))),
            test: "CPU stress".into(),
            kind: Some(kind),
            preset: "Quick check".into(),
            verdict: v,
            provisional: false,
            score: None,
            score_value: None,
            score_hover: String::new(),
            duration_ms: Some(300_000),
            duration_open: false,
            session: format!("s{n}"),
            tag: None,
            errors: 0,
            role: Role::None,
        }
    }

    #[test]
    fn names_split_into_test_and_preset() {
        assert_eq!(split_name("CPU stress \u{b7} Quick check"), ("CPU stress".into(), Some("Quick check")));
        assert_eq!(
            split_name("RAM test \u{b7} Alternating load/idle"),
            ("RAM test".into(), Some("Alternating load / idle"))
        );
        // a middle dot that is not followed by a preset is part of the name
        assert_eq!(split_name("Moose Bench \u{b7} 4K high"), ("Moose Bench \u{b7} 4K high".into(), None));
        assert_eq!(split_name("  plain  "), ("plain".into(), None));
        assert_eq!(split_name(""), (String::new(), None));
        assert_eq!(split_name(" \u{b7} "), ("\u{b7}".into(), None));
    }

    #[test]
    fn every_spelling_of_a_preset_maps_to_the_same_name() {
        for (text, want) in [
            ("Quick check", "Quick check"),
            ("Quick check (5 min)", "Quick check"),
            ("Quick check \u{b7} 5 min", "Quick check"),
            ("Sustained (1 h)", "Sustained"),
            ("Sustained \u{b7} 1 h", "Sustained"),
            ("Alternating load / idle", "Alternating load / idle"),
            ("Alternating load/idle", "Alternating load / idle"),
            ("Custom", "Custom"),
        ] {
            assert_eq!(canonical_preset(text), Some(want), "{text}");
            assert_eq!(split_name(&format!("CPU stress \u{b7} {text}")).1, Some(want), "{text}");
        }
        assert_eq!(canonical_preset("Quick checkers"), None);
        assert_eq!(canonical_preset("Sustainedly (1 h)"), None);
        assert_eq!(canonical_preset(""), None);
    }

    #[test]
    fn hostile_names_never_panic() {
        for n in [
            "\u{b7}",
            " \u{b7} Custom",
            "x \u{b7} Custom \u{b7} Custom",
            "\0\u{1b}[31m \u{b7} Sustained",
            &"\u{b7}".repeat(500),
        ] {
            let _ = split_name(n);
        }
    }

    #[test]
    fn picks_keep_the_two_newest_and_toggle() {
        let mut p = Picks::default();
        assert!(p.pair().is_none());
        p.toggle(key(1));
        assert!(p.pair().is_none(), "one pick is not a comparison");
        assert_eq!(p.role(&key(1)), Role::Baseline);
        p.toggle(key(2));
        assert_eq!(p.pair(), Some((key(1), key(2))));
        assert_eq!(p.role(&key(2)), Role::Candidate);
        p.toggle(key(3));
        assert_eq!(p.pair(), Some((key(2), key(3))), "the oldest pick was dropped");
        assert_eq!(p.role(&key(1)), Role::None);
        p.toggle(key(3));
        assert_eq!(p.len(), 1);
        p.toggle(key(2));
        assert!(p.is_empty());
    }

    #[test]
    fn swap_exchanges_the_sides() {
        let mut p = Picks::default();
        p.toggle(key(1));
        p.toggle(key(2));
        p.swap();
        assert_eq!(p.pair(), Some((key(2), key(1))));
    }

    #[test]
    fn picks_survive_only_while_their_rows_exist() {
        let mut p = Picks::default();
        p.toggle(key(1));
        p.toggle(key(2));
        p.retain_in(&[row(2, Verdict::CompletedNoErrors, TestKind::Ram)]);
        assert_eq!(p.len(), 1);
        assert_eq!(p.role(&key(2)), Role::Baseline);
    }

    #[test]
    fn filters_combine() {
        let ok = row(1, Verdict::CompletedNoErrors, TestKind::CpuStress);
        let bad = row(2, Verdict::VerifiedErrors { count: 3 }, TestKind::Ram);
        let f = Filters { verdict: VerdictFilter::Errors, kind: None };
        assert!(!f.accepts(&ok) && f.accepts(&bad));
        let f = Filters { verdict: VerdictFilter::All, kind: Some(TestKind::CpuStress) };
        assert!(f.accepts(&ok) && !f.accepts(&bad));
        let f = Filters { verdict: VerdictFilter::NoErrors, kind: Some(TestKind::Ram) };
        assert!(!f.accepts(&ok) && !f.accepts(&bad));
        assert!(Filters::default().is_default() && Filters::default().accepts(&ok));
    }

    #[test]
    fn every_verdict_belongs_to_exactly_one_class() {
        let all = [
            Verdict::CompletedNoErrors,
            Verdict::VerifiedErrors { count: 1 },
            Verdict::ProblemsDetected { count: 1 },
            Verdict::Interrupted { reason: "x".into() },
            Verdict::Failed { reason: "x".into() },
            Verdict::Unsupported { reason: "x".into() },
        ];
        for v in &all {
            let n = VerdictFilter::ALL.iter().filter(|c| **c != VerdictFilter::All && c.matches(v)).count();
            assert_eq!(n, 1, "{v:?}");
        }
    }

    #[test]
    fn scores_are_written_with_sensible_digits_and_never_invent_numbers() {
        let s = |value: f64| Score { name: "Multi".into(), value, unit: "pts".into(), higher_is_better: true };
        assert_eq!(score_text(&s(18450.4)), "Multi 18450 pts");
        assert_eq!(score_text(&s(42.46)), "Multi 42.5 pts");
        assert_eq!(score_text(&s(4.5678)), "Multi 4.57 pts");
        assert_eq!(score_text(&s(f64::NAN)), "Multi \u{2014} pts");
        let no_unit = Score { name: "n".into(), value: 1.0, unit: String::new(), higher_is_better: false };
        assert_eq!(score_text(&no_unit), "n 1.00");
    }

    #[test]
    fn durations_say_when_they_are_lower_bounds() {
        let mut r = row(1, Verdict::CompletedNoErrors, TestKind::Ram);
        assert_eq!(r.duration_text(), "5 min 0 s");
        r.duration_open = true;
        assert_eq!(r.duration_text(), "\u{2265} 5 min 0 s");
        r.duration_ms = None;
        assert_eq!(r.duration_text(), "\u{2014}");
    }

    #[test]
    fn the_search_text_covers_what_the_row_shows() {
        let mut r = row(7, Verdict::VerifiedErrors { count: 4 }, TestKind::CpuStress);
        r.tag = Some("baseline: stock".into());
        let s = r.search_text();
        for needle in ["CPU stress", "Quick check", "Errors verified", "s7", "baseline: stock"] {
            assert!(s.contains(needle), "{needle} not in {s}");
        }
    }

    #[test]
    fn sorting_helpers_put_missing_values_first() {
        let mut a = row(1, Verdict::CompletedNoErrors, TestKind::Ram);
        let mut b = row(2, Verdict::CompletedNoErrors, TestKind::Ram);
        a.score_value = None;
        b.score_value = Some(1.0);
        assert_eq!(by_score(&a, &b), Ordering::Less);
        a.duration_ms = None;
        assert_eq!(by_duration(&a, &b), Ordering::Less);
        assert_eq!(by_date(&a, &b), Ordering::Less);
    }
}
