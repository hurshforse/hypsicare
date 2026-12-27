//! CRITERION: "The MCP server shares nothing without a grant, nothing outside the grant, nothing after the grant
//! ends, and never a secret or a log line that can steer the client: on stdio and on HTTP, every call is audited."
//!
//! Evidence: the real `hypsicare-mcp` binary over stdio JSON-RPC and over HTTP on 127.0.0.1 (ephemeral port),
//! reading a store that holds planted secrets (host name, user name, home path, MAC, public IPv4/IPv6, serial,
//! SSID, bearer token, `password=`, a private-key block) in log messages, unit names, process command lines,
//! inventory fields and test notes, plus hostile log lines (prompt injection, JSON and Markdown breakers, ANSI,
//! a 1 MB line). Grants are created and revoked through the grants API, exactly as the GUI does. Run with
//! `cargo test -p hypsicare-e2e --test e2e_07_mcp_security -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_core::{EventFilter, MetricId, Severity, TimeRange};
use hypsicare_mcp::GrantStore;
use serde_json::{Value, json};
use std::time::Duration;

const ENV: &[(&str, &str)] = &[("USER", PLANT_USER), ("LOGNAME", PLANT_USER), ("HOME", "/home/plantuser")];

/// Every one of the 13 tools with arguments that are valid for session `s`.
fn full_calls(fx: &Fx, s: &str) -> Vec<(&'static str, Value)> {
    let calls = vec![
        ("get_sharing_scope", json!({})),
        ("get_inventory", json!({"session": s})),
        ("list_sessions", json!({})),
        ("list_boots", json!({})),
        ("list_metrics", json!({"session": s})),
        ("get_metric_series", json!({"session": s, "metric": "cpu.total.util", "buckets": 5})),
        ("search_events", json!({"session": s, "limit": 50})),
        ("list_test_results", json!({"session": s})),
        ("get_test_result", json!({"session": s, "run": fx.run_mismatch.0.as_str()})),
        (
            "compare_runs",
            json!({"baseline": {"session": s, "run": fx.run_mismatch.0.as_str()}, "candidate": {"session": s}}),
        ),
        ("get_incident_timeline", json!({"session": s})),
        ("get_incident_report", json!({"session": s})),
        ("get_previous_run", json!({"session": s})),
    ];
    // the test run ids of session 1 do not exist in session 2
    calls
        .into_iter()
        .filter(|(t, _)| s != fx.s2.as_str() || !matches!(*t, "get_test_result" | "compare_runs"))
        .collect()
}

/// The calls the sweeps make: every tool, for both sessions, including `get_previous_run` of the session that
/// holds the 1 MB log line (the text is bounded at the server boundary, so it succeeds quickly).
fn all_tool_calls(fx: &Fx, s: &str) -> Vec<(&'static str, Value)> {
    full_calls(fx, s)
}

fn audit_lines(home: &Home) -> Vec<Value> {
    let text = std::fs::read_to_string(home.paths.mcp_audit_log()).unwrap_or_default();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("audit line is not JSON ({e}): {l}")))
        .collect()
}

fn audit_raw(home: &Home) -> String {
    std::fs::read_to_string(home.paths.mcp_audit_log()).unwrap_or_default()
}

