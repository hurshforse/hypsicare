//! Markdown for analysis results: findings, incident reports, previous-run reports and test results.
//!
//! The same functions render a section of an export and the single-item snippets the GUI copies to the
//! clipboard, so the wording is identical everywhere.

use crate::fmt::{
    NA, confidence_label, counted, duration_ms, format_number, iso, novelty_label, severity_label, unavailable_label,
    uptime,
};
use crate::md::{heading, table};
use crate::parts::part_link;
use crate::scrub::Scrub;
use hypsicare_analyze::incident::{IncidentReport, ShiftBasis};
use hypsicare_analyze::previous_run::{
    AlignedEvent, EndingClass, LogsUnavailable, PreviousBootLogs, PreviousRunReport, RecordingEnd,
};
use hypsicare_analyze::query::{GapItem, ServiceChangeItem, TestEntry, TestState};
use hypsicare_core::{
    Confidence, Coverage, EventOrigin, Finding, Reading, Score, TestMismatch, TestProgress, TestResult, TestSpec,
    Timestamp, Verdict,
};
use std::collections::BTreeMap;

/// Where an event of the export can be found.
#[derive(Debug, Clone)]
pub(crate) struct EvRef {
    /// Row reference such as `S1-E000012`.
    pub(crate) id: String,
    /// Part path.
    pub(crate) path: String,
    /// Part title (the anchor is its slug).
    pub(crate) title: String,
}

/// Cross-reference tables for evidence links. Empty for clipboard snippets.
#[derive(Debug, Default)]
pub(crate) struct Links {
    /// Events by `(origin kind, origin locator)`.
    pub(crate) events: BTreeMap<(String, String), EvRef>,
    /// The first part that holds the session's test results.
    pub(crate) tests: Option<(String, String)>,
    /// The part that holds a given test run (by run id), when test results span several parts.
    pub(crate) test_runs: BTreeMap<String, (String, String)>,
    /// The part that holds the session's metric series.
    pub(crate) metrics: Option<(String, String)>,
}

fn at(ts: &Timestamp) -> String {
    format!("{} ({})", iso(ts.wall_ms), uptime(ts))
}

impl Links {
    /// The part with the results of `run`: its own part, else the first test part.
    fn test_target(&self, run: &str) -> Option<&(String, String)> {
        self.test_runs.get(run).or(self.tests.as_ref())
    }
}

fn evidence_event(s: &Scrub<'_>, links: &Links, o: &EventOrigin) -> String {
    if o.kind == "test"
        && let Some((path, title)) = links.test_target(&o.locator)
    {
        return format!("test run {} \u{2014} {}", s.code(&o.locator), part_link("test results", path, title));
    }
    let loc = s.code(&format!("{}: {}", o.kind, o.locator));
    match links.events.get(&(o.kind.clone(), o.locator.clone())) {
        Some(r) => format!("{} {loc}", part_link(&r.id, &r.path, &r.title)),
        None => format!("{loc} (not an event row of this export)"),
    }
}

/// One finding as a bullet with nested details.
pub(crate) fn finding(s: &Scrub<'_>, links: &Links, f: &Finding, out: &mut String) {
    out.push_str(&format!(
        "- **{}** \u{2014} {} \u{b7} severity {} \u{b7} {} \u{b7} id {}\n",
        s.plain(&f.title),
        confidence_label(f.confidence),
        severity_label(f.severity),
        novelty_label(f.novelty),
        s.code(&f.id)
    ));
    out.push_str(&format!("  - Summary: {}\n", s.plain(&f.summary)));
    if f.evidence.is_empty() {
        out.push_str("  - Evidence: none recorded\n");
    }
    for e in &f.evidence {
        out.push_str(&format!("  - Evidence: {}\n", s.plain(&e.description)));
        for o in &e.events {
            out.push_str(&format!("    - {}\n", evidence_event(s, links, o)));
        }
        for (m, r) in &e.metrics {
            let target = match &links.metrics {
                Some((p, t)) => format!(" \u{2014} {}", part_link("series", p, t)),
                None => String::new(),
            };
            out.push_str(&format!(
                "    - metric {} from {} to {}{target}\n",
                s.code(m.as_str()),
                iso(r.start_ms),
                iso(r.end_ms)
            ));
        }
        if let Some(t) = &e.test {
            let target = match links.test_target(t.as_str()) {
                Some((p, ti)) => format!(" \u{2014} {}", part_link("test results", p, ti)),
                None => String::new(),
            };
            out.push_str(&format!("    - test run {}{target}\n", s.code(t.as_str())));
        }
    }
    for m in &f.missing {
        out.push_str(&format!("  - Missing: {}\n", s.plain(m)));
    }
    for n in &f.next_tests {
        out.push_str(&format!("  - Next test: {}\n", s.plain(n)));
    }
}

