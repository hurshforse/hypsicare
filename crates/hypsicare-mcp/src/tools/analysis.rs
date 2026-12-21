//! Tools that run the analyses: comparison, timeline, incident report, previous run.
//!
//! The server never reads the system journal (it would have to run a program or open system paths).
//! [`build_previous_run`] is given a [`StoreJournal`]: the previous boot's events as the recorder stored
//! them, read through the same scope-bound query layer. The report says that these events come from the
//! recording and not from the system journal, and its confidence is capped accordingly.

use super::events::{SEVERITIES, filter_from};
use super::{
    BOOT, CallCtx, END_MS, ErrorKind, Reply, SESSION, START_MS, ToolError, ToolSpec, fit, range_from, resolve_shown,
    to_value,
};
use crate::params::{Args, Kind, Param};
use hypsicare_analyze::Scope;
use hypsicare_analyze::compare::{CompareRequest, RunRef, compare};
use hypsicare_analyze::incident::{IncidentRequest, build_incident};
use hypsicare_analyze::previous_run::{PreviousRunRequest, StoreJournal, build_previous_run};
use hypsicare_analyze::timeline::{TimelineRequest, build_timeline};
use hypsicare_core::{BootId, MetricId, SessionId, TestRunId};

const SIDE: &[Param] = &[
    Param::opt("session", Kind::Text { max: 64 }, "Session id (default: the newest shared session)."),
    Param::opt("run", Kind::Text { max: 120 }, "A test run id: compare this run."),
    Param::opt("boot", Kind::Text { max: 64 }, "Without `run`: compare this boot (default the whole session)."),
];

pub(crate) const COMPARE_RUNS: ToolSpec = ToolSpec {
    name: "compare_runs",
    title: "Compare two runs",
    about: "Compares a baseline with a candidate: two test runs (scores, parameters, errors) or two recordings or boots (metric levels, inventory changes), with an overclocking summary. Differences are facts, not diagnoses; data present on one side only is listed as missing. Both sides must be inside the shared scope.",
    params: &[
        Param::req("baseline", Kind::Object(SIDE), "The reference side."),
        Param::req("candidate", Kind::Object(SIDE), "The side under question."),
    ],
    run: compare_runs,
};

pub(crate) const GET_INCIDENT_TIMELINE: ToolSpec = ToolSpec {
    name: "get_incident_timeline",
    title: "Unified timeline",
    about: "Returns a unified timeline window of one session: tests as bars, events as ticks or density, service changes, recording state with gaps, boots, annotations and selected metric series.",
    params: &[
        SESSION,
        START_MS,
        END_MS,
        Param::opt("metrics", Kind::List { max_items: 8, choices: None }, "Metric ids to draw (at most 8)."),
        Param::opt("min_severity", Kind::Choice(SEVERITIES), "Only events at least this severe."),
        Param::opt(
            "max_event_ticks",
            Kind::Int { min: 1, max: 200 },
            "Show events as individual ticks up to this many (default 100).",
        ),
        Param::opt("metric_buckets", Kind::Int { min: 10, max: 120 }, "Buckets per metric (default 60)."),
    ],
    run: get_incident_timeline,
};

pub(crate) const GET_INCIDENT_REPORT: ToolSpec = ToolSpec {
    name: "get_incident_report",
    title: "Incident report",
    about: "Analyses an incident (a crash, freeze or unexplained reboot) of one boot and answers: what changed before it, which measurements and events support each finding, what is missing or inconclusive, and which targeted test would narrow it down. Findings carry a confidence (verified, suspected, uncertain); a recording that merely stops is not evidence of a crash, and clock-speed variation alone is never evidence of instability.",
    params: &[
        SESSION,
        BOOT,
        Param::opt(
            "incident_ms",
            Kind::Int { min: 0, max: super::MAX_MS },
            "The incident time, unix ms. Default: the last saved data (the later of the last metric sample and the newest event).",
        ),
        Param::opt(
            "before_minutes",
            Kind::Int { min: 1, max: 240 },
            "Minutes analysed before the incident (default 10).",
        ),
        Param::opt("after_minutes", Kind::Int { min: 0, max: 60 }, "Minutes analysed after the incident (default 2)."),
        Param::opt(
            "baseline_minutes",
            Kind::Int { min: 1, max: 240 },
            "Minutes before that used as the baseline (default 30).",
        ),
        Param::opt("max_findings", Kind::Int { min: 1, max: 30 }, "At most this many findings (default 12)."),
    ],
    run: get_incident_report,
};

