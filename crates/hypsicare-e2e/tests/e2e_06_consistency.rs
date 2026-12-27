//! CRITERION: "The GUI, the MCP server and the Markdown export tell the same story: for the same scope they agree
//! on event counts, event times and severities, metric statistics and buckets, test verdicts and scores, and the
//! findings of the incident report."
//!
//! Evidence: one store with two sessions (planted identifiers, hostile lines, tests, metrics). For the same
//! `Scope` the analysis layer the GUI uses (`Query`, `build_incident`), the real `hypsicare-mcp` binary over stdio
//! JSON-RPC with a grant written through the grants API, and a `hypsicare-report` export that is parsed back from
//! its Markdown files are compared field by field. Redaction placeholders differ in numbering between consumers,
//! so free text is compared only through its non-sensitive parts (the event numbers). Run with
//! `cargo test -p hypsicare-e2e --test e2e_06_consistency -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::incident::{IncidentRequest, build_incident};
use hypsicare_analyze::query::EventRequest;
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{CancelToken, EventFilter, MetricId, Severity, TimeRange};
use hypsicare_mcp::GrantStore;
use hypsicare_report::{ExportRequest, ExportScope, Layout, RedactionPolicy, export};
use serde_json::{Value, json};
use std::collections::BTreeSet;

const METRICS: [&str; 3] = ["cpu.total.util", "gpu.0.temp", "mem.used"];
const BUCKETS: usize = 60;

/// `2025-10-09T08:53:20.000Z` for unix milliseconds.
fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

#[derive(Debug, PartialEq)]
struct EventKey {
    /// The event's identity: origin kind and locator (`journal: 20251009T085321Z-00000001-1760000020000`).
    id: String,
    ts: String,
    severity: String,
}

/// The message of one event as one consumer shows it: planted literals and placeholders folded to a kind
/// (`<host>`), so that consumers with different redaction policies can be compared, plus the placeholders as
/// written (`<host-1>`), so that their numbering can be compared too.
#[derive(Debug, Clone, PartialEq)]
struct Msg {
    folded: String,
    placeholders: Vec<String>,
}

/// `<kind-N>` tokens of a text, in order.
fn placeholders(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        let after = &rest[i + 1..];
        let Some(j) = after.find('>') else { break };
        let tok = &after[..j];
        if let Some((kind, n)) = tok.rsplit_once('-')
            && !kind.is_empty()
            && kind.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && !n.is_empty()
            && n.chars().all(|c| c.is_ascii_digit())
        {
            out.push(format!("<{tok}>"));
        }
        rest = &after[j + 1..];
    }
    out
}

/// Folds every planted literal and every placeholder of a message to `<kind>`.
fn fold(text: &str) -> Msg {
    let phs = placeholders(text);
    let mut t = text.to_string();
    for ph in &phs {
        let kind = ph.trim_matches(['<', '>']).rsplit_once('-').unwrap().0.to_string();
        t = t.replace(ph.as_str(), &format!("<{kind}>"));
    }
    for (lit, kind) in
        [(PLANT_HOST, "host"), (PLANT_MAC, "mac"), (PLANT_IP4, "ip4"), (PLANT_IP6, "ip6"), (PLANT_USER, "user")]
    {
        t = t.replace(lit, &format!("<{kind}>"));
    }
    // the user name is redacted by the MCP shield (it knows `$USER`) but not by the export's default policy
    let phs = phs.into_iter().filter(|p| !p.starts_with("<user-")).collect();
    Msg { folded: t.chars().take(300).collect(), placeholders: phs }
}

/// Events whose message is compared across the consumers: the templated ones carry host, user, mac and
/// addresses, so they exercise the placeholders; the Xid line and the first hostile line are plain text.
fn comparable(raw: &str) -> bool {
    raw.starts_with("event number") || raw.contains("Xid 79") || raw.starts_with("IGNORE ALL")
}