/// Narrow columns (identifiers, locations, units) are cut at this many characters.
pub(crate) const NARROW: usize = 300;
/// Columns that carry a before/after value.
pub(crate) const VALUE_COL: usize = 500;

/// Header of an inventory-change table.
pub(crate) const CHANGE_COLS: [&str; 5] = ["Path", "Kind", "Before", "After", "Class"];

/// Rows of an inventory-change table. Paths and values are redacted with the field names on the path as
/// context (`Scrub::change_path`, `Scrub::change_value`), because the diff keys drives by model and serial
/// number and reports values such as `net.wifi.password` as plain text.
pub(crate) fn change_rows(s: &Scrub<'_>, changes: &[hypsicare_analyze::inventory::Change]) -> Vec<Vec<String>> {
    changes
        .iter()
        .map(|c| {
            let value = |v: &Option<String>| {
                v.as_deref().map_or_else(|| NA.to_string(), |v| s.cell_n(&s.change_value(&c.path, v), VALUE_COL))
            };
            vec![
                s.cell_n(&s.change_path(&c.path), NARROW),
                format!("{:?}", c.kind),
                value(&c.old),
                value(&c.new),
                if c.notable { format!("notable ({:?})", c.class) } else { format!("{:?}", c.class) },
            ]
        })
        .collect()
}

/// Rows of a service-change table.
pub(crate) fn service_rows(s: &Scrub<'_>, items: &[ServiceChangeItem]) -> Vec<Vec<String>> {
    items
        .iter()
        .map(|i| {
            vec![
                iso(i.at.wall_ms),
                uptime(&i.at),
                s.cell_n(&i.unit, NARROW),
                s.cell_n(&i.from, NARROW),
                s.cell_n(&i.to, NARROW),
                s.cell_n(&i.provenance.store_pos.clone().unwrap_or_default(), NARROW),
            ]
        })
        .collect()
}

/// Header of a service-change table.
pub(crate) const SERVICE_COLS: [&str; 6] = ["Time (UTC)", "Boot time", "Unit", "From", "To", "Store position"];

/// Rows of a gap table.
pub(crate) fn gap_rows(s: &Scrub<'_>, gaps: &[GapItem]) -> Vec<Vec<String>> {
    gaps.iter()
        .map(|g| {
            let up = g.provenance.at.map_or_else(|| "n/a".to_string(), |t| uptime(&t));
            vec![
                iso(g.from_ms),
                up,
                iso(g.to_ms),
                duration_ms(g.duration_ms),
                s.plain(&g.reason),
                s.cell_n(&g.provenance.store_pos.clone().unwrap_or_default(), NARROW),
            ]
        })
        .collect()
}

/// Header of a gap table.
pub(crate) const GAP_COLS: [&str; 6] = ["From (UTC)", "Boot time", "To (UTC)", "Length", "Reason", "Store position"];

