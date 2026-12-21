//! Scope, layout, preview/export agreement, determinism, missing data and consistency with the query layer.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;

use common::*;
use hypsicare_analyze::{Query, Scope, query::EventRequest};
use hypsicare_core::{
    CancelToken, EndReason, EventFilter, EventOrigin, EventSource, MetricId, SessionId, Severity, TestKind, TimeRange,
    Unavailable, Unit, Verdict,
};
use hypsicare_report::{
    ExportOptions, ExportRequest, ExportScope, Layout, LayoutUsed, MissingKind, Selection, export, preview, text,
};
use std::collections::BTreeSet;
use std::path::Path;

fn run_export(e: &Env, req: &ExportRequest, name: &str) -> (hypsicare_report::ExportResult, std::path::PathBuf) {
    let dest = e.tmp.path().join(name);
    let r = export(&e.store, req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    (r, dest)
}

fn tree_text(dir: &Path) -> String {
    read_tree(dir).into_iter().filter(|(p, _)| !p.starts_with('.')).map(|(_, t)| t).collect::<Vec<_>>().join("\n")
}

/// Store positions (`1:6094`) depend on the writer's wall-clock checkpoint record; mask them for goldens.
fn mask_positions(s: &str) -> String {
    let b: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '`' && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j + 1 < b.len() && b[j] == ':' && b[j + 1].is_ascii_digit() {
                let mut k = j + 1;
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                if k < b.len() && b[k] == '`' {
                    out.push_str("`POS`");
                    i = k + 1;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name);
    if std::env::var("UPDATE_GOLDEN").is_ok() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let want =
        std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("missing golden {name}; run with UPDATE_GOLDEN=1"));
    if want != actual {
        let first = want.lines().zip(actual.lines()).position(|(a, b)| a != b).unwrap_or(0);
        panic!(
            "golden {name} differs at line {}:\n want: {:?}\n  got: {:?}\n(run with UPDATE_GOLDEN=1 to accept)",
            first + 1,
            want.lines().nth(first),
            actual.lines().nth(first)
        );
    }
}

/// The `#### Series` block that documents `metric` (not the index lines that merely mention it).
fn series_block<'a>(text: &'a str, metric: &str) -> &'a str {
    let needle = format!("- Metric: `{metric}`");
    let b = text
        .split("\n#### Series ")
        .skip(1)
        .find(|b| b.contains(&needle))
        .unwrap_or_else(|| panic!("no series block for {metric}"));
    b.split("\n#### ").next().unwrap().split("\n## ").next().unwrap()
}

fn small_request() -> ExportRequest {
    let mut r = pure_everything();
    r.redaction.context = hypsicare_core::RedactionContext::new().with_username(USERNAME).with_serial(SERIAL);
    r
}

#[test]
fn golden_small_single_file() {
    let e = env();
    small_session(&e.store, 1, "golden");
    let (r, dest) = run_export(&e, &small_request(), "g1");
    assert_eq!(r.layout, LayoutUsed::SingleFile);
    assert_eq!(r.files.len(), 1);
    golden("small_single.md", &mask_positions(&tree_text(&dest)));
}

#[test]
fn golden_small_directory() {
    let e = env();
    small_session(&e.store, 1, "golden");
    let mut req = small_request();
    req.options.layout = Layout::Directory;
    let (r, dest) = run_export(&e, &req, "g2");
    assert_eq!(r.layout, LayoutUsed::Directory);
    let mut s = String::new();
    for (p, t) in read_tree(&dest).into_iter().filter(|(p, _)| !p.starts_with('.')) {
        s.push_str(&format!("===== {p} =====\n{}\n", mask_positions(&t)));
    }
    golden("small_dir.txt", &s);
}

#[test]
fn identical_input_gives_identical_bytes() {
    let e = env();
    small_session(&e.store, 1, "det");
    small_session(&e.store, 2, "det2");
    let req = small_request();
    let (_, a) = run_export(&e, &req, "a");
    let (_, b) = run_export(&e, &req, "b-different-path");
    assert_eq!(all_bytes(&a), all_bytes(&b));
    let mut dir = req.clone();
    dir.options.layout = Layout::Directory;
    let (_, c) = run_export(&e, &dir, "c");
    let (_, d) = run_export(&e, &dir, "d");
    assert_eq!(read_tree(&c), read_tree(&d));
    // No wall-clock reading unless the caller passes one.
    assert!(!tree_text(&a).contains("Generated at"));
    let mut stamped = req.clone();
    stamped.options.generated_at_ms = Some(T0 + 1);
    let (_, f) = run_export(&e, &stamped, "f");
    assert!(tree_text(&f).contains("Generated at (UTC): 2025-10-09T08:53:20.001Z"));
}

