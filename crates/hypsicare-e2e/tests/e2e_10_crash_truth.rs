//! CRITERION: "A crash is claimed only with positive evidence, and a claim that later records contradict is not
//! made; the default incident report looks at the end of the recording, wherever the metrics stopped."
//!
//! Evidence (regression tests of the independent crash-truthfulness gate, blockers 1 and 2):
//!
//! * A kernel RCU stall that the system survived (the same boot logs on, shuts down in an orderly way hours later,
//!   and the next boot appears) must never be reported as "Evidence of a crash, Verified", by the analysis the GUI
//!   uses (system journal injected), by the MCP `get_previous_run` tool and by the Markdown export (store only).
//! * A recording whose metrics stop 30 minutes before it ends (events-only degradation) and whose last minute holds
//!   a fatal machine check and a kernel panic must be reported by the default incident request, by MCP
//!   `get_incident_report` without `incident_ms` and by the Markdown export, and it must say that metrics stopped
//!   early. Run with `cargo test -p hypsicare-e2e --test e2e_10_crash_truth -- --nocapture`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_analyze::incident::{AssessmentState, IncidentRequest, build_incident};
use hypsicare_analyze::previous_run::{
    EndingClass, JournalSource, PreviousRunRequest, StaticJournal, StoreJournal, build_previous_run,
};
use hypsicare_analyze::{Query, Scope};
use hypsicare_core::{
    CancelToken, Confidence, EndReason, Event, EventOrigin, EventSource, EventTag, SessionId, Severity, Unit,
};
use hypsicare_mcp::GrantStore;
use hypsicare_report::{ExportRequest, ExportScope, Layout, RedactionPolicy, export};
use serde_json::json;

const SAMPLES_UNTIL: i64 = T0 + 20 * MIN;

fn jev(ms: i64, source: EventSource, msg: &str, tags: &[EventTag]) -> Event {
    let mut e = Event::new(ts(ms), Severity::Warning, source, msg, EventOrigin::new("journal", format!("j-{ms}")));
    e.boot_id = Some(boot('a'));
    e.tags = tags.to_vec();
    e
}

/// Boot A: samples for 20 minutes, a kernel RCU stall 30 s before the last sample, no end record; boot B starts 3 h
/// after the last sample (a later session).
fn survived_stall(home: &Home) -> (SessionId, i64) {
    let store = home.store();
    let mut a = Rec::start(&store, 1, T0, 'a', host_named("host-a"));
    a.declare(&[("cpu.total.util", Unit::Percent)]);
    let mut t = T0 + 10 * SEC;
    while t < SAMPLES_UNTIL {
        a.sample(t, &[("cpu.total.util", 30.0 + (t / SEC % 5) as f64)]);
        t += 10 * SEC;
    }
    let last = t - 10 * SEC;
    a.event(
        last - 30 * SEC,
        Severity::Error,
        EventSource::Kernel,
        "rcu: INFO: rcu_preempt detected stalls on CPUs/tasks",
        &[EventTag::Lockup],
    );
    let s1 = a.abandon();
    let mut b = Rec::start(&store, 2, last + 3 * 60 * MIN, 'b', host_named("host-a"));
    b.declare(&[("cpu.total.util", Unit::Percent)]);
    b.sample(last + 3 * 60 * MIN + 10 * SEC, &[("cpu.total.util", 5.0)]);
    b.finish(EndReason::CleanStop);
    (s1, last)
}