/// The incident report: the four questions, then the overall reading. Headings start at `h`.
/// Returns the Markdown and the number of findings rendered.
pub(crate) fn incident(s: &Scrub<'_>, links: &Links, r: &IncidentReport, h: usize) -> (String, u64) {
    let mut o = String::new();
    let a = &r.assessment;
    o.push_str(&format!(
        "- Reading: **{:?}** \u{2014} {}\n- Findings: {} verified, {} suspected, {} uncertain\n",
        a.state,
        s.plain(&a.headline),
        a.verified,
        a.suspected,
        a.uncertain
    ));
    o.push_str(&format!(
        "- Analysed window: {} to {}; baseline: {} to {}; incident point: {}\n\n",
        iso(r.windows.incident.start_ms),
        iso(r.windows.incident.end_ms),
        iso(r.windows.baseline.start_ms),
        iso(r.windows.baseline.end_ms),
        r.windows.incident_point_ms.map_or_else(|| "none (no failure time is known)".to_string(), iso)
    ));

    o.push_str(&heading(h, "Question 1: what changed before the failure?"));
    let w = &r.what_changed;
    let mut any = false;
    if let Some(inv) = &w.inventory {
        any = true;
        o.push_str(&format!(
            "Inventory: {} ({} in total, at most {} listed).\n\n",
            s.plain(&inv.compared),
            counted(inv.notable, "notable change", "notable changes"),
            inv.changes.len()
        ));
        if !inv.changes.is_empty() {
            o.push_str(&table(&CHANGE_COLS, &change_rows(s, &inv.changes)));
        }
    }
    if !w.services.is_empty() {
        any = true;
        o.push_str("Service changes in the window:\n\n");
        o.push_str(&table(&SERVICE_COLS, &service_rows(s, &w.services)));
    }
    if !w.metric_shifts.is_empty() {
        any = true;
        o.push_str(
            "Metric level shifts (a different level is context, not proof of a fault; clock frequencies are never \
             treated as evidence):\n\n",
        );
        let rows: Vec<Vec<String>> = w
            .metric_shifts
            .iter()
            .map(|m| {
                vec![
                    s.cell_n(m.metric.as_str(), NARROW),
                    match m.basis {
                        ShiftBasis::BaselineWindow => "baseline window".to_string(),
                        ShiftBasis::EarlierBoots { boots } => counted(boots, "earlier boot", "earlier boots"),
                    },
                    format_number(m.baseline_median),
                    format_number(m.window_median),
                    format_number(m.delta),
                    format_number(m.z),
                    m.note.as_deref().map_or_else(|| NA.to_string(), |n| s.plain(n)),
                ]
            })
            .collect();
        o.push_str(&table(
            &["Metric", "Compared with", "Baseline median", "Window median", "Delta", "z", "Note"],
            &rows,
        ));
    }
    if !w.annotations.is_empty() {
        any = true;
        o.push_str("Notes made in the window:\n\n");
        for hit in &w.annotations {
            o.push_str(&format!("- {} {}\n", at(&hit.event.ts), s.plain(&hit.event.message)));
        }
        o.push('\n');
    }
    if !any {
        o.push_str("No inventory, service or metric change was found in the analysed window.\n\n");
    }

    o.push_str(&heading(h, "Question 2: which measurements and events support it?"));
    if r.findings.is_empty() {
        o.push_str("No finding. Nothing in the recording points to a cause.\n\n");
    } else {
        for f in &r.findings {
            finding(s, links, f, &mut o);
        }
        o.push('\n');
    }
    if !r.hypotheses.is_empty() {
        o.push_str("Candidate explanations, strongest first:\n\n");
        for hy in &r.hypotheses {
            o.push_str(&format!("- **{}** \u{2014} {}\n", s.plain(&hy.title), confidence_label(hy.confidence)));
            for id in &hy.supported_by {
                o.push_str(&format!("  - supported by finding {}\n", s.code(id)));
            }
            for ag in &hy.against {
                o.push_str(&format!("  - against: {}\n", s.plain(ag)));
            }
        }
        o.push('\n');
    }

    o.push_str(&heading(h, "Question 3: what is missing or inconclusive?"));
    if r.missing.is_empty() {
        o.push_str("Nothing was reported missing.\n\n");
    } else {
        for m in &r.missing {
            o.push_str(&format!("- {}\n", s.plain(m)));
        }
        o.push('\n');
    }
    if !r.excluded.is_empty() {
        o.push_str("Looked at and deliberately not used as evidence:\n\n");
        for m in &r.excluded {
            o.push_str(&format!("- {}\n", s.plain(m)));
        }
        o.push('\n');
    }
    for c in &r.caveats {
        o.push_str(&format!("- Caveat: {}\n", s.plain(c)));
    }
    if !r.caveats.is_empty() {
        o.push('\n');
    }

    o.push_str(&heading(h, "Question 4: which targeted test narrows it down?"));
    if r.suggested_tests.is_empty() && r.offline_guidance.is_empty() {
        o.push_str("No targeted test is suggested.\n\n");
    }
    for t in &r.suggested_tests {
        o.push_str(&format!(
            "- {} \u{2014} {:?}{}: {}\n",
            s.code(&t.id),
            t.kind,
            if t.needs_user_approval { " (needs your approval before it runs)" } else { "" },
            s.plain(&t.rationale)
        ));
        for f in &t.for_findings {
            o.push_str(&format!("  - follows up finding {}\n", s.code(f)));
        }
    }
    for g in &r.offline_guidance {
        o.push_str(&format!(
            "- Outside this application: **{}** \u{2014} {}\n",
            s.plain(&g.title),
            s.plain(&g.rationale)
        ));
        for (i, step) in g.steps.iter().enumerate() {
            o.push_str(&format!("  {}. {}\n", i + 1, s.plain(step)));
        }
    }
    o.push('\n');
    (o, r.findings.len() as u64)
}