#[test]
fn a_selected_view_contains_exactly_the_selected_entries() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("sel.metric.a", Unit::Percent), ("zz.metric.b", Unit::Percent)]);
    for i in 0..60 {
        r.sample(T0 + 1000 + i * SEC, &[("sel.metric.a", 5.0 + i as f64), ("zz.metric.b", 99.0)]);
    }
    // Inside the view and passing the filter (warning or worse).
    r.event(T0 + 20 * SEC, Severity::Warning, EventSource::Kernel, "MARK_IN_1 warning", &[]);
    r.event(T0 + 21 * SEC, Severity::Error, EventSource::Kernel, "MARK_IN_2 error", &[]);
    r.event(T0 + 22 * SEC, Severity::Critical, EventSource::Kernel, "MARK_IN_3 critical", &[]);
    // Inside the range, wrong severity.
    r.event(T0 + 23 * SEC, Severity::Info, EventSource::Kernel, "MARK_OUT_SEVERITY", &[]);
    // Outside the range.
    r.event(T0 + 5 * SEC, Severity::Error, EventSource::Kernel, "MARK_OUT_BEFORE", &[]);
    r.event(T0 + 50 * SEC, Severity::Error, EventSource::Kernel, "MARK_OUT_AFTER", &[]);
    let t_in = r.next_run();
    r.test_started(&t_in, TestKind::CpuStress, "MARK_TEST_IN", T0 + 24 * SEC);
    r.test_finished(
        &t_in,
        TestKind::CpuStress,
        "MARK_TEST_IN",
        T0 + 24 * SEC,
        T0 + 26 * SEC,
        Verdict::CompletedNoErrors,
    );
    let t_out = r.next_run();
    r.test_started(&t_out, TestKind::Ram, "MARK_TEST_OUT", T0 + 52 * SEC);
    r.test_finished(&t_out, TestKind::Ram, "MARK_TEST_OUT", T0 + 52 * SEC, T0 + 53 * SEC, Verdict::CompletedNoErrors);
    let id = r.finish(EndReason::CleanStop);

    let view = Scope::view(
        id.clone(),
        TimeRange::new(T0 + 10 * SEC, T0 + 40 * SEC),
        &EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::any() },
        vec![MetricId::new("sel.metric.a")],
    );
    let mut req = pure(ExportScope::of(view.clone()));
    req.redaction.enabled = false;
    let (_, dest) = run_export(&e, &req, "view");
    let text = tree_text(&dest).replace('\\', "");
    for m in ["MARK_IN_1", "MARK_IN_2", "MARK_IN_3", t_in.0.as_str(), "sel.metric.a"] {
        assert!(text.contains(m), "{m} must be exported");
    }
    for m in ["MARK_OUT_SEVERITY", "MARK_OUT_BEFORE", "MARK_OUT_AFTER", t_out.0.as_str(), "zz.metric.b"] {
        assert!(!text.contains(m), "{m} is outside the scope and must not appear");
    }

    // A hand-picked selection on top of the view narrows it further.
    let origin_in_2 = EventOrigin::new("journal", format!("{id}-{}", T0 + 21 * SEC));
    let sel = Selection { events: Some(vec![origin_in_2]), metrics: Some(vec![]), tests: Some(vec![t_out.clone()]) };
    let mut req = pure(ExportScope::Selected { scope: view, selection: Some(sel) });
    req.redaction.enabled = false;
    let p = preview(&e.store, &req).unwrap();
    assert!(p.warnings.iter().any(|w| w.contains("selection")));
    let (res, dest) = run_export(&e, &req, "selection");
    let text = tree_text(&dest).replace('\\', "");
    assert!(text.contains("MARK_IN_2"));
    for m in ["MARK_IN_1", "MARK_IN_3", t_in.0.as_str(), "MARK_OUT_SEVERITY", "sel.metric.a", t_out.0.as_str()] {
        assert!(!text.contains(m), "{m} is not selected and must not appear");
    }
    // The selected test is outside the view, so it is reported as not found rather than exported.
    assert!(res.missing.iter().any(|m| m.kind == MissingKind::SelectionUnmatched));
    assert_eq!(res.counts.events, 1);
    assert_eq!(res.counts.metric_series, 0);
    assert_eq!(res.counts.incident_reports, 0, "analyses read the whole scope and are left out under a selection");
}