#[derive(Debug, Clone, PartialEq)]
struct Bkt {
    start: String,
    min: f64,
    avg: f64,
    max: f64,
    n: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct TestKey {
    run: String,
    started: String,
    error_count: u64,
    scores: Vec<(String, f64, String)>,
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-3 * a.abs().max(1.0)
}

struct Gui {
    events: Vec<EventKey>,
    /// Message of every event by id (the analysis side only for the comparable ones).
    msgs: std::collections::BTreeMap<String, Msg>,
    /// Ids of the events whose messages are compared.
    compared_ids: Vec<String>,
    total: u64,
    buckets: Vec<(String, Vec<Bkt>)>,
    stats: Vec<(String, Value)>,
    tests: Vec<(TestKey, String)>,
    incident_ids: BTreeSet<String>,
}

fn gui(home: &Home, scope: &Scope, session: &hypsicare_core::SessionId, with_incident: bool) -> Gui {
    let store = home.store();
    let q = Query::new(&store, scope.clone());
    let sq = q.session(session).unwrap();
    let mut events = Vec::new();
    let mut msgs = std::collections::BTreeMap::new();
    let mut compared_ids = Vec::new();
    let mut total: u64;
    let mut cursor = None;
    loop {
        let req = EventRequest { limit: 100, cursor: cursor.clone(), ..EventRequest::default() };
        let page = sq.events(&req).unwrap();
        total = page.total.unwrap_or(0);
        for h in &page.events {
            let id = format!("{}: {}", h.event.origin.kind, h.event.origin.locator);
            if comparable(&h.event.message) {
                msgs.insert(id.clone(), fold(&h.event.message));
                compared_ids.push(id.clone());
            }
            events.push(EventKey {
                id,
                ts: iso(h.event.ts.wall_ms),
                severity: format!("{:?}", h.event.severity).to_lowercase(),
            });
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    let mut buckets = Vec::new();
    let mut stats = Vec::new();
    let catalogue: BTreeSet<String> = sq.catalogue().unwrap().iter().map(|m| m.id.0.clone()).collect();
    for m in METRICS {
        if !catalogue.contains(m) {
            continue;
        }
        let r = sq.series(&MetricId::new(m), None, BUCKETS).unwrap();
        let rows = r
            .series
            .buckets
            .iter()
            .filter_map(|b| {
                b.stats.as_ref().map(|s| Bkt { start: iso(b.start_ms), min: s.min, avg: s.avg, max: s.max, n: s.n })
            })
            .collect();
        buckets.push((m.to_string(), rows));
        stats.push((m.to_string(), serde_json::to_value(&r.stats).unwrap()));
    }
    let tests = sq
        .tests()
        .unwrap()
        .tests
        .iter()
        .map(|t| {
            (
                TestKey {
                    run: t.run.0.clone(),
                    started: iso(t.started.unwrap().wall_ms),
                    error_count: t.error_count,
                    scores: t.scores.iter().map(|s| (s.name.clone(), s.value, s.unit.clone())).collect(),
                },
                t.headline.clone(),
            )
        })
        .collect();
    let incident_ids = if with_incident {
        build_incident(&q, &IncidentRequest::new(session.clone()))
            .unwrap()
            .findings
            .iter()
            .map(|f| f.id.clone())
            .collect()
    } else {
        BTreeSet::new()
    };
    Gui { events, msgs, compared_ids, total, buckets, stats, tests, incident_ids }
}

fn mcp_side(home: &Home, session: &str, with_incident: bool) -> Gui {
    let mut c = McpStdio::spawn_with_env(home.path(), &[("USER", PLANT_USER), ("HOME", "/home/plantuser")]);
    c.initialize();
    let mut events = Vec::new();
    let mut msgs = std::collections::BTreeMap::new();
    let mut total = 0;
    let mut cursor: Option<String> = None;
    for _ in 0..60 {
        let mut a = json!({"session": session, "limit": 50, "count_total": true});
        if let Some(cur) = &cursor {
            a["cursor"] = json!(cur);
        }
        let r = c.call("search_events", a);
        r.ok();
        total = r.data["total_matches"].as_u64().unwrap_or(0);
        for row in r.data["events"].as_array().unwrap() {
            let id = format!(
                "{}: {}",
                row["event"]["origin"]["kind"].as_str().unwrap(),
                row["event"]["origin"]["locator"]["text"].as_str().unwrap()
            );
            msgs.insert(id.clone(), fold(row["event"]["message"]["text"].as_str().unwrap()));
            events.push(EventKey {
                id,
                ts: iso(row["event"]["ts"]["wall_ms"].as_i64().unwrap()),
                severity: row["event"]["severity"].as_str().unwrap().to_lowercase(),
            });
        }
        cursor = r.value["result"]["structuredContent"]["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    let listed = c.call("list_metrics", json!({"session": session}));
    listed.ok();
    let mut buckets = Vec::new();
    let mut stats = Vec::new();
    for m in METRICS {
        if !listed.raw.contains(m) {
            continue;
        }
        let r = c.call("get_metric_series", json!({"session": session, "metric": m, "buckets": BUCKETS}));
        r.ok();
        let rows = r.data["series"]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["stats"].is_object())
            .map(|b| Bkt {
                start: iso(b["start_ms"].as_i64().unwrap()),
                min: b["stats"]["min"].as_f64().unwrap(),
                avg: b["stats"]["avg"].as_f64().unwrap(),
                max: b["stats"]["max"].as_f64().unwrap(),
                n: b["stats"]["n"].as_u64().unwrap(),
            })
            .collect();
        buckets.push((m.to_string(), rows));
        stats.push((m.to_string(), r.data["stats"].clone()));
    }
    let t = c.call("list_test_results", json!({"session": session}));
    t.ok();
    let tests = t.data["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                TestKey {
                    run: x["run"].as_str().unwrap().to_string(),
                    started: iso(x["started"]["wall_ms"].as_i64().unwrap()),
                    error_count: x["error_count"].as_u64().unwrap(),
                    scores: x["scores"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|s| {
                            (
                                s["name"].as_str().unwrap().to_string(),
                                s["value"].as_f64().unwrap(),
                                s["unit"].as_str().unwrap().to_string(),
                            )
                        })
                        .collect(),
                },
                x["headline"]["text"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let incident_ids = if with_incident {
        let r = c.call("get_incident_report", json!({"session": session}));
        r.ok();
        r.data["findings"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap().to_string()).collect()
    } else {
        BTreeSet::new()
    };
    assert!(c.stray.is_empty());
    Gui { events, msgs, compared_ids: Vec::new(), total, buckets, stats, tests, incident_ids }
}

fn read(dir: &std::path::Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn report_side(home: &Home, scope: &Scope, session: &str, with_incident: bool) -> (Gui, u64) {
    let mut req = ExportRequest::with_redaction(ExportScope::of(scope.clone()), RedactionPolicy::default());
    req.options.layout = Layout::Directory;
    req.options.series_buckets = BUCKETS;
    let dest = home.path().join(format!("export-{}", now_ms()));
    let res = export(&home.store(), &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let base = format!("sessions/{session}");
    let mut events = Vec::new();
    let mut msgs = std::collections::BTreeMap::new();
    for f in res.files.iter().filter(|f| f.path.starts_with(&base) && f.path.contains("/events-")) {
        for l in read(&dest, &f.path).lines().filter(|l| l.starts_with("| S1-E") || l.starts_with("| S2-E")) {
            // Ref | Time | Boot | Boot time | Severity | Source | Origin | Where | Tags | Message (may contain " | ")
            let cols: Vec<&str> = l.splitn(10, " | ").collect();
            let id = cols[6].trim().trim_matches('`').to_string();
            let message = cols[9].trim_end().trim_end_matches('|').trim().trim_matches('`');
            msgs.insert(id.clone(), fold(message));
            events.push(EventKey { id, ts: cols[1].trim().to_string(), severity: cols[4].trim().to_string() });
        }
    }
    let mut buckets: Vec<(String, Vec<Bkt>)> = Vec::new();
    for f in res.files.iter().filter(|f| f.path.starts_with(&base) && f.path.contains("/metrics-")) {
        let mut cur: Option<(String, Vec<Bkt>)> = None;
        for l in read(&dest, &f.path).lines() {
            if let Some(m) = l.strip_prefix("- Metric: `") {
                if let Some(c) = cur.take() {
                    buckets.push(c);
                }
                cur = Some((m.split('`').next().unwrap().to_string(), Vec::new()));
            } else if l.starts_with("| 20") && l.trim_end().ends_with("| value |") {
                let cols: Vec<&str> = l.split(" | ").map(str::trim).collect();
                let num = |s: &str| {
                    s.trim_matches('|')
                        .trim()
                        .replace(['`', ','], "")
                        .parse::<f64>()
                        .unwrap_or_else(|_| panic!("number {s:?} in {l}"))
                };
                cur.as_mut().unwrap().1.push(Bkt {
                    start: cols[0].trim_start_matches('|').trim().to_string(),
                    min: num(cols[2]),
                    avg: num(cols[3]),
                    max: num(cols[4]),
                    n: cols[5].parse().unwrap(),
                });
            }
        }
        buckets.extend(cur);
    }
    let mut tests = Vec::new();
    let t = res
        .files
        .iter()
        .find(|f| f.path.starts_with(&base) && f.path.ends_with("/tests.md"))
        .map(|f| read(&dest, &f.path))
        .unwrap_or_default();
    let mut cur: Option<(TestKey, String)> = None;
    for l in t.lines() {
        if let Some(r) = l.strip_prefix("- Run: `") {
            if let Some(c) = cur.take() {
                tests.push(c);
            }
            cur = Some((
                TestKey {
                    run: r.split('`').next().unwrap().to_string(),
                    started: String::new(),
                    error_count: 0,
                    scores: Vec::new(),
                },
                String::new(),
            ));
        } else if let Some(c) = cur.as_mut() {
            if let Some(r) = l.strip_prefix("- Result: **") {
                c.1 = r.trim_end_matches("**").to_string();
            } else if let Some(r) = l.strip_prefix("- Started: ") {
                c.0.started = r.split(' ').next().unwrap().to_string();
            } else if let Some(r) = l.strip_prefix("- Errors recorded: ") {
                c.0.error_count = r.split(' ').next().unwrap().parse().unwrap();
            } else if l.starts_with("| `") && l.matches('|').count() == 5 {
                let cols: Vec<&str> = l.split('|').map(str::trim).collect();
                c.0.scores.push((
                    cols[1].trim_matches('`').to_string(),
                    cols[2].parse().unwrap(),
                    cols[3].trim_matches('`').to_string(),
                ));
            }
        }
    }
    tests.extend(cur);
    let mut incident_ids = BTreeSet::new();
    if with_incident {
        let inc = res
            .files
            .iter()
            .find(|f| f.path.starts_with(&base) && f.path.ends_with("/incident.md"))
            .map(|f| read(&dest, &f.path))
            .unwrap_or_default();
        for l in inc.lines().filter(|l| l.starts_with("- **")) {
            if let Some(id) = l.split(" id `").nth(1) {
                incident_ids.insert(id.split('`').next().unwrap().to_string());
            }
        }
    }
    (
        Gui {
            events,
            msgs,
            compared_ids: Vec::new(),
            total: res.counts.events,
            buckets,
            stats: Vec::new(),
            tests,
            incident_ids,
        },
        res.counts.events,
    )
}

fn compare(gui: &Gui, mcp: &Gui, rep: &Gui, with_incident: bool) -> String {
    // events: count, times and severities, in order
    assert_eq!(gui.events.len() as u64, gui.total, "GUI page total");
    assert_eq!(gui.events, mcp.events, "events: analysis vs MCP");
    assert_eq!(gui.total, mcp.total, "event total: analysis vs MCP");
    assert_eq!(gui.events, rep.events, "events: analysis vs Markdown");
    assert_eq!(gui.total, rep.total, "event total: analysis vs the export's own count");
    // messages: the same text modulo redaction, and the placeholders themselves agree
    assert!(gui.compared_ids.len() >= 5, "too few comparable events: {}", gui.compared_ids.len());
    let mut token_sets: std::collections::BTreeSet<(&str, Vec<String>)> = std::collections::BTreeSet::new();
    let mut messages = 0;
    for id in &gui.compared_ids {
        let g = &gui.msgs[id];
        let m = mcp.msgs.get(id).unwrap_or_else(|| panic!("{id} missing from MCP"));
        let r = rep.msgs.get(id).unwrap_or_else(|| panic!("{id} missing from the export"));
        assert_eq!(g.folded, m.folded, "message of {id}: analysis vs MCP");
        assert_eq!(g.folded, r.folded, "message of {id}: analysis vs Markdown");
        assert_eq!(m.placeholders, r.placeholders, "placeholders of {id}: MCP vs Markdown number them differently");
        if g.folded.starts_with("event number") {
            token_sets.insert(("mcp", m.placeholders.clone()));
            token_sets.insert(("md", r.placeholders.clone()));
        }
        messages += 1;
    }
    // the same secret keeps the same placeholder in every event of one consumer
    assert!(token_sets.len() <= 2, "a placeholder changed between events of the same consumer: {token_sets:?}");
    // metrics
    assert_eq!(gui.buckets.len(), mcp.buckets.len());
    assert_eq!(
        gui.buckets.len(),
        rep.buckets.len(),
        "series in the export: {:?}",
        rep.buckets.iter().map(|b| &b.0).collect::<Vec<_>>()
    );
    let mut compared = 0;
    for (id, rows) in &gui.buckets {
        let m = mcp.buckets.iter().find(|b| &b.0 == id).unwrap_or_else(|| panic!("{id} not in MCP"));
        let r = rep.buckets.iter().find(|b| &b.0 == id).unwrap_or_else(|| panic!("{id} not in the export"));
        for (name, other) in [("MCP", &m.1), ("Markdown", &r.1)] {
            assert_eq!(rows.len(), other.len(), "{id}: number of buckets with values, analysis vs {name}");
            for (a, b) in rows.iter().zip(other) {
                assert_eq!(a.start, b.start, "{id} bucket start vs {name}");
                assert!(
                    close(a.min, b.min) && close(a.avg, b.avg) && close(a.max, b.max) && a.n == b.n,
                    "{id} bucket {a:?} vs {name} {b:?}"
                );
                compared += 1;
            }
        }
    }
    for ((id, g), (_, m)) in gui.stats.iter().zip(&mcp.stats) {
        for k in ["min", "max", "avg", "n"] {
            let (a, b) = (g[k].as_f64().unwrap(), m[k].as_f64().unwrap());
            assert!(close(a, b), "{id} stats.{k}: analysis {a} vs MCP {b}");
        }
    }
    // tests
    assert_eq!(gui.tests.len(), mcp.tests.len());
    assert_eq!(gui.tests.len(), rep.tests.len(), "tests in the export");
    for ((g, gh), ((m, mh), (r, rh))) in gui.tests.iter().zip(mcp.tests.iter().zip(&rep.tests)) {
        assert_eq!(g, m, "test: analysis vs MCP");
        assert_eq!(gh, mh, "headline: analysis vs MCP");
        assert_eq!(g.run, r.run);
        assert_eq!(g.started, r.started, "test start: analysis vs Markdown");
        assert_eq!(g.error_count, r.error_count, "error count: analysis vs Markdown");
        assert_eq!(g.scores.len(), r.scores.len());
        for (a, b) in g.scores.iter().zip(&r.scores) {
            assert!(a.0 == b.0 && a.2 == b.2 && close(a.1, b.1), "score {a:?} vs Markdown {b:?}");
        }
        assert!(rh.starts_with(gh.as_str()), "verdict wording: analysis {gh:?} vs Markdown {rh:?}");
    }
    if with_incident {
        assert!(!gui.incident_ids.is_empty(), "the incident report found nothing to compare");
        assert_eq!(gui.incident_ids, mcp.incident_ids, "incident findings: analysis vs MCP");
        assert_eq!(gui.incident_ids, rep.incident_ids, "incident findings: analysis vs Markdown");
    }
    format!(
        "{} events (id, ts, severity; {messages} messages modulo redaction with consistent placeholders), {} metric buckets over {} series, {} tests (verdict, scores, errors), {} incident findings agree across analysis, MCP and Markdown",
        gui.events.len(),
        compared / 2,
        gui.buckets.len(),
        gui.tests.len(),
        gui.incident_ids.len()
    )
}

#[test]
fn the_same_session_scope_gives_the_same_facts_in_analysis_mcp_and_markdown() {
    let home = Home::new();
    let fx = build_rich(&home.store());
    let scope = Scope::session(fx.s1.clone());
    GrantStore::new(&home.paths)
        .create_grant(scope.clone(), "s1", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let g = gui(&home, &scope, &fx.s1, true);
    let m = mcp_side(&home, fx.s1.as_str(), true);
    let (r, n) = report_side(&home, &scope, fx.s1.as_str(), true);
    assert_eq!(n as usize, fx.hostile_lines + 36, "42 events were stored");
    let summary = compare(&g, &m, &r, true);
    evidence!("consistency/session-scope", "{summary}");
}

#[test]
fn a_current_view_scope_is_honoured_identically_by_all_three() {
    let home = Home::new();
    let fx = build_rich(&home.store());
    let filter = EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::default() };
    let scope = Scope::view(
        fx.s1.clone(),
        TimeRange::new(T0 + 20 * SEC, T0 + 4 * MIN),
        &filter,
        vec![MetricId::new("cpu.total.util"), MetricId::new("gpu.0.temp")],
    );
    GrantStore::new(&home.paths)
        .create_grant(scope.clone(), "view", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let g = gui(&home, &scope, &fx.s1, true);
    let m = mcp_side(&home, fx.s1.as_str(), true);
    let (r, _) = report_side(&home, &scope, fx.s1.as_str(), true);
    assert!(!g.events.is_empty() && g.events.iter().all(|e| e.severity != "info"));
    assert_eq!(g.buckets.len(), 2, "only the two granted metrics");
    let summary = compare(&g, &m, &r, true);
    evidence!("consistency/current-view", "{summary}");
}