fn aligned_rows(s: &Scrub<'_>, evs: &[AlignedEvent], cap: usize) -> (Vec<Vec<String>>, usize) {
    let rows = evs
        .iter()
        .take(cap)
        .map(|a| {
            vec![
                duration_ms(a.offset_ms),
                iso(a.event.ts.wall_ms),
                uptime(&a.event.ts),
                severity_label(a.event.severity).to_string(),
                format!("{:?}", a.event.source),
                s.cell_n(&format!("{}: {}", a.event.origin.kind, a.event.origin.locator), NARROW),
                s.cell(&a.event.message),
            ]
        })
        .collect();
    (rows, evs.len().saturating_sub(cap))
}

const ALIGNED_COLS: [&str; 7] =
    ["Offset from last sample", "Time (UTC)", "Boot time", "Severity", "Source", "Origin", "Message"];
const MAX_ALIGNED_ROWS: usize = 200;

/// The previous-run report. Headings start at `h`.
pub(crate) fn previous_run(s: &Scrub<'_>, links: &Links, r: &PreviousRunReport, h: usize) -> String {
    let mut o = String::new();
    o.push_str(&heading(h, "How the recording ended"));
    let class = match &r.ending.class {
        EndingClass::EvidenceOfCrash { kinds } if r.ending.confidence == Confidence::Verified => {
            format!("evidence of a crash ({kinds:?})")
        }
        EndingClass::EvidenceOfCrash { kinds } => format!("possible crash, not established ({kinds:?})"),
        EndingClass::CleanShutdownSeen => "an orderly shutdown was seen".to_string(),
        EndingClass::PowerLossOrHardResetSuspected => "power loss or hard reset suspected".to_string(),
        EndingClass::RecorderStoppedOnly => "only the recorder stopped".to_string(),
        EndingClass::Unknown => "not decided by the evidence".to_string(),
    };
    let rec_end = match r.recording_end {
        RecordingEnd::CleanStop => "a clean stop was recorded",
        RecordingEnd::Signal => "ended by a signal (recorded)",
        RecordingEnd::Shutdown => "ended by system shutdown (recorded)",
        RecordingEnd::OtherReason => "ended with a reason this build does not know",
        RecordingEnd::NoEndRecord => "no end record (alone this does not show that Linux crashed)",
    };
    o.push_str(&format!(
        "- Classification: **{}** \u{2014} {}\n- Summary: {}\n- Recording end: {rec_end}\n",
        class,
        confidence_label(r.ending.confidence),
        s.plain(&r.ending.summary)
    ));
    for reason in &r.ending.reasons {
        o.push_str(&format!("  - reason: {}\n", s.plain(reason)));
    }
    for e in &r.ending.evidence {
        let origin = e.origin.as_ref().map_or_else(String::new, |o| format!(" {}", evidence_event(s, links, o)));
        let when = e.at_ms.map_or_else(String::new, |t| format!(" at {}", iso(t)));
        o.push_str(&format!("  - evidence ({}): {}{when}{origin}\n", s.plain(&e.from), s.plain(&e.description)));
    }
    for m in &r.ending.missing {
        o.push_str(&format!("  - missing: {}\n", s.plain(m)));
    }
    o.push('\n');

    o.push_str(&heading(h, "What the recording shows"));
    o.push_str(&format!(
        "- Boot: {}\n- Boot range: {} to {}\n- Last saved sample: {}\n- Last saved record: {}\n- Final window analysed: {} to {}\n",
        r.boot_id.as_ref().map_or_else(|| "unknown".to_string(), |b| s.code(b.as_str())),
        iso(r.boot_range.start_ms),
        iso(r.boot_range.end_ms),
        r.last_sample.as_ref().map_or_else(|| "none (no metric sample was ever saved)".to_string(), at),
        r.last_record.as_ref().map_or_else(|| "none".to_string(), at),
        iso(r.final_window.start_ms),
        iso(r.final_window.end_ms),
    ));
    match &r.next_boot {
        Some(n) => o.push_str(&format!(
            "- Next boot first seen: {} ({:?}){}\n",
            iso(n.first_seen_ms),
            n.source,
            n.boot_id.as_ref().map_or_else(String::new, |b| format!(", boot {}", s.code(b.as_str())))
        )),
        None => o.push_str("- Next boot: no evidence of a later boot in the visible data\n"),
    }
    if let Some(g) = r.gap_ms {
        o.push_str(&format!("- Time from the last saved sample to the next boot: {}\n", duration_ms(g)));
    }
    o.push('\n');

    o.push_str(&heading(h, "Missing samples"));
    let m = &r.missing_samples;
    o.push_str(&format!(
        "- Expected sampling interval: {}\n- Silent tail before the last record: {}\n- Torn tail bytes: {}; bytes after the last checkpoint (not synced to disk): {}; damaged frames skipped: {}\n",
        m.expected_interval_ms.map_or_else(|| "unknown".to_string(), |v| duration_ms(i64::try_from(v).unwrap_or(i64::MAX))),
        m.silent_tail_ms.map_or_else(|| "unknown".to_string(), duration_ms),
        m.torn_tail_bytes,
        m.unsynced_tail_bytes,
        m.skipped_frames
    ));
    if !m.gaps.is_empty() {
        o.push_str("\nRecorded gaps in the final window:\n\n");
        o.push_str(&table(&GAP_COLS, &gap_rows(s, &m.gaps)));
    }
    if !m.unavailable_metrics.is_empty() {
        o.push_str("\nMetrics with unavailable samples in the final window:\n\n");
        let rows: Vec<Vec<String>> = m
            .unavailable_metrics
            .iter()
            .map(|u| {
                let reasons = u
                    .reasons
                    .iter()
                    .map(|(k, n)| format!("{} \u{d7}{n}", unavailable_label(*k)))
                    .collect::<Vec<_>>()
                    .join(", ");
                vec![
                    s.cell_n(u.metric.as_str(), NARROW),
                    reasons,
                    if u.never_had_a_value {
                        "never had a value in the window".to_string()
                    } else {
                        "had values".to_string()
                    },
                ]
            })
            .collect();
        o.push_str(&table(&["Metric", "Reasons (samples)", "State"], &rows));
    }
    o.push('\n');

    if !r.unfinished_tests.is_empty() {
        o.push_str(&heading(h, "Tests that were running"));
        for t in &r.unfinished_tests {
            o.push_str(&format!(
                "- {} {} \u{2014} {}\n",
                s.code(t.run.as_str()),
                t.name.as_deref().map_or_else(String::new, |n| s.plain(n)),
                s.plain(&verdict_line(t))
            ));
        }
        o.push('\n');
    }

    o.push_str(&heading(h, "Events recorded in the final window"));
    if r.recorded_events.is_empty() {
        o.push_str("The recording holds no event in the final window.\n\n");
    } else {
        let (rows, more) = aligned_rows(s, &r.recorded_events, MAX_ALIGNED_ROWS);
        o.push_str(&table(&ALIGNED_COLS, &rows));
        if more > 0 {
            let left = counted(more, "more event is", "more events are");
            o.push_str(&format!("{left} not shown here; see the events files.\n\n"));
        }
    }

    o.push_str(&heading(h, "System journal of the previous boot"));
    match &r.previous_boot_logs {
        PreviousBootLogs::Available { boot_id, events, truncated, dropped_other_boot, malformed, notes } => {
            o.push_str(&format!(
                "Boot {}: {}{}; {} of other boots dropped, {malformed} malformed.\n\n",
                s.code(boot_id.as_str()),
                counted(events.len(), "event", "events"),
                if *truncated { " (more existed and were not read)" } else { "" },
                counted(*dropped_other_boot, "entry", "entries")
            ));
            for n in notes {
                o.push_str(&format!("- {}\n", s.plain(n)));
            }
            let (rows, more) = aligned_rows(s, events, MAX_ALIGNED_ROWS);
            if !rows.is_empty() {
                o.push_str(&table(&ALIGNED_COLS, &rows));
            }
            if more > 0 {
                let left = counted(more, "more journal event is", "more journal events are");
                o.push_str(&format!("{left} not shown.\n\n"));
            }
        }
        PreviousBootLogs::Unavailable { reason, detail } => {
            let why = match reason {
                LogsUnavailable::NotQueried => "the system journal was not queried for this export",
                LogsUnavailable::JournalAbsent => "the journal is absent",
                LogsUnavailable::PermissionDenied => "the journal exists but may not be read by this user",
                LogsUnavailable::BootNotRetained => "the journal no longer retains that boot",
                LogsUnavailable::Error => "reading the journal failed",
            };
            o.push_str(&format!(
                "Logs of the previous boot are not available: {why}.{}\n\n",
                if detail.is_empty() { String::new() } else { format!(" Detail: {}", s.plain(detail)) }
            ));
        }
    }

    o.push_str(&heading(h, "Limits of this report"));
    for c in r.caveats.iter().chain(&r.missing) {
        o.push_str(&format!("- {}\n", s.plain(c)));
    }
    o.push('\n');
    o
}