#[test]
fn everything_covers_all_sessions_and_a_session_scope_only_its_own() {
    let e = env();
    for n in 1..=3u32 {
        let mut r = Rec::start(&e.store, n, T0 + i64::from(n) * 3_600_000, 'a');
        r.info(T0 + i64::from(n) * 3_600_000 + SEC, &format!("MARK_SESSION_{n}"));
        r.finish(EndReason::CleanStop);
    }
    let (res, dest) = run_export(&e, &pure_everything(), "all");
    let text = tree_text(&dest);
    assert_eq!(res.counts.sessions, 3);
    for n in 1..=3 {
        assert!(text.contains(&format!("MARK_SESSION_{n}")));
    }
    let one = pure(ExportScope::of(Scope::session(sid(2))));
    let (res, dest) = run_export(&e, &one, "one");
    let text = tree_text(&dest);
    assert_eq!(res.counts.sessions, 1);
    assert!(text.contains("MARK_SESSION_2") && !text.contains("MARK_SESSION_1") && !text.contains("MARK_SESSION_3"));
    // An empty store still gives a valid, honest export.
    let empty = env();
    let (res, dest) = run_export(&empty, &pure_everything(), "empty");
    assert_eq!(res.counts.sessions, 0);
    assert!(tree_text(&dest).contains("no recorded data"));
}

fn big_store() -> Env {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("mem.used", Unit::Bytes), ("hwmon.x.temp", Unit::Celsius)]);
    for i in 0..400 {
        r.sample(
            T0 + 1000 + i * SEC,
            &[
                ("cpu.total.util", (i % 100) as f64),
                ("mem.used", 1e9 + i as f64),
                ("hwmon.x.temp", 30.0 + (i % 7) as f64),
            ],
        );
    }
    for i in 0..1500 {
        r.event(
            T0 + 2000 + i * 100,
            Severity::Notice,
            EventSource::Journal,
            &format!("event number {i} some text"),
            &[],
        );
    }
    r.finish(EndReason::CleanStop);
    e
}

#[test]
fn large_exports_split_into_bounded_parts_and_every_link_resolves() {
    let e = big_store();
    let mut req = pure_everything();
    req.options.max_rows_per_file = 200;
    req.options.series_buckets = 300;
    req.options.single_file_max_bytes = 64 * 1024;
    let (res, dest) = run_export(&e, &req, "big");
    assert_eq!(res.layout, LayoutUsed::Directory);
    let files = read_tree(&dest);
    let events: Vec<_> = res.files.iter().filter(|f| f.path.contains("events-")).collect();
    assert_eq!(events.len(), 8, "1500 events at 200 rows per file");
    assert!(events.iter().all(|f| f.rows <= 200));
    assert!(res.files.iter().filter(|f| f.path != "index.md").all(|f| f.bytes < 200 * 1024));
    // Deterministic names and order.
    assert_eq!(events[0].path, format!("sessions/{}/events-001.md", sid(1)));
    assert!(res.files.windows(2).all(|w| w[0].path < w[1].path));
    // Every link in every file points to an existing file and an existing heading.
    let mut heading_slugs: std::collections::BTreeMap<String, BTreeSet<String>> = Default::default();
    for (p, t) in &files {
        if p.starts_with('.') {
            continue;
        }
        heading_slugs.insert(p.clone(), parse(t).headings.iter().map(|h| text::slug(h)).collect());
    }
    let mut link_count = 0;
    for (p, t) in files.iter().filter(|(p, _)| !p.starts_with('.')) {
        for d in parse(t).link_dests {
            let (file, frag) = d.split_once('#').unwrap_or((d.as_str(), ""));
            let target = if file.is_empty() {
                p.clone()
            } else {
                let mut parts: Vec<&str> = p.split('/').collect();
                parts.pop();
                for c in file.split('/') {
                    if c == ".." {
                        parts.pop();
                    } else {
                        parts.push(c);
                    }
                }
                parts.join("/")
            };
            let slugs =
                heading_slugs.get(&target).unwrap_or_else(|| panic!("{p}: link to missing file {target} ({d})"));
            assert!(slugs.contains(frag), "{p}: link {d} points to a heading that does not exist in {target}");
            link_count += 1;
        }
    }
    assert!(link_count >= 20, "{link_count}");
    // The index lists every other file.
    let index = &files.iter().find(|(p, _)| p == "index.md").unwrap().1;
    for f in res.files.iter().filter(|f| f.path != "index.md") {
        assert!(index.contains(&format!("({}#", f.path)), "index does not link {}", f.path);
    }
    // The legend and the other index sections exist.
    for h in ["Scope", "Contents", "Legend", "How to read timestamps", "Redaction", "Missing data"] {
        assert!(parse(index).headings.iter().any(|x| x == h), "{h}");
    }
}