pub(crate) const GET_PREVIOUS_RUN: ToolSpec = ToolSpec {
    name: "get_previous_run",
    title: "Previous run",
    about: "Reconstructs what the recording shows about the last run that ended without a clean stop: the final minutes of key metrics, events, unfinished tests, missing samples and an honest classification of the ending. Previous-boot log lines come from the Hypsicare recording aligned by boot id; the system journal itself is not queried by this server, so anything the recorder did not store is reported as unavailable.",
    params: &[
        SESSION,
        BOOT,
        Param::opt("final_minutes", Kind::Int { min: 1, max: 120 }, "Length of the final window (default 10)."),
        Param::opt(
            "max_key_metrics",
            Kind::Int { min: 1, max: 16 },
            "Metrics drawn on the final-minutes timeline (default 8).",
        ),
    ],
    run: get_previous_run,
};

fn side(ctx: &CallCtx<'_>, a: &Args) -> Result<(SessionId, RunRef), ToolError> {
    let id = ctx.session_arg(a.str("session"))?;
    let r = match a.str("run") {
        Some(run) => {
            // The run is named as it was shown (redacted); map it back to the stored id inside the scope.
            let raw = match ctx.access.scope_for(&id) {
                Some(scope) => {
                    ctx.guard_session(&id)?;
                    let tests = ctx.query(scope).session(&id)?.tests()?;
                    resolve_shown(&ctx.shield(), run, tests.tests.iter().map(|t| t.run.0.as_str())).map(str::to_string)
                }
                None => None,
            };
            RunRef::Test { session: id.clone(), run: TestRunId(raw.unwrap_or_else(|| run.to_string())) }
        }
        None => {
            let boot = match a.str("boot") {
                Some(b) => Some(BootId::parse(b).map_err(|_| ToolError::invalid("`boot` is not a boot id"))?),
                None => None,
            };
            RunRef::Session { session: id.clone(), boot }
        }
    };
    Ok((id, r))
}

fn compare_runs(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let b = args.object("baseline").unwrap_or_default();
    let c = args.object("candidate").unwrap_or_default();
    let (bs, baseline) = side(ctx, &b)?;
    let (cs, candidate) = side(ctx, &c)?;
    // Both sides must be readable under one scope *before* anything is read, so that the analysis cannot
    // report "outside the scope" for one and "does not exist" for the other.
    let scope = ctx.access.scope_for_all_of(&[&bs, &cs]).ok_or_else(ToolError::not_shared)?;
    ctx.guard_session(&bs)?;
    ctx.guard_session(&cs)?;
    let q = ctx.query(scope);
    let report = compare(&q, &CompareRequest { baseline, candidate })?;
    let mut r = Reply::single(to_value(&report)?);
    r.session = Some(bs.clone());
    r.grants = ctx.access.grants_for(&bs);
    Ok(r)
}

fn get_incident_timeline(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let q = ctx.query(scope);
    let mut filter = filter_from(args)?;
    filter.range = None;
    let shield = ctx.shield();
    let catalogue: Vec<String> = q.session(&id)?.catalogue()?.iter().map(|m| m.id.as_str().to_string()).collect();
    let ticks = args.int("max_event_ticks").unwrap_or(100);
    let buckets = args.int("metric_buckets").unwrap_or(60);
    let (value, shrunk) = fit(ctx, |attempt| {
        let mut req = TimelineRequest::new(id.clone());
        req.range = range_from(args)?;
        req.event_filter = filter.clone();
        req.metrics = args.list("metrics").into_iter().map(|m| resolve_metric(&catalogue, &shield, m)).collect();
        req.max_event_ticks = usize::try_from((ticks >> attempt).max(5)).unwrap_or(5);
        req.metric_buckets = usize::try_from((buckets >> attempt).max(5)).unwrap_or(5);
        req.density_buckets = (60_usize >> attempt).max(10);
        to_value(&build_timeline(&q, &req)?)
    })?;
    let range = value.get("range").and_then(|r| serde_json::from_value(r.clone()).ok());
    let mut r = Reply::single(value);
    r.truncated = shrunk;
    r.session = Some(id.clone());
    r.range = range;
    r.grants = ctx.access.grants_for(&id);
    Ok(r)
}