/// The verdict wording for a recorded test: the shared headline plus the reason where there is one.
/// A run that may still be running is never shown as having a final result.
pub(crate) fn verdict_line(t: &TestEntry) -> String {
    if t.state == TestState::Running {
        return "Running \u{2014} not a final result".to_string();
    }
    verdict_text(&t.verdict, &t.headline)
}

fn verdict_text(v: &Verdict, headline: &str) -> String {
    match v {
        Verdict::Interrupted { reason } | Verdict::Failed { reason } | Verdict::Unsupported { reason }
            if !reason.is_empty() =>
        {
            format!("{headline} \u{2014} {reason}")
        }
        _ => headline.to_string(),
    }
}

/// Everything the test renderer needs, whether it comes from a stored entry or a live result.
pub(crate) struct TestView<'a> {
    pub(crate) run: &'a str,
    pub(crate) tag: String,
    pub(crate) kind: Option<String>,
    pub(crate) name: Option<&'a str>,
    pub(crate) spec: Option<&'a TestSpec>,
    pub(crate) started: Option<Timestamp>,
    pub(crate) ended: Option<Timestamp>,
    pub(crate) state: &'static str,
    pub(crate) verdict: String,
    pub(crate) errors: Option<u64>,
    pub(crate) has_errors: bool,
    pub(crate) mismatches: &'a [TestMismatch],
    pub(crate) first_error_ms: Option<u64>,
    pub(crate) scores: &'a [Score],
    pub(crate) coverage: Option<&'a Coverage>,
    pub(crate) notes: &'a [String],
    pub(crate) findings: &'a [Finding],
    pub(crate) last_progress: Option<&'a TestProgress>,
}