#[test]
fn preview_matches_the_export_exactly_and_writes_nothing() {
    let e = env();
    small_session(&e.store, 1, "pv");
    small_session(&e.store, 2, "pv2");
    for layout in [Layout::Auto, Layout::Directory, Layout::SingleFile] {
        let mut req = small_request();
        req.options.layout = layout;
        let before = read_tree(e.tmp.path());
        let p = preview(&e.store, &req).unwrap();
        assert_eq!(read_tree(e.tmp.path()), before, "a preview must not write");
        let (r, dest) = run_export(&e, &req, &format!("pv-{layout:?}"));
        assert_eq!(p.files, r.files);
        assert_eq!(p.counts, r.counts);
        assert_eq!(p.redactions, r.redactions);
        assert_eq!(p.missing, r.missing);
        assert_eq!(p.warnings, r.warnings);
        assert_eq!(p.sessions, r.sessions);
        assert_eq!(p.estimated_bytes, r.total_bytes);
        let on_disk: u64 =
            read_tree(&dest).iter().filter(|(p, _)| !p.starts_with('.')).map(|(_, t)| t.len() as u64).sum();
        assert_eq!(on_disk, r.total_bytes);
        assert!(p.scope_summary.contains("Everything retained: 2 session"));
        assert!(!p.missing.is_empty());
        assert!(p.redactions.total() > 0);
    }
}

#[test]
fn missing_data_is_stated_and_never_rendered_as_zero() {
    let e = env();
    small_session(&e.store, 1, "miss");
    let mut r = Rec::start(&e.store, 2, T0 + 3_600_000, 'b');
    r.declare(&[("always.denied", Unit::Watts)]);
    for i in 0..10 {
        r.sample_missing(T0 + 3_600_000 + 1000 + i * SEC, &[("always.denied", Unavailable::PermissionDenied)]);
    }
    r.abandon();
    let (res, dest) = run_export(&e, &pure_everything(), "miss");
    let text = tree_text(&dest);
    // Locate the series block of the sensor that never has a value.
    let block = series_block(&text, "always.denied");
    assert!(block.contains("Stats: none"), "{block}");
    assert!(block.contains("unavailable: needs permission"));
    let f = parse(block);
    for row in &f.rows {
        // Min / avg / max cells carry no number.
        assert!(row[2..5].iter().all(|c| c == "\u{2014}"), "{row:?}");
    }
    // Partially missing data: gaps and "no samples" rows, never zero.
    let small = series_block(&text, "cpu.total.util");
    assert!(small.contains("gap (recorded gap, no samples)"));
    assert!(small.contains("no samples"));
    let kinds: BTreeSet<_> = res.missing.iter().map(|m| m.kind).collect();
    for k in
        [MissingKind::UnavailableMetric, MissingKind::PartialMetric, MissingKind::Gap, MissingKind::UnterminatedSession]
    {
        assert!(kinds.contains(&k), "{k:?} missing from {kinds:?}");
    }
    // The unterminated session says that alone it does not show a crash.
    assert!(text.contains("does not show that Linux crashed"));
    // The unfinished test is shown as interrupted, never as a pass.
    assert!(text.contains("Interrupted \u{2014} recording ended while test was running"));
}