/// The stored id of a metric the client named as it was shown; an unknown name is passed on as typed (the
/// analysis then reports it as unavailable).
fn resolve_metric(catalogue: &[String], shield: &crate::shield::Shield, wanted: &str) -> MetricId {
    MetricId::new(resolve_shown(shield, wanted, catalogue.iter().map(String::as_str)).unwrap_or(wanted))
}

fn minutes(args: &Args, k: &str, default: u32) -> u32 {
    args.int(k).and_then(|n| u32::try_from(n).ok()).unwrap_or(default)
}

fn get_incident_report(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let id = ctx.session_arg(args.str("session"))?;
    let scope = ctx.scope_for(&id)?;
    let q = ctx.query(scope);
    let boot = match args.str("boot") {
        Some(b) => Some(BootId::parse(b).map_err(|_| ToolError::invalid("`boot` is not a boot id"))?),
        None => None,
    };
    let max = args.int("max_findings").and_then(|n| usize::try_from(n).ok()).unwrap_or(12);
    let (value, shrunk) = fit(ctx, |attempt| {
        let mut req = IncidentRequest::new(id.clone());
        req.boot = boot.clone();
        req.incident_ms = args.int("incident_ms");
        req.before_minutes = minutes(args, "before_minutes", 10);
        req.after_minutes = minutes(args, "after_minutes", 2);
        req.baseline_minutes = minutes(args, "baseline_minutes", 30);
        req.max_findings = (max >> attempt).max(1);
        to_value(&build_incident(&q, &req)?)
    })?;
    let range = value.pointer("/windows/incident").and_then(|r| serde_json::from_value(r.clone()).ok());
    let mut r = Reply::single(value);
    r.truncated = shrunk;
    r.session = Some(id.clone());
    r.range = range;
    r.grants = ctx.access.grants_for(&id);
    Ok(r)
}

fn get_previous_run(ctx: &CallCtx<'_>, args: &Args) -> Result<Reply, ToolError> {
    let boot = match args.str("boot") {
        Some(b) => Some(BootId::parse(b).map_err(|_| ToolError::invalid("`boot` is not a boot id"))?),
        None => None,
    };
    let req = PreviousRunRequest {
        session: match args.str("session") {
            Some(s) => Some(SessionId::parse(s).map_err(|_| ToolError::invalid("`session` is not a session id"))?),
            None => None,
        },
        boot,
        final_minutes: minutes(args, "final_minutes", 10),
        current_boot: None,
        max_key_metrics: args.int("max_key_metrics").and_then(|n| usize::try_from(n).ok()).unwrap_or(8),
    };
    // Which scope to read under: the named session's, or (no session named) each shared session's in turn,
    // newest first, until one has an unterminated recording.
    let report = match req.session.clone() {
        Some(id) => {
            let scope = ctx.scope_for(&id)?;
            let q = ctx.query(scope);
            build_previous_run(&q, &req, Some(&StoreJournal::new(q.clone())))?
        }
        None if ctx.access.is_all() => {
            let q = ctx.query(Scope::All);
            build_previous_run(&q, &req, Some(&StoreJournal::new(q.clone())))?
        }
        None => {
            let mut found = None;
            for s in ctx.sessions()? {
                let Some(scope) = ctx.access.scope_for(&s.id) else { continue };
                // `req.session` stays `None`: the analysis picks the newest unterminated session in scope.
                let q = ctx.query(scope);
                match build_previous_run(&q, &req, Some(&StoreJournal::new(q.clone()))) {
                    Ok(rep) => {
                        found = Some(rep);
                        break;
                    }
                    Err(hypsicare_analyze::AnalyzeError::NotApplicable(_)) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            found.ok_or_else(|| {
                ToolError::new(
                    ErrorKind::NotApplicable,
                    "no unterminated recording session is covered by the sharing grants",
                )
            })?
        }
    };
    let session = report.session.clone();
    // The analysis may have picked the session itself: its text must be redactable before it is returned.
    ctx.guard_session(&session)?;
    let range = Some(report.boot_range);
    let mut r = Reply::single(to_value(&report)?);
    r.session = Some(session.clone());
    r.range = range;
    r.grants = ctx.access.grants_for(&session);
    Ok(r)
}
