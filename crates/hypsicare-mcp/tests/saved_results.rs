//! Results saved without a recording (`<data>/results/`) must be visible to AI access exactly as the Results
//! view shows them ("the GUI, MCP and export always agree").
#![allow(missing_docs, clippy::unwrap_used)]
mod common;
use common::*;
use hypsicare_analyze::Scope;
use hypsicare_core::EndReason;
use hypsicare_store::Store;
use serde_json::json;

#[test]
fn a_result_saved_outside_any_recording_is_visible_to_mcp() {
    let env = Env::new();
    // One recorded session and, separately, one saved result written the way the app saves finished tests.
    let mut rec = Rec::start(&env.store, 1, T0, 'a');
    rec.clean_test(T0 + SEC, T0 + 2 * SEC);
    let recorded = rec.finish(EndReason::CleanStop);
    let saved_store = Store::at(env.paths.results_dir());
    let mut saved = Rec::start(&saved_store, 2, T0 + 5 * MIN, 'a');
    saved.clean_test(T0 + 5 * MIN + SEC, T0 + 5 * MIN + 2 * SEC);
    let saved = saved.finish(EndReason::CleanStop);

    // A grant for the saved result alone reads it.
    env.grant(Scope::session(saved.clone()));
    let mut c = Client::ready(&env);
    let tests = c.call("list_test_results", json!({"session": saved.as_str()}));
    tests.ok();
    assert_eq!(tests.data["tests"].as_array().unwrap().len(), 1, "{}", tests.data);

    // An "everything retained" grant sees the recorded session and the saved result.
    let env2 = Env::new();
    let mut rec = Rec::start(&env2.store, 1, T0, 'a');
    rec.clean_test(T0 + SEC, T0 + 2 * SEC);
    rec.finish(EndReason::CleanStop);
    let mut saved = Rec::start(&Store::at(env2.paths.results_dir()), 2, T0 + 5 * MIN, 'a');
    saved.clean_test(T0 + 5 * MIN + SEC, T0 + 5 * MIN + 2 * SEC);
    saved.finish(EndReason::CleanStop);
    env2.grant(Scope::All);
    let mut c = Client::ready(&env2);
    let sessions = c.call("list_sessions", json!({}));
    sessions.ok();
    assert_eq!(sessions.data["total"].as_u64().unwrap(), 2, "{}", sessions.data);
    let _ = recorded;

    // Export over the same combined store counts the saved result too (what the app must hand to export).
    let combined = Store::with_saved_results(&env2.paths);
    let preview = hypsicare_report::preview(
        &combined,
        &hypsicare_report::ExportRequest::new(hypsicare_report::ExportScope::of(Scope::All)),
    )
    .unwrap();
    assert_eq!(preview.counts.sessions, 2, "{:?}", preview.counts);
    assert_eq!(preview.counts.tests, 2, "{:?}", preview.counts);
    let recorded_only = hypsicare_report::preview(
        &env2.store,
        &hypsicare_report::ExportRequest::new(hypsicare_report::ExportScope::of(Scope::All)),
    )
    .unwrap();
    assert_eq!(recorded_only.counts.tests, 1, "the recorded-only store is what hid the saved result");
}