#[test]
fn numbers_in_the_export_equal_the_query_layers() {
    let e = env();
    let id = small_session(&e.store, 1, "cons");
    let q = Query::new(&e.store, Scope::session(id.clone()));
    let sq = q.session(&id).unwrap();
    let mut req = pure_everything();
    req.options.series_buckets = 2000;
    let (res, dest) = run_export(&e, &req, "cons");
    let text = tree_text(&dest);

    // Events: same count as the query layer.
    let total =
        sq.events(&EventRequest { want_total: true, limit: 1, ..EventRequest::default() }).unwrap().total.unwrap();
    assert_eq!(res.counts.events, total);
    // Tests, gaps, service changes, inventory.
    assert_eq!(res.counts.tests, sq.tests().unwrap().tests.len() as u64);
    for t in &sq.tests().unwrap().tests {
        // The wording is the query layer's, which is `Verdict::headline` for a recorded verdict.
        if t.verdict_recorded {
            assert_eq!(t.headline, t.verdict.headline());
        }
        assert!(text.contains(&format!("| {} |", t.headline)), "headline {:?} not in the tests table", t.headline);
    }
    assert_eq!(res.counts.gaps, sq.gaps(None).unwrap().gaps.len() as u64);
    assert_eq!(res.counts.service_changes, sq.service_changes(None).unwrap().len() as u64);
    assert_eq!(res.counts.inventory_snapshots, sq.inventory().unwrap().entries.len() as u64);

    // Metrics: the stats line and the bucket rows equal the query layer's series for the same bucket count.
    let span_ms = sq.span().unwrap().len_ms();
    let interval = 1000; // RecorderConfig::default().metrics_interval_ms
    let buckets = usize::try_from(span_ms / interval).unwrap().clamp(1, 2000);
    for m in sq.catalogue().unwrap() {
        let series = sq.series(&m.id, None, buckets).unwrap();
        let block = series_block(&text, m.id.as_str());
        match &series.stats {
            Some(s) => {
                let want = format!(
                    "current {} \u{b7} min {} \u{b7} avg {} \u{b7} max {} \u{b7} n {}",
                    hypsicare_report::format_number(s.current),
                    hypsicare_report::format_number(s.min),
                    hypsicare_report::format_number(s.avg),
                    hypsicare_report::format_number(s.max),
                    s.n
                );
                assert!(block.contains(&want), "{}: {want} not in\n{block}", m.id);
            }
            None => assert!(block.contains("Stats: none")),
        }
        let f = parse(block);
        let data_rows: Vec<&Vec<String>> = f.rows.iter().filter(|r| r[6].starts_with("value")).collect();
        let expect: Vec<_> = series.series.buckets.iter().filter(|b| b.stats.is_some()).collect();
        assert_eq!(data_rows.len(), expect.len(), "{}", m.id);
        for (row, b) in data_rows.iter().zip(&expect) {
            let st = b.stats.unwrap();
            assert_eq!(row[2], hypsicare_report::format_number(st.min));
            assert_eq!(row[3], hypsicare_report::format_number(st.avg));
            assert_eq!(row[4], hypsicare_report::format_number(st.max));
            assert_eq!(row[5], st.n.to_string());
        }
        assert_eq!(
            f.rows
                .iter()
                .filter(|r| r[6].contains("no samples") || r[6].starts_with("gap") || r[6].starts_with("unavailable"))
                .count()
                + data_rows.len(),
            f.rows.len()
        );
    }

    // A view: the exported event rows are exactly the query layer's for that view.
    let view = Scope::view(
        id.clone(),
        TimeRange::new(T0 + 30 * SEC, T0 + 50 * SEC),
        &EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::any() },
        vec![MetricId::new("cpu.total.util")],
    );
    let vq = Query::new(&e.store, view.clone()).session(&id).unwrap();
    let want = vq.events(&EventRequest { limit: 1000, want_total: true, ..EventRequest::default() }).unwrap();
    let (res, _) = run_export(&e, &pure(ExportScope::of(view)), "cons-view");
    assert_eq!(res.counts.events, want.events.len() as u64);
    assert_eq!(Some(res.counts.events), want.total);
    assert_eq!(res.counts.metric_series, 1);
}

#[test]
fn the_destination_file_names_are_stable_and_the_single_file_has_one_name() {
    let e = env();
    small_session(&e.store, 1, "names");
    let (res, _) = run_export(&e, &small_request(), "n1");
    assert_eq!(res.files.len(), 1);
    assert_eq!(res.files[0].path, "hypsicare-export.md");
    let mut req = small_request();
    req.options = ExportOptions { layout: Layout::Directory, ..ExportOptions::default() };
    let (res, _) = run_export(&e, &req, "n2");
    let id: SessionId = sid(1);
    let names: Vec<&str> = res.files.iter().map(|f| f.path.as_str()).collect();
    let expect = ["index.md"]
        .into_iter()
        .map(str::to_string)
        .chain(
            ["events-001.md", "incident.md", "inventory.md", "metrics-001.md", "summary.md", "tests.md"]
                .map(|f| format!("sessions/{id}/{f}")),
        )
        .collect::<Vec<_>>();
    assert_eq!(names, expect.iter().map(String::as_str).collect::<Vec<_>>());
}