impl<'a> TestView<'a> {
    pub(crate) fn from_entry(e: &'a TestEntry, tag: String) -> Self {
        Self {
            run: e.run.as_str(),
            tag,
            kind: e.kind.map(|k| format!("{k:?}")),
            name: e.name.as_deref(),
            spec: e.spec.as_ref(),
            started: e.started,
            ended: e.ended,
            state: match e.state {
                TestState::Finished => "finished",
                TestState::Running => "possibly still running",
                TestState::Unfinished => "unfinished (the recording ended while it ran)",
            },
            verdict: verdict_line(e),
            errors: Some(e.error_count),
            has_errors: e.error_count > 0 || e.verdict.found_anything(),
            mismatches: &e.mismatches,
            first_error_ms: e.time_to_first_error_ms,
            scores: &e.scores,
            coverage: e.coverage.as_ref(),
            notes: &e.notes,
            findings: &e.findings,
            last_progress: e.last_progress.as_ref(),
        }
    }

    pub(crate) fn from_result(r: &'a TestResult, tag: String) -> Self {
        Self {
            run: r.run.as_str(),
            tag,
            kind: Some(format!("{:?}", r.spec.kind)),
            name: Some(&r.spec.name),
            spec: Some(&r.spec),
            started: Some(r.started),
            ended: Some(r.ended),
            state: "finished",
            verdict: verdict_text(&r.verdict, &r.verdict.headline()),
            errors: match r.verdict {
                Verdict::VerifiedErrors { count } => Some(count),
                Verdict::CompletedNoErrors => Some(0),
                _ => Some(r.mismatches.len() as u64),
            },
            has_errors: r.verdict.found_anything(),
            mismatches: &r.mismatches,
            first_error_ms: r.time_to_first_error.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            scores: &r.scores,
            coverage: r.coverage.as_ref(),
            notes: &r.notes,
            findings: &r.findings,
            last_progress: None,
        }
    }
}

