//! Authorization: grants, scopes, revocation, expiry, cursor replay, audit.
#![allow(missing_docs, unreachable_pub, clippy::unwrap_used)]

mod common;

use common::{Client, Env, Fixture, MIN, T0, build_fixture};
use hypsicare_analyze::Scope;
use hypsicare_analyze::scope::ViewFilter;
use hypsicare_core::{EventFilter, MetricId, Severity, TimeRange};
use hypsicare_mcp::{AuditLog, GrantStore, grants};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::Ordering;

const REFUSAL: &str = "not found, or not covered by the current sharing grants";

fn setup() -> (Env, Fixture) {
    let env = Env::new();
    let fx = build_fixture(&env.store);
    (env, fx)
}

fn every_tool(fx: &Fixture) -> Vec<(&'static str, Value)> {
    let s1 = fx.s1.as_str();
    vec![
        ("get_sharing_scope", json!({})),
        ("list_sessions", json!({})),
        ("list_boots", json!({})),
        ("list_metrics", json!({"session": s1})),
        ("get_metric_series", json!({"session": s1, "metric": "cpu.total.util"})),
        ("get_inventory", json!({"session": s1})),
        ("search_events", json!({"session": s1})),
        ("list_test_results", json!({"session": s1})),
        ("get_test_result", json!({"session": s1, "run": fx.run1.0})),
        ("compare_runs", json!({"baseline": {"session": s1}, "candidate": {"session": s1}})),
        ("get_incident_timeline", json!({"session": s1})),
        ("get_incident_report", json!({"session": s1})),
        ("get_previous_run", json!({})),
    ]
}

#[test]
fn without_a_grant_every_tool_refuses_and_says_how_to_enable_sharing() {
    let (env, fx) = setup();
    let mut c = Client::ready(&env);
    for (tool, args) in every_tool(&fx) {
        let r = c.call(tool, args);
        assert!(r.is_error, "{tool} must refuse");
        assert!(r.text.contains("Sharing is off") && r.text.contains("Hypsicare > AI access"), "{tool}: {}", r.text);
        assert!(r.envelope.is_null(), "no data with a refusal");
    }
    let lines = env.audit_lines();
    assert_eq!(lines.len(), 13);
    assert!(lines.iter().all(|l| l["outcome"] == "refused"
        && l["reason"] == "sharing_off"
        && l["rows"] == 0
        && l["grants"] == json!([])));
}

#[test]
fn unusable_sharing_files_mean_sharing_is_off() {
    let (env, fx) = setup();
    let path = env.paths.sharing_file();
    let mut c = Client::ready(&env);
    for body in ["{not json", "[]", r#"{"version":2,"grants":[]}"#, r#"{"grants":[]}"#, ""] {
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let r = c.call("list_sessions", json!({}));
        assert!(r.is_error && r.text.contains("Sharing is off"), "{body}: {}", r.text);
        assert!(r.text.contains("not usable"), "{}", r.text);
    }
    // A valid file that anyone in the group may write is not trusted.
    std::fs::remove_file(&path).unwrap();
    env.grant(Scope::All);
    assert!(!c.call("list_sessions", json!({})).is_error);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).unwrap();
    let r = c.call("list_sessions", json!({}));
    assert!(r.is_error && r.text.contains("writable by group or others"), "{}", r.text);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!c.call("list_sessions", json!({})).is_error);
    let _ = fx;
}

#[test]
fn grants_this_build_cannot_read_are_ignored_not_widened() {
    let (env, _fx) = setup();
    let id = env.grant(Scope::All);
    let path = env.paths.sharing_file();
    let mut v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    // A newer version's grant: unknown scope shape and an unknown extra field.
    v["grants"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "g-new", "scope": {"Everything": {}}, "created_ms": 1, "expires_ms": null, "label": "x"}));
    v["grants"].as_array_mut().unwrap().push(
        json!({"id": "g-new2", "scope": "All", "created_ms": 1, "expires_ms": null, "label": "x", "future_field": 1}),
    );
    v["grants"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "bad id!", "scope": "All", "created_ms": 1, "expires_ms": null, "label": "x"}));
    std::fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let file = GrantStore::new(&env.paths).load().unwrap();
    assert_eq!(file.grants.len(), 1);
    assert_eq!(file.rejected.len(), 3);
    let mut c = Client::ready(&env);
    let r = c.call("get_sharing_scope", json!({}));
    r.ok();
    assert_eq!(r.data["grants"].as_array().unwrap().len(), 1);
    assert_eq!(r.data["grants"][0]["id"], id);
    assert_eq!(r.data["unreadable_grant_entries"], 3);
}