#[test]
fn a_survived_rcu_stall_is_not_a_verified_crash_when_the_journal_shows_a_clean_shutdown_hours_later() {
    let home = Home::new();
    let (s1, last) = survived_stall(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);
    let req = PreviousRunRequest { session: Some(s1.clone()), ..PreviousRunRequest::default() };

    // The GUI path: the system journal of boot A, which logs a clean shutdown 170 minutes later.
    let journal = StaticJournal::absent().with_boot(
        boot('a'),
        vec![
            jev(
                last - 30 * SEC,
                EventSource::Kernel,
                "rcu: INFO: rcu_preempt detected stalls on CPUs/tasks",
                &[EventTag::Lockup],
            ),
            jev(last + 170 * MIN, EventSource::Service, "Reached target System Shutdown.", &[]),
            jev(last + 170 * MIN + SEC, EventSource::Kernel, "reboot: Power down", &[]),
        ],
    );
    let r = build_previous_run(&q, &req, Some(&journal as &dyn JournalSource)).unwrap();
    assert!(
        !matches!(r.ending.class, EndingClass::EvidenceOfCrash { .. }),
        "a survived stall followed by an orderly shutdown is no crash: {:?}",
        r.ending
    );
    assert_eq!(r.ending.class, EndingClass::CleanShutdownSeen, "{:?}", r.ending);
    let text = format!("{:?} {:?}", r.ending.summary, r.ending.reasons).to_lowercase();
    assert!(text.contains("kept running"), "the report says the system kept running: {text}");
    assert!(!text.contains("positive evidence that the system itself failed"), "{text}");

    // The MCP path: the recording's own events as the "journal" (no system journal is read there).
    let sj = StoreJournal::new(q.clone());
    let r = build_previous_run(&q, &req, Some(&sj as &dyn JournalSource)).unwrap();
    assert_ne!(r.ending.confidence, Confidence::Verified, "{:?}", r.ending);

    // The Markdown export path (no journal at all): no "Verified crash" wording either.
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn(home.path());
    c.initialize();
    let m = c.call("get_previous_run", json!({"session": s1.as_str()}));
    m.ok();
    assert!(!m.raw.contains("Positive evidence that the system itself failed"), "MCP says: {}", m.raw);
    assert!(
        m.data["ending"]["confidence"].as_str() != Some("Verified"),
        "MCP get_previous_run is not Verified: {:?}",
        m.data["ending"]
    );
    let mut ereq = ExportRequest::with_redaction(ExportScope::of(Scope::All), RedactionPolicy::default());
    ereq.options.layout = Layout::Directory;
    let dest = home.path().join("export-stall");
    let res = export(&home.store(), &ereq, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let mut seen_previous_run = false;
    for f in &res.files {
        if f.path.ends_with(".md") {
            let body = std::fs::read_to_string(dest.join(&f.path)).unwrap();
            assert!(!body.contains("Positive evidence that the system itself failed"), "{}", f.path);
            seen_previous_run |= body.contains("How the recording ended");
        }
    }
    assert!(seen_previous_run, "the export holds a previous-run section");
    evidence!(
        "crash-truth/survived-stall",
        "RCU stall 30 s before the last sample, clean shutdown 170 min later in the journal: classified {:?} ({:?}); MCP and export do not claim Verified",
        r.ending.class,
        r.ending.confidence
    );
}

/// Metrics for 20 minutes, then 30 minutes of events only, ending with a fatal machine check and a panic.
fn metrics_stop_early(home: &Home) -> SessionId {
    let store = home.store();
    let mut a = Rec::start(&store, 1, T0, 'a', host_named("host-a"));
    a.declare(&[("cpu.total.util", Unit::Percent)]);
    let mut t = T0 + 10 * SEC;
    while t < SAMPLES_UNTIL {
        a.sample(t, &[("cpu.total.util", 30.0 + (t / SEC % 5) as f64)]);
        t += 10 * SEC;
    }
    for i in 1..=30 {
        a.event(SAMPLES_UNTIL + i * MIN, Severity::Info, EventSource::Journal, "an ordinary line", &[]);
    }
    let end = SAMPLES_UNTIL + 30 * MIN;
    a.event(
        end - 25 * SEC,
        Severity::Critical,
        EventSource::Hardware,
        "mce: [Hardware Error]: Fatal machine check on CPU 3",
        &[EventTag::Mce],
    );
    a.event(
        end - 20 * SEC,
        Severity::Emergency,
        EventSource::Kernel,
        "Kernel panic - not syncing: Fatal",
        &[EventTag::Panic],
    );
    a.abandon()
}

#[test]
fn the_default_incident_report_looks_at_the_end_of_the_recording_when_metrics_stopped_early() {
    let home = Home::new();
    let s1 = metrics_stop_early(&home);
    let store = home.store();
    let q = Query::new(&store, Scope::All);

    // GUI path: default request.
    let rep = build_incident(&q, &IncidentRequest::new(s1.clone())).unwrap();
    let ids: Vec<&str> = rep.findings.iter().map(|f| f.id.as_str()).collect();
    assert!(ids.contains(&"machine-check") && ids.contains(&"kernel-panic"), "{ids:?}");
    assert_eq!(rep.assessment.state, AssessmentState::VerifiedFaultReport, "{:?}", rep.assessment);
    let missing = rep.missing.join(" | ").to_lowercase();
    assert!(missing.contains("metric") && missing.contains("stopped"), "metrics stopping is listed: {missing}");
    assert!(rep.windows.incident_point_ms.unwrap() >= SAMPLES_UNTIL + 29 * MIN, "{:?}", rep.windows);

    // MCP path: get_incident_report without incident_ms.
    GrantStore::new(&home.paths)
        .create_grant(Scope::All, "everything", now_ms(), None, hypsicare_mcp::Redaction::On)
        .unwrap();
    let mut c = McpStdio::spawn(home.path());
    c.initialize();
    let m = c.call("get_incident_report", json!({"session": s1.as_str()}));
    m.ok();
    let mcp_ids: Vec<String> =
        m.data["findings"].as_array().unwrap().iter().map(|f| f["id"].as_str().unwrap().to_string()).collect();
    assert!(mcp_ids.iter().any(|i| i == "machine-check") && mcp_ids.iter().any(|i| i == "kernel-panic"), "{mcp_ids:?}");
    assert!(
        m.raw.to_lowercase().contains("metrics stopped") || m.raw.to_lowercase().contains("metric samples stopped")
    );

    // Markdown export.
    let mut ereq = ExportRequest::with_redaction(ExportScope::of(Scope::All), RedactionPolicy::default());
    ereq.options.layout = Layout::Directory;
    let dest = home.path().join("export-incident");
    let res = export(&home.store(), &ereq, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let inc = res.files.iter().find(|f| f.path.ends_with("/incident.md")).expect("incident.md");
    let body = std::fs::read_to_string(dest.join(&inc.path)).unwrap();
    assert!(body.contains("machine-check") && body.contains("kernel-panic"), "{body}");
    assert!(!body.contains("nothing in the recording explains why it ended"), "{body}");
    evidence!(
        "crash-truth/default-incident-anchor",
        "events-only tail after 20 min of metrics: GUI default request, MCP get_incident_report and the Markdown export all list {ids:?}; the report says metrics stopped early"
    );
}