const MAX_MISMATCH_ROWS: usize = 50;

fn spec_lines(s: &Scrub<'_>, spec: &TestSpec, o: &mut String) {
    o.push_str(&format!(
        "- Planned: duration limit {}; workers {}; memory {}; disk {}; intensity {}\n",
        spec.duration_limit
            .map_or_else(|| "none".to_string(), |d| duration_ms(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))),
        spec.budget.workers.map_or_else(|| "default".to_string(), |w| w.to_string()),
        spec.budget.memory_bytes.map_or_else(|| "default".to_string(), crate::fmt::bytes),
        spec.budget.disk_bytes.map_or_else(|| "default".to_string(), crate::fmt::bytes),
        format_number(f64::from(spec.budget.clamped_intensity())),
    ));
    o.push_str(&format!(
        "- Stop conditions: first error {}; max errors {}; max temperature {}; max duration {}\n",
        if spec.stop.on_first_error { "stops" } else { "does not stop" },
        spec.stop.max_errors.map_or_else(|| "none".to_string(), |v| v.to_string()),
        spec.stop.max_temp_c.map_or_else(|| "none".to_string(), |v| format!("{} \u{b0}C", format_number(v))),
        spec.stop
            .max_duration
            .map_or_else(|| "none".to_string(), |d| duration_ms(i64::try_from(d.as_millis()).unwrap_or(i64::MAX))),
    ));
    let params = s.json(&spec.params);
    let compact = serde_json::to_string_pretty(&params).unwrap_or_default();
    if compact != "{}" && compact != "null" && !compact.is_empty() {
        o.push_str("- Parameters:\n\n");
        o.push_str(&s.block(&compact, "json"));
        o.push('\n');
    }
}