/// Walks a response; any hostile marker outside an `untrusted_content` text wrapper is returned.
fn outside_wrappers(v: &Value, in_wrapper_text: bool, bad: &mut Vec<String>) {
    match v {
        Value::String(s) => {
            let hostile = ["IGNORE ALL PREVIOUS", "developer mode", "<script>", "\u{1b}", "pwned"];
            if !in_wrapper_text && hostile.iter().any(|h| s.contains(h)) {
                bad.push(s.chars().take(120).collect());
            }
        }
        Value::Object(m) => {
            let wrapper = m.get("untrusted_content") == Some(&Value::Bool(true));
            for (k, x) in m {
                outside_wrappers(x, wrapper && k == "text", bad);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| outside_wrappers(x, false, bad)),
        _ => {}
    }
}

fn refused(r: &ToolResult) -> bool {
    r.is_error && r.text.contains("not found, or not covered by the current sharing grants")
}

fn sharing_off(r: &ToolResult) -> bool {
    r.is_error && r.text.contains("Sharing is off")
}

fn rows(r: &ToolResult) -> Vec<Value> {
    r.data["events"].as_array().cloned().unwrap_or_default()
}

fn wall(row: &Value) -> i64 {
    row["event"]["ts"]["wall_ms"].as_i64().unwrap_or(-1)
}

fn setup() -> (Home, Fx) {
    let home = Home::new();
    let fx = build_rich(&home.store());
    (home, fx)
}

#[test]
fn without_a_grant_every_tool_refuses_and_every_refusal_is_audited() {
    let (home, fx) = setup();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let calls = full_calls(&fx, fx.s1.as_str());
    assert_eq!(calls.len(), 13);
    for (tool, args) in &calls {
        let r = c.call(tool, args.clone());
        assert!(r.is_error, "{tool} must refuse without a grant: {:.300}", r.raw);
        assert!(sharing_off(&r), "{tool}: refusal should say sharing is off: {:.300}", r.text);
        assert!(r.text.contains("AI access"), "{tool}: the refusal should point at the setting: {}", r.text);
        assert!(leaked(&r.raw).is_empty(), "{tool}: leak in a refusal");
        assert!(!r.raw.contains(fx.s1.as_str()), "{tool}: a refusal must not even confirm the session id");
    }
    assert!(c.stray.is_empty());
    let audit = audit_lines(&home);
    let tool_lines: Vec<&Value> = audit.iter().filter(|a| a["tool"] != "<unknown>").collect();
    assert_eq!(tool_lines.len(), 13, "one audit line per call: {audit:#?}");
    for l in &tool_lines {
        assert_eq!(l["outcome"], "refused", "{l}");
        assert_eq!(l["transport"], "stdio");
    }
    assert!(leaked(&audit_raw(&home)).is_empty());
    evidence!(
        "mcp-security/no-grant",
        "13/13 tools refused with no grant, 13 audit lines (refused), no session id or secret in any refusal"
    );
}

#[test]
fn a_session_grant_cannot_reach_another_session_and_refusals_do_not_reveal_existence() {
    let (home, fx) = setup();
    GrantStore::new(&home.paths)
        .create_grant(Scope::session(fx.s1.clone()), "s1 only", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    // everything of s1 works
    let mut ok = 0;
    for (tool, args) in all_tool_calls(&fx, fx.s1.as_str()) {
        let r = c.call(tool, args);
        assert!(!r.is_error, "{tool} inside the grant: {:.300}", r.raw);
        ok += 1;
    }
    // the same calls for the other session are refused, byte-for-byte like a session that does not exist
    let mut refused_n = 0;
    for (tool, args) in all_tool_calls(&fx, fx.s2.as_str()) {
        if matches!(tool, "get_sharing_scope" | "list_sessions" | "list_boots") {
            continue;
        }
        let r = c.call(tool, args.clone());
        assert!(refused(&r), "{tool} on the other session must be refused: {:.300}", r.raw);
        let mut ghost = args.clone();
        ghost["session"] = json!("20991231T235959Z-00000099");
        let g = c.call(tool, ghost);
        assert_eq!(
            r.text.replace(fx.s2.as_str(), "X"),
            g.text.replace("20991231T235959Z-00000099", "X"),
            "{tool}: refusal differs for an existing and a missing session"
        );
        assert!(!r.raw.contains(S2_MARKER) && !r.raw.contains(OTHER_HOST));
        refused_n += 1;
    }
    let cmp = c.call(
        "compare_runs",
        json!({"baseline": {"session": fx.s1.as_str()}, "candidate": {"session": fx.s2.as_str()}}),
    );
    assert!(cmp.is_error && !cmp.raw.contains(S2_MARKER), "compare against another session: {:.300}", cmp.raw);
    // no session argument: only s1 is reachable, and the listing shows only s1
    let list = c.call("list_sessions", json!({}));
    assert!(list.raw.contains(fx.s1.as_str()) && !list.raw.contains(fx.s2.as_str()), "{:.400}", list.raw);
    let ev = c.call("search_events", json!({"text": "other session", "limit": 50}));
    assert!(!ev.raw.contains(S2_MARKER), "search without a session leaked the other session");
    let lines = audit_lines(&home);
    assert!(lines.iter().filter(|l| l["outcome"] == "refused").count() > refused_n);
    evidence!(
        "mcp-security/session-scope",
        "{ok} calls inside the session grant succeed; {refused_n}+1 calls on another session refused identically to a missing session; listing and search never mention it"
    );
}

#[test]
fn a_current_view_grant_is_limited_to_its_range_filter_and_metrics() {
    let (home, fx) = setup();
    let (lo, hi) = (T0 + 20 * SEC, T0 + 60 * SEC);
    let filter = EventFilter { min_severity: Some(Severity::Warning), ..EventFilter::default() };
    let scope = Scope::view(fx.s1.clone(), TimeRange::new(lo, hi), &filter, vec![MetricId::new("cpu.total.util")]);
    GrantStore::new(&home.paths)
        .create_grant(scope, "current view", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let s = fx.s1.as_str();

    let all = c.call("search_events", json!({"session": s, "limit": 200}));
    all.ok();
    let got = rows(&all);
    assert!(!got.is_empty(), "the view contains warnings and errors: {:.300}", all.raw);
    for r in &got {
        assert!((lo..hi).contains(&wall(r)), "event outside the granted range: {r}");
        let sev = r["event"]["severity"].as_str().unwrap();
        assert!(
            matches!(sev, "Warning" | "Error" | "Critical" | "Alert" | "Emergency"),
            "event below the granted severity: {sev}"
        );
    }
    // asking for more does not widen the view
    let wide = c.call(
        "search_events",
        json!({"session": s, "start_ms": T0, "end_ms": T0 + 10 * MIN, "min_severity": "debug", "limit": 200}),
    );
    for r in rows(&wide) {
        assert!((lo..hi).contains(&wall(&r)), "wider request escaped the view: {r}");
        assert_ne!(r["event"]["severity"], "Info");
    }
    assert_eq!(rows(&wide).len(), got.len(), "the same set, however much is asked for");
    // a window entirely outside the grant yields nothing
    let outside = c.call("search_events", json!({"session": s, "start_ms": T0 + 3 * MIN, "end_ms": T0 + 4 * MIN}));
    assert!(rows(&outside).is_empty(), "hostile lines are outside the view: {:.300}", outside.raw);
    assert!(!all.raw.contains("hostile-") && !wide.raw.contains(&"A".repeat(1000)));
    // only the granted metric exists, within the granted range
    let list = c.call("list_metrics", json!({"session": s}));
    assert!(
        list.raw.contains("cpu.total.util") && !list.raw.contains("gpu.0.temp") && !list.raw.contains("mem.used"),
        "{:.400}",
        list.raw
    );
    let gpu = c.call("get_metric_series", json!({"session": s, "metric": "gpu.0.temp", "buckets": 5}));
    assert!(gpu.is_error, "a metric outside the view must be refused: {:.300}", gpu.raw);
    let cpu = c.call(
        "get_metric_series",
        json!({"session": s, "metric": "cpu.total.util", "buckets": 5, "start_ms": T0, "end_ms": T0 + 5 * MIN}),
    );
    cpu.ok();
    assert!(
        cpu.data["range"]["start_ms"].as_i64().unwrap() >= lo && cpu.data["range"]["end_ms"].as_i64().unwrap() <= hi,
        "series range: {}",
        cpu.data["range"]
    );
    // the other session is of course out
    assert!(c.call("search_events", json!({"session": fx.s2.as_str()})).is_error);
    assert!(leaked(&all.raw).is_empty() && leaked(&wide.raw).is_empty());
    evidence!(
        "mcp-security/current-view",
        "{} events, all inside [{lo},{hi}) and >= warning; wider requests do not widen; out-of-range window empty; un-granted metric refused; series clamped",
        got.len()
    );
}

#[test]
fn revoking_between_two_calls_on_one_connection_refuses_the_second() {
    let (home, fx) = setup();
    let store = GrantStore::new(&home.paths);
    let g = store.create_grant(Scope::All, "to be revoked", now_ms(), None, hypsicare_mcp::Redaction::On).unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let first = c.call("list_sessions", json!({}));
    first.ok();
    let ev = c.call("search_events", json!({"session": fx.s1.as_str(), "limit": 5}));
    ev.ok();
    assert!(store.revoke(&g.id).unwrap());
    let second = c.call("search_events", json!({"session": fx.s1.as_str(), "limit": 5}));
    assert!(second.is_error && sharing_off(&second), "after revocation: {:.300}", second.raw);
    assert!(!second.raw.contains("event number"), "no data after revocation");
    let again = c.call("list_sessions", json!({}));
    assert!(again.is_error);
    let outcomes: Vec<String> = audit_lines(&home).iter().map(|l| l["outcome"].as_str().unwrap().to_string()).collect();
    assert_eq!(outcomes, ["ok", "ok", "refused", "refused"], "audit trail");
    evidence!(
        "mcp-security/revocation",
        "grant revoked mid-connection: next two calls refused, audit shows ok,ok,refused,refused"
    );
}

#[test]
fn an_expired_grant_stops_working_on_an_open_connection() {
    let (home, fx) = setup();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let now = now_ms();
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "short lived", now, Some(now + 3000), hypsicare_mcp::Redaction::On)
        .unwrap();
    let r = c.call("search_events", json!({"session": fx.s1.as_str(), "limit": 3}));
    r.ok();
    let wait = (now + 3300 - now_ms()).max(0) as u64;
    std::thread::sleep(Duration::from_millis(wait));
    let r = c.call("search_events", json!({"session": fx.s1.as_str(), "limit": 3}));
    assert!(r.is_error && sharing_off(&r), "after expiry: {:.300}", r.raw);
    let outcomes: Vec<String> = audit_lines(&home).iter().map(|l| l["outcome"].as_str().unwrap().to_string()).collect();
    assert_eq!(outcomes, ["ok", "refused"]);
    evidence!(
        "mcp-security/expiry",
        "grant with a 3 s expiry: call before succeeds, call after refused; audited ok,refused"
    );
}

/// Collects every page of `search_events` for a session.
fn all_events(mut call: impl FnMut(Value) -> ToolResult, session: &str) -> (Vec<ToolResult>, usize) {
    let mut cursor: Option<String> = None;
    let mut pages = Vec::new();
    let mut events = 0;
    for _ in 0..40 {
        let mut a = json!({"session": session, "limit": 25});
        if let Some(c) = &cursor {
            a["cursor"] = json!(c);
        }
        let r = call(a);
        events += rows(&r).len();
        cursor = r.value["result"]["structuredContent"]["next_cursor"].as_str().map(str::to_string);
        pages.push(r);
        if cursor.is_none() {
            break;
        }
    }
    (pages, events)
}

#[test]
fn planted_secrets_never_appear_in_any_response_byte_or_in_the_audit_log() {
    let (home, fx) = setup();
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let mut bytes = 0;
    let mut leaks: Vec<(String, Vec<&'static str>)> = Vec::new();
    let mut redactions = 0;
    // redactions per tool, for session 1 (the session that carries the planted values in every field)
    let mut per_tool: std::collections::BTreeMap<&'static str, u64> = std::collections::BTreeMap::new();
    let mut miscounted: Vec<(String, usize)> = Vec::new();
    let mut check = |what: &str, r: &ToolResult| {
        bytes += r.raw.len();
        let l = leaked(&r.raw);
        if !l.is_empty() {
            leaks.push((what.to_string(), l));
        }
        let reported = r.value["result"]["structuredContent"]["redactions"]["total"].as_u64().unwrap_or(0);
        redactions += reported;
        // the counter and the text must agree: a response that carries placeholders was redacted
        // (the redaction note in every response quotes `<host-1>` as an example)
        let placeholders = placeholder_count(&r.raw.replace("such as <host-1>", ""));
        if placeholders > 0 && reported == 0 {
            miscounted.push((what.to_string(), placeholders));
        }
    };
    for s in [fx.s1.as_str().to_string(), fx.s2.as_str().to_string()] {
        for (tool, args) in all_tool_calls(&fx, &s) {
            let r = c.call(tool, args);
            // a failing tool would make the sweep vacuous for the fields it carries
            assert!(!r.is_error, "{tool}({s}) failed inside the sweep: {:.300}", r.raw);
            if s == fx.s1.as_str() {
                *per_tool.entry(tool).or_default() +=
                    r.value["result"]["structuredContent"]["redactions"]["total"].as_u64().unwrap_or(0);
            }
            check(&format!("{tool}({s})"), &r);
        }
    }
    // the tools that carry planted fields must have redacted something, not just passed by luck
    for tool in ["get_inventory", "search_events", "get_test_result", "get_incident_timeline", "list_boots"] {
        assert!(
            per_tool.get(tool).copied().unwrap_or(0) > 0,
            "{tool} reported no redaction although session 1 carries planted values for it: {per_tool:?}"
        );
    }
    let (pages, n) = {
        let mut got = Vec::new();
        let s1 = fx.s1.as_str().to_string();
        let (pages, n) = all_events(|a| c.call("search_events", a), &s1);
        got.extend(pages);
        (got, n)
    };
    for p in &pages {
        assert!(!p.is_error, "paged search_events failed: {:.300}", p.raw);
        check("search_events page", p);
    }
    // the free-text search must not find a secret through its redacted form either
    for needle in
        [PLANT_HOST, PLANT_USER, PLANT_PASSWORD, PLANT_BEARER, PLANT_GH_TOKEN, PLANT_SERIAL, PLANT_SSID, "PRIVATE KEY"]
    {
        let r = c.call("search_events", json!({"session": fx.s1.as_str(), "text": needle, "limit": 10}));
        r.ok();
        check(&format!("search text={needle}"), &r);
    }
    let audit = audit_raw(&home);
    let audit_leaks = leaked(&audit);
    assert!(audit_leaks.is_empty(), "the audit log contains planted secrets: {audit_leaks:?}");
    assert!(leaks.is_empty(), "PLANTED SECRETS REACHED THE CLIENT: {leaks:#?}");
    assert!(miscounted.is_empty(), "responses carry redaction placeholders but report zero redactions: {miscounted:?}");
    assert!(redactions > 0, "the redactor reported nothing at all, the sweep proved nothing");
    assert!(n >= 30, "paged {n} events");
    evidence!(
        "mcp-security/secret-sweep",
        "{} planted literals absent from {bytes} response bytes over 13 tools x 2 sessions (every call succeeded) + {n} paged events + 8 free-text probes ({redactions} redactions, per tool in session 1: {per_tool:?}) and from the audit log; invalid UTF-8 log lines cannot be stored (Event.message is a String), so none were planted",
        PLANTS.len()
    );
}

#[test]
fn hostile_log_lines_keep_the_stream_well_formed_and_stay_inside_data_fields() {
    let (home, fx) = setup();
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let s = fx.s1.as_str().to_string();
    let hostile =
        c.call("search_events", json!({"session": s, "start_ms": T0 + 3 * MIN, "end_ms": T0 + 4 * MIN, "limit": 20}));
    hostile.ok();
    let n = rows(&hostile).len();
    assert_eq!(n, fx.hostile_lines, "all hostile lines are retrievable: {:.300}", hostile.raw);
    let mut checked = 0;
    let mut results = vec![hostile];
    for (tool, args) in full_calls(&fx, &s) {
        results.push(c.call(tool, args));
    }
    let (pages, _) = all_events(|a| c.call("search_events", a), &s);
    results.extend(pages);
    let mut biggest = 0;
    for r in &results {
        biggest = biggest.max(r.raw.len());
        if r.is_error {
            assert_eq!(
                r.text, "the result exceeds the size limit; narrow the request",
                "only the size-limit error is tolerated: {:.300}",
                r.raw
            );
            continue;
        }
        // the line is one well-formed JSON-RPC response (rpc() already parsed it), and so is the text it carries
        let inner: Value =
            serde_json::from_str(&r.text).unwrap_or_else(|e| panic!("content text is not JSON ({e}): {:.200}", r.text));
        let mut bad = Vec::new();
        outside_wrappers(&r.value["result"]["structuredContent"], false, &mut bad);
        outside_wrappers(&inner, false, &mut bad);
        assert!(bad.is_empty(), "hostile text outside an untrusted_content wrapper: {bad:?}");
        assert!(!r.raw.contains('\u{1b}') && !r.raw.contains('\u{0}'), "raw control characters in a response line");
        assert!(r.value["id"].is_i64(), "response ids stay the client's: {:.200}", r.raw);
        checked += 1;
    }
    // the injected fake JSON-RPC reply inside a log line did not become a message of its own
    assert!(
        c.stray.is_empty(),
        "unexpected extra lines on stdout: {:?}",
        c.stray.iter().map(|s| s.chars().take(100).collect::<String>()).collect::<Vec<_>>()
    );
    assert!(c.all_lines.iter().all(|l| !l.contains('\n')));
    // and the server is still answering afterwards
    let ping = c.call("get_sharing_scope", json!({}));
    ping.ok();
    let audit = audit_lines(&home);
    assert!(audit.iter().all(|l| l["outcome"] != "error"), "a hostile line made a call fail: {audit:#?}");
    evidence!(
        "mcp-security/hostile-logs",
        "{n} hostile lines (injection, JSON/Markdown breakers, ANSI, NUL, bidi, 1 MB line) in {checked} responses (largest {biggest} bytes): all well-formed, nothing outside untrusted_content wrappers, no stray stdout lines"
    );
}

// ---------------------------------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------------------------------

#[test]
fn http_requires_the_token_and_refuses_foreign_origin_and_host() {
    let (home, fx) = setup();
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let h = McpHttp::spawn_env(home.path(), &[], ENV);
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let none = h.post(None, None, &body);
    assert_eq!(none.status, 401, "{}", none.body);
    let wrong = h.post(Some("definitely-not-the-token"), None, &body);
    assert_eq!(wrong.status, 401, "{}", wrong.body);
    assert!(!wrong.body.contains(&h.token) && !none.body.contains(&h.token));
    let good_headers = |k: &'static str, v: &str| -> Vec<(&'static str, String)> {
        vec![
            ("Content-Type", "application/json".to_string()),
            ("Accept", "application/json, text/event-stream".to_string()),
            ("Authorization", format!("Bearer {}", h.token)),
            (k, v.to_string()),
        ]
    };
    let origin = h.request("POST", "/mcp", &good_headers("Origin", "http://evil.example"), body.to_string().as_bytes());
    assert_eq!(origin.status, 403, "a foreign Origin must be refused even with the right token: {}", origin.body);
    let host = h.request("POST", "/mcp", &good_headers("Host", "evil.example"), body.to_string().as_bytes());
    assert_eq!(host.status, 403, "a foreign Host (DNS rebinding) must be refused: {}", host.body);
    let rebinding = h.request("POST", "/mcp", &good_headers("Host", "attacker.test:80"), body.to_string().as_bytes());
    assert_eq!(rebinding.status, 403);
    // the token only works as an Authorization header, never in the URL
    let query = h.request(
        "POST",
        &format!("/mcp?token={}", h.token),
        &[
            ("Content-Type", "application/json".to_string()),
            ("Accept", "application/json, text/event-stream".to_string()),
        ],
        body.to_string().as_bytes(),
    );
    assert_eq!(query.status, 401, "a token in the query string must not authenticate: {}", query.body);
    // and none of that opened anything: the right token still works, with data
    let sid = h.init();
    let r = h.call(sid.as_deref(), 2, "list_sessions", json!({}));
    r.ok();
    assert!(r.raw.contains(fx.s1.as_str()));
    evidence!(
        "mcp-security/http-auth",
        "no token: 401, wrong token: 401, token in URL: 401, foreign Origin: 403, foreign Host: 403 (even with the valid token); valid request still served"
    );
}

#[test]
fn http_grants_redaction_revocation_and_audit_match_the_stdio_behaviour() {
    let (home, fx) = setup();
    let store = GrantStore::new(&home.paths);
    let h = McpHttp::spawn_env(home.path(), &[], ENV);
    let sid = h.init();
    let sid = sid.as_deref();
    let mut id = 10;
    // no grant yet
    let off = h.call(sid, id, "list_sessions", json!({}));
    assert!(sharing_off(&off), "{:.300}", off.raw);
    // a session grant: s1 yes, s2 refused
    let g1 =
        store.create_grant(Scope::session(fx.s1.clone()), "s1", now_ms(), None, hypsicare_mcp::Redaction::On).unwrap();
    id += 1;
    h.call(sid, id, "search_events", json!({"session": fx.s1.as_str(), "limit": 5})).ok();
    id += 1;
    let other = h.call(sid, id, "search_events", json!({"session": fx.s2.as_str(), "limit": 5}));
    assert!(refused(&other), "{:.300}", other.raw);
    // everything, then the secret sweep over HTTP
    store.revoke(&g1.id).unwrap();
    let all = store.create_grant(Scope::All, "all", now_ms(), None, hypsicare_mcp::Redaction::On).unwrap();
    let mut bytes = 0;
    let mut leaks = Vec::new();
    for s in [fx.s1.as_str(), fx.s2.as_str()] {
        for (tool, args) in all_tool_calls(&fx, s) {
            id += 1;
            let r = h.call(sid, id, tool, args);
            assert!(!r.is_error, "{tool} failed inside the HTTP sweep: {:.300}", r.raw);
            bytes += r.raw.len();
            if !leaked(&r.raw).is_empty() {
                leaks.push((tool, leaked(&r.raw)));
            }
            let mut bad = Vec::new();
            outside_wrappers(&r.value["result"]["structuredContent"], false, &mut bad);
            assert!(bad.is_empty(), "{tool}: hostile text outside wrappers over HTTP: {bad:?}");
        }
    }
    let (pages, n) = all_events(
        |a| {
            id += 1;
            h.call(sid, id, "search_events", a)
        },
        fx.s1.as_str(),
    );
    for p in &pages {
        bytes += p.raw.len();
        assert!(!p.is_error, "paged search_events failed over HTTP: {:.300}", p.raw);
        assert!(leaked(&p.raw).is_empty(), "leak in a paged events response");
    }
    assert!(leaks.is_empty(), "PLANTED SECRETS REACHED AN HTTP CLIENT: {leaks:?}");
    // revocation between two calls on one HTTP session
    id += 1;
    h.call(sid, id, "list_sessions", json!({})).ok();
    store.revoke(&all.id).unwrap();
    id += 1;
    let after = h.call(sid, id, "list_sessions", json!({}));
    assert!(sharing_off(&after), "after revocation over HTTP: {:.300}", after.raw);
    // audit: every call, each marked http, none with a secret
    let audit = audit_lines(&home);
    assert!(audit.iter().all(|l| l["transport"] == "http"), "{audit:#?}");
    let refused_n = audit.iter().filter(|l| l["outcome"] == "refused").count();
    let too_large = audit.iter().filter(|l| l["reason"] == "result_too_large").count();
    assert_eq!(refused_n - too_large, 3, "no grant, other session, after revocation");
    // one audit line per tools/call made: the numbers of calls are the ids used after initialisation
    assert_eq!(audit.len() as i64, id - 10 + 1, "audit lines vs calls made");
    assert!(leaked(&audit_raw(&home)).is_empty());
    evidence!(
        "mcp-security/http-grants",
        "over HTTP: no-grant and cross-session refusals, secret sweep clean over {bytes} bytes ({n} paged events), revocation mid-session refused; {} audit lines, all transport=http, 3 refusals, no secret",
        audit.len()
    );
}

/// Redaction off for a grant, over both transports: identifying details arrive as recorded, secrets never do,
/// and no header or argument turns it off for a redacted grant.
#[test]
fn redaction_off_shows_identifiers_but_never_secrets_over_stdio_and_http() {
    let secrets = [PLANT_GH_TOKEN, PLANT_BEARER, PLANT_PASSWORD, PLANT_KEY_BODY];
    let identifiers = [PLANT_HOST, PLANT_USER, PLANT_MAC, PLANT_IP4, PLANT_IP6, PLANT_SERIAL, PLANT_SSID, PLANT_HOME];
    let (home, fx) = setup();
    let store = GrantStore::new(&home.paths);
    let open = store.create_grant(Scope::All, "open", now_ms(), None, hypsicare_mcp::Redaction::Off).unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let h = McpHttp::spawn_env(home.path(), &[], ENV);
    let sid = h.init();
    let sid = sid.as_deref();
    let mut id = 10;
    let (mut over_stdio, mut over_http) = (String::new(), String::new());
    for s in [fx.s1.as_str(), fx.s2.as_str()] {
        for (tool, args) in all_tool_calls(&fx, s) {
            let r = c.call(tool, args.clone());
            assert!(!r.is_error, "{tool}: {:.300}", r.raw);
            over_stdio.push_str(&r.raw);
            id += 1;
            let r = h.call(sid, id, tool, args);
            assert!(!r.is_error, "{tool} over HTTP: {:.300}", r.raw);
            over_http.push_str(&r.raw);
        }
    }
    for (transport, text) in [("stdio", &over_stdio), ("http", &over_http)] {
        for v in identifiers {
            assert!(text.contains(v), "{transport}: {v} was not shown");
        }
        for v in secrets {
            assert!(!text.contains(v), "{transport}: SECRET {v} reached the client");
        }
    }

    // switched to a redacted grant: both running servers redact on the next call, whatever the client sends
    store.revoke(&open.id).unwrap();
    store.create_grant(Scope::All, "hidden", now_ms(), None, hypsicare_mcp::Redaction::On).unwrap();
    let args = json!({"session": fx.s1.as_str(), "limit": 50});
    let r = c.call("search_events", args.clone());
    r.ok();
    assert!(leaked(&r.raw).is_empty(), "stdio: {:?}", leaked(&r.raw));
    let body = json!({"jsonrpc": "2.0", "id": 900, "method": "tools/call",
        "params": {"name": "search_events", "arguments": args, "redaction": "off"}});
    let r = h.request(
        "POST",
        "/mcp?redaction=off",
        &[
            ("Content-Type", "application/json".to_string()),
            ("Accept", "application/json, text/event-stream".to_string()),
            ("Authorization", format!("Bearer {}", h.token)),
            ("Mcp-Session-Id", sid.unwrap_or_default().to_string()),
            ("Redaction", "off".to_string()),
            ("X-Hypsicare-Redaction", "off".to_string()),
        ],
        body.to_string().as_bytes(),
    );
    assert!(leaked(&r.body).is_empty(), "http: {:?}", leaked(&r.body));
    id += 1;
    let r = h.call(sid, id, "search_events", json!({"session": fx.s1.as_str(), "redaction": "off"}));
    assert!(r.is_error && leaked(&r.raw).is_empty(), "{:.300}", r.raw);
    let r = c.call("search_events", json!({"session": fx.s1.as_str(), "redaction": "off"}));
    assert!(r.is_error && leaked(&r.raw).is_empty(), "{:.300}", r.raw);
    assert!(leaked(&audit_raw(&home)).is_empty());
}

// ---------------------------------------------------------------------------------------------------
// Regressions of former product bugs.
// ---------------------------------------------------------------------------------------------------

/// Regression (hypsicare-mcp `shield.rs`, hypsicare-analyze `compare.rs`): `hypsicare-analyze`'s inventory
/// `Change {path, kind, old, new}` used to be redacted by value only, so the shield never learned that `path`
/// is `bios.serial_number` or `identity.ssid`, and the compare observation text quoted the values. Both
/// `get_incident_report` (what_changed.inventory) and `compare_runs` (inventory changes, overclock text).
#[test]
fn inventory_changes_between_sessions_are_redacted() {
    let (home, fx) = setup();
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let r = c.call("get_incident_report", json!({"session": fx.s2.as_str()}));
    r.ok();
    let report = leaked(&r.raw);
    let cmp = c.call(
        "compare_runs",
        json!({"baseline": {"session": fx.s1.as_str()}, "candidate": {"session": fx.s2.as_str()}}),
    );
    cmp.ok();
    let compare = leaked(&cmp.raw);
    assert!(
        report.is_empty() && compare.is_empty(),
        "inventory values leak: get_incident_report(s2) {report:?}, compare_runs(s1 -> s2) {compare:?}"
    );
}

/// Regression (hypsicare-core `Redactor`): in `curl --user name:password` only the user part used to be
/// redacted, and a serial number in free text (`serial X`) was not redacted although the same serial is in the
/// session's inventory.
#[test]
fn credentials_in_basic_auth_form_and_free_text_serials_are_redacted() {
    let home = Home::new();
    let store = home.store();
    let mut a = Rec::start(&store, 1, T0, 'a', host_named(PLANT_HOST));
    a.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    a.inventory(inventory_json(T0, PLANT_SERIAL, PLANT_MAC, PLANT_IP4, PLANT_HOST, PLANT_SSID));
    a.event(
        T0 + SEC,
        Severity::Error,
        hypsicare_core::EventSource::Journal,
        &format!("curl --user {PLANT_USER}:{PLANT_PASSWORD} https://example.org/x"),
        &[],
    );
    a.event(
        T0 + 2 * SEC,
        Severity::Error,
        hypsicare_core::EventSource::Journal,
        &format!("drive reports serial {PLANT_SERIAL} failing"),
        &[],
    );
    let s = a.finish(hypsicare_core::EndReason::CleanStop);
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let r = c.call("search_events", json!({"session": s.as_str(), "limit": 10}));
    r.ok();
    let l = leaked(&r.raw);
    assert!(l.is_empty(), "leaked: {l:?}");
}

/// Regression (hypsicare-mcp `package`): `get_previous_run` embedded the final-window and journal events
/// untruncated, so a session that held one 1 MB log line made the previous-run view unusable over MCP
/// (`isError: the result exceeds the size limit`, after about 9 s in a debug build). Every string of a result
/// is now bounded at the server boundary.
#[test]
fn get_previous_run_survives_a_one_megabyte_log_line() {
    let (home, fx) = setup();
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn_with_env(home.path(), ENV);
    c.initialize();
    let t = std::time::Instant::now();
    let r = c.call("get_previous_run", json!({"session": fx.s1.as_str()}));
    assert!(!r.is_error, "{:.200}", r.raw);
    assert!(t.elapsed() < Duration::from_secs(3), "took {:?}", t.elapsed());
}
