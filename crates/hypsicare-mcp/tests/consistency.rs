//! The Markdown export, the analysis layer and the MCP tools must tell the same story about one session.
#![allow(missing_docs, clippy::unwrap_used)]
mod common;
use common::*;
use hypsicare_analyze::Scope;
use hypsicare_report::{ExportRequest, ExportScope};
use serde_json::json;

#[test]
fn report_preview_counts_agree_with_mcp_tool_results() {
    let env = Env::new();
    let fx = build_fixture(&env.store);
    env.grant(Scope::session(fx.s1.clone()));
    let mut c = Client::ready(&env);
    let s1 = fx.s1.as_str();

    let preview =
        hypsicare_report::preview(&env.store, &ExportRequest::new(ExportScope::of(Scope::session(fx.s1.clone()))))
            .unwrap();

    assert!(
        preview.counts.events > 30 && preview.counts.tests >= 1 && preview.counts.metric_series >= 3,
        "{:?}",
        preview.counts
    );
    let ev = c.call("search_events", json!({"session": s1, "count_total": true, "limit": 1}));
    ev.ok();
    assert_eq!(ev.data["total_matches"].as_u64().unwrap(), preview.counts.events, "event rows");
    let tests = c.call("list_test_results", json!({"session": s1}));
    tests.ok();
    assert_eq!(tests.data["tests"].as_array().unwrap().len() as u64, preview.counts.tests, "test runs");
    let boots = c.call("list_boots", json!({}));
    boots.ok();
    assert_eq!(boots.data["boots"].as_array().unwrap().len() as u64, preview.counts.boots, "boots");
    let sessions = c.call("list_sessions", json!({}));
    sessions.ok();
    assert_eq!(sessions.data["total"].as_u64().unwrap(), preview.counts.sessions, "sessions");
    let metrics = c.call("list_metrics", json!({"session": s1}));
    metrics.ok();
    assert_eq!(metrics.data["metrics"].as_array().unwrap().len() as u64, preview.counts.metric_series, "metric series");
}