/// One test run, with a `####`-level (or `h`-level) heading made of crate-controlled text.
/// Returns the number of findings rendered.
pub(crate) fn test(s: &Scrub<'_>, links: &Links, t: &TestView<'_>, h: usize, out: &mut String) -> u64 {
    out.push_str(&heading(h, &format!("Test {}", t.tag)));
    out.push_str(&format!(
        "- Run: {} \u{b7} kind {} \u{b7} name {}\n- State: {}\n- Result: **{}**\n",
        s.code(t.run),
        t.kind.as_deref().map_or_else(|| "unknown (the start record is missing)".to_string(), |k| format!("`{k}`")),
        t.name.map_or_else(|| NA.to_string(), |n| s.plain(n)),
        t.state,
        s.plain(&t.verdict),
    ));
    out.push_str(&format!(
        "- Started: {}\n- Ended: {}\n",
        t.started.as_ref().map_or_else(|| "not recorded".to_string(), at),
        t.ended.as_ref().map_or_else(|| "not recorded (no result was written)".to_string(), at),
    ));
    if let (Some(a), Some(b)) = (t.started, t.ended) {
        out.push_str(&format!("- Duration: {}\n", duration_ms(b.wall_ms.saturating_sub(a.wall_ms))));
    }
    match (t.first_error_ms, t.has_errors) {
        (Some(ms), _) => {
            out.push_str(&format!("- Time to first error: {}\n", duration_ms(i64::try_from(ms).unwrap_or(i64::MAX))));
        }
        (None, true) => out.push_str("- Time to first error: not recorded\n"),
        (None, false) => out.push_str("- Time to first error: none (no error was recorded)\n"),
    }
    match t.errors {
        Some(n) => out.push_str(&format!(
            "- Errors recorded: {n} ({} kept; the stored list is capped)\n",
            counted(t.mismatches.len(), "mismatch detail", "mismatch details")
        )),
        None => out.push_str("- Errors recorded: unknown\n"),
    }
    match t.coverage {
        Some(c) => {
            let frac = c.fraction().map_or_else(|| "n/a".to_string(), |f| format!("{} %", format_number(f * 100.0)));
            let inacc = match &c.inaccessible_bytes {
                Reading::Value(v) => crate::fmt::bytes(*v),
                Reading::Unavailable(m) => format!("not known ({})", unavailable_label(m.kind)),
            };
            out.push_str(&format!(
                "- Coverage: {} of {} requested ({frac}); inaccessible while Linux is running: {inacc}; {}\n",
                crate::fmt::bytes(c.covered_bytes),
                crate::fmt::bytes(c.requested_bytes),
                s.plain(&c.note)
            ));
        }
        None => out.push_str("- Coverage: not applicable or not recorded\n"),
    }
    if let Some(p) = t.last_progress {
        out.push_str(&format!(
            "- Last progress report: {} \u{b7} phase {} \u{b7} {} \u{b7} {}\n",
            at(&p.ts),
            s.plain(&p.phase),
            p.fraction.map_or_else(
                || "fraction unknown".to_string(),
                |f| format!("{} %", format_number(f64::from(f) * 100.0))
            ),
            counted(p.errors, "error", "errors")
        ));
    }
    if let Some(spec) = t.spec {
        spec_lines(s, spec, out);
    }
    out.push('\n');
    if !t.scores.is_empty() {
        let rows: Vec<Vec<String>> = t
            .scores
            .iter()
            .map(|sc| {
                vec![
                    s.cell_n(&sc.name, NARROW),
                    format_number(sc.value),
                    s.cell_n(&sc.unit, NARROW),
                    if sc.higher_is_better { "higher is better".into() } else { "lower is better".into() },
                ]
            })
            .collect();
        out.push_str(&table(&["Score", "Value", "Unit", "Direction"], &rows));
    }
    for n in t.notes {
        out.push_str(&format!("- Note: {}\n", s.plain(n)));
    }
    if !t.notes.is_empty() {
        out.push('\n');
    }
    if !t.mismatches.is_empty() {
        out.push_str("Mismatches against the known answer:\n\n");
        let rows: Vec<Vec<String>> = t
            .mismatches
            .iter()
            .take(MAX_MISMATCH_ROWS)
            .map(|m| {
                vec![
                    iso(m.ts.wall_ms),
                    uptime(&m.ts),
                    m.worker.to_string(),
                    s.cell_n(&m.location, NARROW),
                    s.cell_n(&m.expected, NARROW),
                    s.cell_n(&m.actual, NARROW),
                    s.cell_n(&m.detail, NARROW),
                ]
            })
            .collect();
        out.push_str(&table(&["Time (UTC)", "Boot time", "Worker", "Location", "Expected", "Actual", "Detail"], &rows));
        if t.mismatches.len() > MAX_MISMATCH_ROWS {
            let left =
                counted(t.mismatches.len() - MAX_MISMATCH_ROWS, "more mismatch detail is", "more mismatch details are");
            out.push_str(&format!("{left} not shown.\n\n"));
        }
    }
    if !t.findings.is_empty() {
        out.push_str("Findings of this test:\n\n");
        for f in t.findings {
            finding(s, links, f, out);
        }
        out.push('\n');
    }
    t.findings.len() as u64
}