#[test]
fn a_session_grant_cannot_read_another_session_by_any_route() {
    let (env, fx) = setup();
    env.grant(Scope::session(fx.s1.clone()));
    let mut c = Client::ready(&env);
    let s2 = fx.s2.as_str();
    let ghost = "20200101T000000Z-deadbeef";
    let attempts: Vec<(&str, Value)> = vec![
        ("list_metrics", json!({"session": s2})),
        ("get_metric_series", json!({"session": s2, "metric": "gpu.0.temp"})),
        ("get_inventory", json!({"session": s2})),
        ("search_events", json!({"session": s2})),
        ("list_test_results", json!({"session": s2})),
        ("get_test_result", json!({"session": s2, "run": fx.run2.0})),
        ("get_incident_timeline", json!({"session": s2})),
        ("get_incident_report", json!({"session": s2})),
        ("get_previous_run", json!({"session": s2})),
        ("compare_runs", json!({"baseline": {"session": fx.s1.as_str()}, "candidate": {"session": s2}})),
        ("compare_runs", json!({"baseline": {"session": s2}, "candidate": {"session": fx.s1.as_str()}})),
        (
            "compare_runs",
            json!({"baseline": {"session": s2, "run": fx.run2.0}, "candidate": {"session": s2, "run": fx.run2.0}}),
        ),
    ];
    for (tool, args) in attempts {
        let r = c.call(tool, args.clone());
        assert!(r.is_error, "{tool} {args} must be refused: {}", r.raw);
        assert_eq!(r.text, REFUSAL, "{tool}");
        // A session that does not exist at all is refused with the very same words.
        let mut ghosted = args.to_string().replace(s2, ghost);
        ghosted = ghosted.replace(&fx.run2.0, "no-such-run");
        let g = c.call(tool, serde_json::from_str(&ghosted).unwrap());
        assert_eq!(g.text, r.text, "{tool}: existence must not be revealed");
    }
    // What is visible.
    let s = c.call("list_sessions", json!({}));
    assert_eq!(s.data["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(s.data["sessions"][0]["id"], fx.s1.as_str());
    let b = c.call("list_boots", json!({}));
    assert_eq!(b.data["boots"].as_array().unwrap().len(), 1);
    assert_eq!(b.data["boots"][0]["boot_id"], "a".repeat(32));
    // The default session is the shared one; "previous run" cannot find the unshared unterminated one.
    assert_eq!(c.call("list_metrics", json!({})).data["session"], fx.s1.as_str());
    let p = c.call("get_previous_run", json!({}));
    assert!(p.is_error && !p.text.contains(s2), "{}", p.text);
    // Events of s1 are readable and carry no s2 data.
    let e = c.call("search_events", json!({"session": fx.s1.as_str(), "limit": 200}));
    e.ok();
    assert!(!e.raw.to_string().contains(s2));
    // Searching by the other session's boot id finds nothing.
    let by_boot = c.call("search_events", json!({"session": fx.s1.as_str(), "boot": "b".repeat(32)}));
    assert!(by_boot.data["events"].as_array().unwrap().is_empty());
}

#[test]
fn cursors_from_a_wider_scope_are_refused_under_a_narrower_one() {
    let (env, fx) = setup();
    let all = env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let ev = c.call("search_events", json!({"session": fx.s1.as_str(), "limit": 3}));
    let ev_cursor = ev.envelope["next_cursor"].as_str().unwrap().to_string();
    let sess = c.call("list_sessions", json!({"limit": 1}));
    let sess_cursor = sess.envelope["next_cursor"].as_str().unwrap().to_string();
    let metrics = c.call("list_metrics", json!({"session": fx.s1.as_str(), "limit": 1}));
    let m_cursor = metrics.envelope["next_cursor"].as_str().unwrap().to_string();
    // Narrow the sharing within the same connection.
    env.grants().revoke(&all).unwrap();
    env.grant(Scope::session(fx.s1.clone()));
    for (tool, args) in [
        ("search_events", json!({"session": fx.s1.as_str(), "limit": 3, "cursor": ev_cursor})),
        ("list_sessions", json!({"limit": 1, "cursor": sess_cursor})),
        ("list_metrics", json!({"session": fx.s1.as_str(), "limit": 1, "cursor": m_cursor})),
    ] {
        let r = c.call(tool, args);
        assert!(r.is_error && r.text.contains("cursor is not valid"), "{tool}: {}", r.text);
    }
    // A cursor from a session the grant cannot see is refused as "not shared", not as a bad cursor.
    let r = c.call("search_events", json!({"session": fx.s2.as_str(), "cursor": ev_cursor}));
    assert_eq!(r.text, REFUSAL);
}

fn view_scope(fx: &Fixture) -> Scope {
    Scope::view(
        fx.s1.clone(),
        TimeRange::new(T0, T0 + MIN),
        &EventFilter { min_severity: Some(Severity::Error), ..EventFilter::any() },
        vec![MetricId::new("cpu.total.util")],
    )
}

#[test]
fn a_current_view_grant_is_limited_to_its_range_filter_and_metrics() {
    let (env, fx) = setup();
    env.grant(view_scope(&fx));
    let mut c = Client::ready(&env);
    let s1 = fx.s1.as_str();

    // Events: only errors inside the minute, even when the request asks for more.
    let wide = c.call(
        "search_events",
        json!({"session": s1, "limit": 200, "start_ms": T0 - 10 * MIN, "end_ms": T0 + 60 * MIN, "count_total": true}),
    );
    wide.ok();
    let events = wide.data["events"].as_array().unwrap();
    assert!(!events.is_empty());
    for e in events {
        let ms = e["event"]["ts"]["wall_ms"].as_i64().unwrap();
        assert!((T0..T0 + MIN).contains(&ms), "event at {ms} is outside the view");
        assert!(matches!(e["event"]["severity"].as_str().unwrap(), "Error" | "Critical" | "Alert" | "Emergency"));
    }
    assert_eq!(wide.data["range_clamped"], true);
    assert_eq!(wide.data["total_matches"], events.len());
    let none = c.call("search_events", json!({"session": s1, "text": "Xid 79"}));
    assert!(none.data["events"].as_array().unwrap().is_empty(), "the Xid event at +2 min is outside the view");
    let info = c.call("search_events", json!({"session": s1, "max_severity_ignored": 1}));
    assert!(info.is_protocol_error());
    let all_levels = c.call("search_events", json!({"session": s1, "min_severity": "debug", "limit": 200}));
    assert!(all_levels.data["events"].as_array().unwrap().iter().all(|e| e["event"]["severity"] != "Info"));

    // Metrics: only the listed one, only inside the range.
    let list = c.call("list_metrics", json!({"session": s1}));
    let ids: Vec<&str> = list.data["metrics"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["cpu.total.util"]);
    let gpu = c.call("get_metric_series", json!({"session": s1, "metric": "gpu.0.temp"}));
    assert_eq!(gpu.text, REFUSAL);
    let cpu = c.call(
        "get_metric_series",
        json!({"session": s1, "metric": "cpu.total.util", "start_ms": T0 - MIN, "end_ms": T0 + 30 * MIN}),
    );
    cpu.ok();
    assert_eq!(cpu.data["clamped"], true);
    assert_eq!(cpu.data["range"]["start_ms"], T0);
    assert_eq!(cpu.data["range"]["end_ms"], T0 + MIN);
    let outside = c.call(
        "get_metric_series",
        json!({"session": s1, "metric": "cpu.total.util", "start_ms": T0 + 10 * MIN, "end_ms": T0 + 11 * MIN}),
    );
    assert!(outside.is_error);

    // Tests: a run that straddles the view's end is withheld, not clipped.
    let tests = c.call("list_test_results", json!({"session": s1}));
    assert_eq!(tests.data["tests"].as_array().unwrap().len(), 0);
    assert!(tests.data.get("withheld_by_view").is_none(), "how many runs the view hides is not disclosed");
    assert_eq!(tests.data["view_restricted"], true);
    assert_eq!(c.call("get_test_result", json!({"session": s1, "run": fx.run1.0})).text, REFUSAL);

    // Analyses run under the same scope and name nothing outside it.
    let t = c.call(
        "get_incident_timeline",
        json!({"session": s1, "metrics": ["cpu.total.util", "gpu.0.temp", "no.such.metric"]}),
    );
    t.ok();
    let lanes = t.data["lanes"]["metrics"].as_array().unwrap();
    let lane = |name: &str| {
        lanes.iter().find(|l| l["metric"] == name).unwrap_or_else(|| panic!("no lane for {name}: {lanes:?}"))
    };
    assert!(lane("cpu.total.util")["series"].get("Value").is_some(), "the shared metric is drawn");
    // The metric outside the view has no data lane, and its lane is indistinguishable from one for a metric
    // that does not exist at all: the refusal does not reveal that `gpu.0.temp` is recorded.
    assert!(lane("gpu.0.temp")["series"].get("Value").is_none(), "{:?}", lane("gpu.0.temp"));
    assert_eq!(lane("gpu.0.temp")["series"], lane("no.such.metric")["series"]);
    let other = c.call("get_incident_timeline", json!({"session": fx.s2.as_str()}));
    assert_eq!(other.text, REFUSAL);

    // Nothing outside the view appears in any tool's answer: not the other metrics, not the later events.
    let mut extra = every_tool(&fx);
    extra.push(("get_incident_report", json!({"session": s1, "incident_ms": T0 + 2 * MIN, "before_minutes": 30})));
    extra.push(("get_incident_timeline", json!({"session": s1, "start_ms": T0, "end_ms": T0 + 10 * MIN})));
    extra.push(("get_previous_run", json!({"session": s1})));
    for (tool, args) in extra {
        let r = c.call(tool, args);
        let raw = r.raw.to_string();
        for forbidden in ["gpu.0.temp", "mem.used", "Xid 79", "fallen off the bus", "run-"] {
            assert!(!raw.contains(forbidden), "{tool} leaked `{forbidden}` outside the view: {raw}");
        }
    }

    let scope = c.call("get_sharing_scope", json!({}));
    scope.ok();
    assert_eq!(scope.data["grants"][0]["kind"], "current_view");
    assert_eq!(scope.data["readable"]["sessions"][0], s1);
    let _ = ViewFilter::default();
}

#[test]
fn revocation_takes_effect_on_the_very_next_call_of_the_same_connection() {
    let (env, fx) = setup();
    let id = env.grant(Scope::All);
    let mut c = Client::ready(&env);
    assert!(!c.call("search_events", json!({"session": fx.s1.as_str()})).is_error);
    assert!(env.grants().revoke(&id).unwrap());
    let r = c.call("search_events", json!({"session": fx.s1.as_str()}));
    assert!(r.is_error && r.text.contains("Sharing is off"));
    // A fresh grant switches it back on without a new connection.
    env.grant(Scope::session(fx.s1.clone()));
    assert!(!c.call("search_events", json!({"session": fx.s1.as_str()})).is_error);
    assert_eq!(c.call("search_events", json!({"session": fx.s2.as_str()})).text, REFUSAL);
    // Revoking is idempotent and an unknown id is an error.
    assert!(!env.grants().revoke(&id).unwrap());
    assert!(env.grants().revoke("g-unknown").is_err());
}

#[test]
fn expiry_is_honoured_with_the_injected_clock() {
    let (env, fx) = setup();
    let now = env.now.load(Ordering::SeqCst);
    env.grants().create_grant(Scope::All, "short", now, Some(now + 1000), hypsicare_mcp::Redaction::On).unwrap();
    let mut c = Client::ready(&env);
    assert!(!c.call("list_sessions", json!({})).is_error);
    env.now.store(now + 999, Ordering::SeqCst);
    assert!(!c.call("list_sessions", json!({})).is_error);
    env.now.store(now + 1000, Ordering::SeqCst);
    let r = c.call("list_sessions", json!({}));
    assert!(r.is_error && r.text.contains("Sharing is off"), "expiry instant is exclusive");
    env.now.store(now + 10_000_000, Ordering::SeqCst);
    assert!(c.call("get_incident_report", json!({"session": fx.s1.as_str()})).is_error);
    assert!(env.grants().create_grant(Scope::All, "past", now, Some(now), hypsicare_mcp::Redaction::On).is_err());
}

#[test]
fn several_grants_combine_as_a_union_without_widening_views() {
    let (env, fx) = setup();
    env.grant(Scope::session(fx.s1.clone()));
    env.grant(Scope::session(fx.s2.clone()));
    let mut c = Client::ready(&env);
    let s = c.call("list_sessions", json!({}));
    assert_eq!(s.data["total"], 2);
    assert!(!c.call("search_events", json!({"session": fx.s2.as_str()})).is_error);
    assert_eq!(c.call("list_boots", json!({})).data["total"], 2);
    // Two sessions that are each granted as a whole can be compared with each other.
    c.call("compare_runs", json!({"baseline": {"session": fx.s1.as_str()}, "candidate": {"session": fx.s2.as_str()}}))
        .ok();
    // Same-session comparison works.
    c.call("compare_runs", json!({"baseline": {"session": fx.s1.as_str(), "run": fx.run1.0}, "candidate": {"session": fx.s1.as_str(), "run": fx.run1.0}})).ok();
    // The unterminated session is found without naming it.
    assert_eq!(c.call("get_previous_run", json!({})).data["session"], fx.s2.as_str());
    // All beats everything.
    env.grant(Scope::All);
    c.call("compare_runs", json!({"baseline": {"session": fx.s1.as_str()}, "candidate": {"session": fx.s2.as_str()}}))
        .ok();

    // A whole-session grant dominates a view of the same session; two different views are not merged.
    let env2 = Env::new();
    let fx2 = build_fixture(&env2.store);
    env2.grant(view_scope(&fx2));
    let other = Scope::view(
        fx2.s1.clone(),
        TimeRange::new(T0 + MIN, T0 + 2 * MIN),
        &EventFilter::any(),
        vec![MetricId::new("gpu.0.temp")],
    );
    env2.now.fetch_add(5, Ordering::SeqCst);
    let newer = env2
        .grants()
        .create_grant(other, "newer", env2.now.load(Ordering::SeqCst), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c2 = Client::ready(&env2);
    let r = c2.call("get_sharing_scope", json!({}));
    r.ok();
    assert_eq!(r.data["ignored_overlapping_views"].as_array().unwrap().len(), 1);
    let ids: Vec<&str> = c2.call("list_metrics", json!({})).data["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .map(|s| Box::leak(s.into_boxed_str()) as &str)
        .collect();
    assert_eq!(ids, ["gpu.0.temp"], "the newest view ({}) is the one used", newer.id);
    env2.grant(Scope::session(fx2.s1.clone()));
    let r = c2.call("get_sharing_scope", json!({}));
    assert_eq!(r.data["ignored_overlapping_views"].as_array().unwrap().len(), 0);
    assert_eq!(c2.call("list_metrics", json!({})).data["total"], 3);
}

#[test]
fn grants_api_roundtrip_modes_and_pruning() {
    let env = Env::new();
    let store = env.grants();
    assert!(store.load().unwrap().grants.is_empty(), "a missing file means sharing is off");
    let a = store.create_grant(Scope::All, "debugging\nthe freeze", 1000, None, hypsicare_mcp::Redaction::On).unwrap();
    let b = store
        .create_grant(Scope::session(common::sid(1)), "short", 1000, Some(2000), hypsicare_mcp::Redaction::On)
        .unwrap();
    assert!(a.id.starts_with("g-") && a.id != b.id);
    assert_eq!(a.label, "debuggingthe freeze", "control characters are dropped from labels");
    let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let names: Vec<String> = std::fs::read_dir(store.path().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    let listed = store.list().unwrap();
    assert_eq!(listed.len(), 2);
    let file = store.load().unwrap();
    assert_eq!(file.active(1500).len(), 2);
    assert_eq!(file.active(2000).len(), 1);
    assert!(store.revoke(&a.id).unwrap());
    assert_eq!(store.load().unwrap().active(1500).len(), 1);
    assert_eq!(store.prune(2500).unwrap(), 2, "revoked and expired are removed");
    assert_eq!(store.prune(2500).unwrap(), 0);
    assert!(store.list().unwrap().is_empty());
    let decoded = grants::decode(br#"{"version":1,"grants":[]}"#).unwrap();
    assert!(decoded.grants.is_empty());
}

#[test]
fn audit_lines_for_success_and_refusal_without_secrets() {
    let (env, fx) = setup();
    let id = env.grant(Scope::session(fx.s1.clone()));
    let mut c = Client::ready(&env);
    c.call("search_events", json!({"session": fx.s1.as_str(), "text": common::PLANT_TOKEN, "limit": 5}));
    c.call("list_metrics", json!({"session": fx.s2.as_str()}));
    c.call("nonexistent_tool", json!({}));
    c.call("search_events", json!({"limit": "x"}));
    let lines = env.audit_lines();
    assert_eq!(lines.len(), 4);
    let ok = &lines[0];
    assert_eq!(ok["tool"], "search_events");
    assert_eq!(ok["outcome"], "ok");
    assert_eq!(ok["transport"], "stdio");
    assert_eq!(ok["client_name"], "test-client");
    assert_eq!(ok["client_version"], "1.2.3");
    assert_eq!(ok["grants"], json!([id]));
    assert_eq!(ok["args"]["limit"], "number");
    assert_eq!(ok["args"]["session"], "string(25)");
    assert!(ok["args"]["text"].as_str().unwrap().starts_with("string("));
    assert!(ok["bytes"].as_u64().unwrap() > 0 && ok["time_ms"].as_i64().unwrap() > 0);
    assert!(ok.get("duration_ms").is_some() && ok.get("redactions").is_some() && ok.get("rows").is_some());
    assert_eq!(lines[1]["outcome"], "refused");
    assert_eq!(lines[1]["reason"], "not_found_or_not_shared");
    assert_eq!(lines[2]["tool"], "<unknown>");
    assert_eq!(lines[3]["reason"], "invalid_arguments");
    let raw = std::fs::read_to_string(env.paths.mcp_audit_log()).unwrap();
    assert!(!raw.contains(common::PLANT_TOKEN) && !raw.contains(common::PLANT_HOST));
    assert_eq!(std::fs::metadata(env.paths.mcp_audit_log()).unwrap().permissions().mode() & 0o777, 0o600);
    // The reader API returns newest first.
    let recent = AuditLog::new(env.paths.mcp_audit_log()).read_recent(2);
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].reason.as_deref(), Some("invalid_arguments"));
}

#[test]
fn audit_log_rotates_by_size_and_hostile_client_names_are_sanitised() {
    let (env, fx) = setup();
    env.grant(Scope::All);
    let mut cfg = env.config();
    cfg.audit_max_bytes = 2048;
    let server = hypsicare_mcp::McpServer::new(&env.paths, cfg);
    let mut c = Client::new(server.connection(hypsicare_mcp::Transport::Http));
    let r = c.rpc(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "clientInfo": {"name": format!("evil\u{1b}[31m {}\n{}", common::PLANT_TOKEN, "n".repeat(500)), "version": 7}}),
    );
    assert!(r["result"].is_object());
    for _ in 0..40 {
        c.call("list_sessions", json!({}));
    }
    let dir = env.paths.state_dir();
    let rotated = dir.join("mcp-audit.jsonl.1");
    assert!(rotated.exists(), "rotation must have happened");
    assert!(std::fs::metadata(env.paths.mcp_audit_log()).unwrap().len() <= 2048 + 1024);
    let first = env.audit_lines()[0].clone();
    assert_eq!(first["transport"], "http");
    let name = first["client_name"].as_str().unwrap();
    assert!(name.chars().count() <= 64 && !name.contains('\u{1b}') && !name.contains(common::PLANT_TOKEN), "{name}");
    assert!(first["client_version"].is_null());
    let all = AuditLog::new(env.paths.mcp_audit_log()).with_max_bytes(2048).read_recent(1000);
    assert!(all.len() > 10);
    let _ = fx;
}

#[test]
fn a_call_is_refused_when_its_audit_line_cannot_be_written() {
    let (env, fx) = setup();
    env.grant(Scope::All);
    // A directory where the log file should be.
    std::fs::create_dir_all(env.paths.mcp_audit_log()).unwrap();
    let mut c = Client::ready(&env);
    let r = c.call("search_events", json!({"session": fx.s1.as_str()}));
    assert!(r.is_error && r.text.contains("audit log could not be written"), "{}", r.raw);
    assert!(!r.raw.to_string().contains("event number"), "no data when the call cannot be recorded");
}
