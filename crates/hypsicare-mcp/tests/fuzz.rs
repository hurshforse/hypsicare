//! Property test: random identifying values planted in every free-text field of a session never reach a client
//! through any of the 13 tools, and searching for them finds nothing.
#![allow(missing_docs, clippy::unwrap_used)]
mod common;
use common::*;
use hypsicare_analyze::Scope;
use hypsicare_core::{EndReason, Event, EventOrigin, EventSource, RedactionContext, Severity, Unit};
use hypsicare_mcp::Transport;
use proptest::prelude::*;
use serde_json::json;

#[derive(Debug, Clone)]
struct Secrets {
    user: String,
    host: String,
    serial: String,
    ssid: String,
    mac: String,
    ip: String,
    token: String,
    template: usize,
}

impl Secrets {
    fn all(&self) -> Vec<&str> {
        vec![&self.user, &self.host, &self.serial, &self.ssid, &self.mac, &self.ip, &self.token]
    }
}

fn secrets() -> impl Strategy<Value = Secrets> {
    (
        "zq[a-z]{6,10}",
        "zqh-[a-z0-9]{5,9}",
        "ZQS[0-9]{8,10}",
        "zqnet[A-Za-z]{4,8}",
        "([0-9a-f]{2}:){5}[0-9a-f]{2}",
        "(1[1-9]|[2-9][0-9])\\.([1-9][0-9]{0,1})\\.([1-9][0-9]{0,1})\\.([1-9][0-9]{0,1})",
        "ghp_[A-Za-z0-9]{36}",
        0_usize..4,
    )
        .prop_map(|(user, host, serial, ssid, mac, ip, token, template)| Secrets {
            user,
            host,
            serial,
            ssid,
            mac,
            ip,
            token,
            template,
        })
}

fn message(s: &Secrets, i: usize) -> String {
    match s.template {
        0 => format!("event {i} on {} user {} mac {} ip {}", s.host, s.user, s.mac, s.ip),
        1 => format!("{} authenticated from {} token={} serial: {}", s.user, s.ip, s.token, s.serial),
        2 => format!("wifi ssid={} bssid {} home /home/{}/x host={}", s.ssid, s.mac, s.user, s.host),
        _ => format!("path /home/{u}/.cache/{h} {u}@{h} {ip}", u = s.user, h = s.host, ip = s.ip),
    }
}

fn run_case(s: &Secrets) -> Result<(), TestCaseError> {
    let env = Env::new();
    let mut a = Rec::start_on(&env.store, 1, T0, 'a', host_named(&s.host));
    a.declare(&[("cpu.total.util", Unit::Percent)]);
    let mut t = T0 + 10 * SEC;
    while t < T0 + 3 * MIN {
        a.sample(t, &[("cpu.total.util", 30.0)]);
        t += 10 * SEC;
    }
    for i in 0..6_usize {
        let mut e = Event::new(
            ts(T0 + MIN + i as i64 * SEC),
            if i % 2 == 0 { Severity::Error } else { Severity::Warning },
            EventSource::Journal,
            message(s, i),
            EventOrigin::new("journal", format!("cursor-{i}")),
        );
        e.boot_id = Some(a.boot.clone());
        e.process = Some(format!("proc-{}", s.user));
        e.component = Some(format!("c-{}", s.host));
        e.unit = Some(format!("{}.service", s.user));
        a.event_with(e);
    }
    let run = a.test_with_mismatch(T0 + 30 * SEC, T0 + 90 * SEC, &message(s, 99));
    let s1 = a.finish(EndReason::CleanStop);
    let mut b = Rec::start_on(&env.store, 2, T0 + 20 * MIN, 'b', host_named(&s.host));
    b.declare(&[("cpu.total.util", Unit::Percent)]);
    b.event(T0 + 21 * MIN, Severity::Error, EventSource::Kernel, &message(s, 7), &[]);
    let s2 = b.abandon();
    env.grant(Scope::All);

    let mut cfg = env.config();
    cfg.redaction = RedactionContext::new()
        .with_username(&s.user)
        .with_serial(&s.serial)
        .with_ssid(&s.ssid)
        .with_hostname("unrelated-machine");
    let mut c = Client::new(hypsicare_mcp::McpServer::new(&env.paths, cfg).connection(Transport::Stdio));
    c.initialize("2025-06-18");
    let (a1, a2) = (s1.as_str(), s2.as_str());
    let mut calls = vec![
        ("get_sharing_scope", json!({})),
        ("list_sessions", json!({})),
        ("list_boots", json!({})),
        ("list_metrics", json!({"session": a1})),
        ("get_metric_series", json!({"session": a1, "metric": "cpu.total.util"})),
        ("get_inventory", json!({"session": a1})),
        ("search_events", json!({"session": a1, "limit": 200})),
        ("search_events", json!({"session": a2, "limit": 200})),
        ("list_test_results", json!({"session": a1})),
        ("get_test_result", json!({"session": a1, "run": run.0})),
        ("compare_runs", json!({"baseline": {"session": a1}, "candidate": {"session": a2}})),
        ("get_incident_timeline", json!({"session": a1, "metrics": ["cpu.total.util"]})),
        ("get_incident_report", json!({"session": a1})),
        ("get_incident_report", json!({"session": a2})),
        ("get_previous_run", json!({"session": a2})),
    ];
    // The attacker searches for each planted value in every text field.
    for secret in s.all() {
        for field in ["text", "process", "component", "unit"] {
            calls.push(("search_events", json!({"session": a1, field: secret, "count_total": true})));
        }
    }
    let names: std::collections::BTreeSet<&str> = calls.iter().map(|(n, _)| *n).collect();
    prop_assert_eq!(names.len(), 13, "every tool is exercised");
    let planted = s.all();
    // Not vacuous: the unfiltered search does return the six events, redacted.
    let base = c.call("search_events", json!({"session": a1, "limit": 200}));
    prop_assert_eq!(base.data["events"].as_array().map_or(0, Vec::len), 6);
    prop_assert!(base.raw.to_string().contains("<"), "placeholders expected");
    for (tool, args) in calls {
        let r = c.call(tool, args.clone());
        let body = r.raw.to_string().to_lowercase();
        for p in &planted {
            // The tool arguments are the attacker's own and are not echoed; the answer must not hold the value.
            prop_assert!(!body.contains(&p.to_lowercase()), "{tool} {args} leaked {p}: {body}");
        }
        if tool == "search_events"
            && let Some(field) = ["text", "process", "component", "unit"].iter().find(|f| args.get(**f).is_some())
        {
            prop_assert!(!r.is_error, "{tool}: {}", r.raw);
            let n = r.data["events"].as_array().map_or(0, Vec::len);
            prop_assert_eq!(n, 0, "searching {} for a planted value must find nothing", field);
            prop_assert_eq!(&r.data["total_matches"], &json!(0));
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 8, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn planted_identifiers_never_reach_the_client_through_any_tool(s in secrets()) {
        run_case(&s)?;
    }
}
