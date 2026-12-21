//! "No identifier survives rewriting": a table over every planted identifier kind and every site that cuts,
//! lowercases, hashes or otherwise rewrites text before a client can read it. For each (plant, site) no prefix
//! of four or more characters of the planted value may reach any tool answer. This is the structural net for
//! the leak class found in four places by the release gates (text rewritten or cut before the Redactor saw it).
#![allow(missing_docs, clippy::unwrap_used)]
mod common;
use common::*;
use hypsicare_analyze::Scope;
use hypsicare_core::{EndReason, EventSource, EventTag, Severity, Unit};
use serde_json::{Value, json};

struct Plant {
    kind: &'static str,
    value: &'static str,
    /// The value folded into an identifier (`_` for punctuation, lowercase), as an old metric id would hold it.
    folded: &'static str,
}

const PLANTS: [Plant; 9] = [
    Plant { kind: "hostname", value: "plantedhost-7", folded: "plantedhost_7" },
    Plant { kind: "username", value: "plantuser", folded: "plantuser" },
    Plant { kind: "public ipv4", value: "198.51.100.234", folded: "198_51_100_234" },
    Plant { kind: "public ipv6", value: "2a00:1450:4001:82a::200e", folded: "2a00_1450_4001_82a_200e" },
    Plant { kind: "mac", value: "aa:bb:cc:dd:ee:77", folded: "aa_bb_cc_dd_ee_77" },
    Plant { kind: "drive serial", value: "SNPLANT12345X", folded: "snplant12345x" },
    Plant {
        kind: "filesystem uuid",
        value: "3f1d2c4b-1111-2222-3333-444455556666",
        folded: "3f1d2c4b_1111_2222_3333_444455556666",
    },
    Plant { kind: "ssid", value: "PlantedWifiNet", folded: "plantedwifinet" },
    Plant {
        kind: "token",
        value: "ghp_AbCdEf0123456789AbCdEf0123456789AbCd",
        folded: "ghp_abcdef0123456789abcdef0123456789abcd",
    },
];

/// `true` if a prefix of at least four characters of `value` (any case) is in `text`.
fn leaked_prefix(text: &str, value: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let chars: Vec<char> = value.chars().collect();
    (4..=chars.len()).map(|n| chars[..n].iter().collect::<String>()).find(|p| lower.contains(&p.to_lowercase()))
}

fn scan(tool: &str, site: &str, p: &Plant, r: &ToolResult, hits: &mut Vec<String>) {
    let text = r.raw.to_string();
    if let Some(prefix) = leaked_prefix(&text, p.value) {
        let at = text.to_lowercase().find(&prefix.to_lowercase()).unwrap();
        let from = at.saturating_sub(60);
        hits.push(format!(
            "{} via {site} in {tool}: prefix `{prefix}` ... {}",
            p.kind,
            &text[text.floor_char_boundary(from)..text.floor_char_boundary((at + 80).min(text.len()))]
        ));
    }
    if let Some(folded) = [p.folded].iter().find(|f| f.len() >= 4 && text.to_lowercase().contains(**f)) {
        hits.push(format!("{} via {site} in {tool}: folded form `{folded}`", p.kind));
    }
}

fn record_attempt(env: &Env, p: &Plant) -> (String, String, Vec<(String, String)>) {
    let planted = p.value;
    // Session A: unterminated, with every kind of rewritten or cut text around the planted value.
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    let folded_fs = format!("fs.mnt_{}.used_pct", p.folded);
    let folded_net = format!("net.{}.rx_bps", p.folded);
    let mut decl: Vec<(&str, Unit)> = vec![("cpu.total.util", Unit::Percent)];
    decl.push((folded_fs.as_str(), Unit::Percent));
    decl.push((folded_net.as_str(), Unit::BytesPerSec));
    a.declare(&decl);
    for i in 0..600_i64 {
        let step = if i >= 540 { 97.0 } else { 40.0 + (i % 3) as f64 };
        a.sample(T0 + i * 5 * SEC, &[("cpu.total.util", 10.0), (&folded_fs, step), (&folded_net, step * 1000.0)]);
    }
    let base = T0 + 3000 * SEC;
    // S1: failed service units whose instance name is the planted value, at name lengths around 64
    for (i, pad) in [0_usize, 40, 56, 62, 64, 70].into_iter().enumerate() {
        let unit = format!("{}@{planted}.service", "p".repeat(pad));
        a.service_change(base - 40 * SEC + i as i64 * SEC, &unit, "active/running", "failed/failed");
    }
    // S2: a storage error naming the planted value as the device (lowercased into a finding id before the fix)
    for i in 0..4 {
        a.event(
            base - 20 * SEC + i * SEC,
            Severity::Error,
            EventSource::Kernel,
            &format!("Buffer I/O error on dev {planted}, logical block {i}"),
            &[EventTag::StorageTimeout],
        );
    }
    // S4: kernel lines that end the boot, the planted value straddling the old 120/160/240 character cuts
    for (i, start) in [110_usize, 118, 126, 150, 158, 166, 230, 238, 246].into_iter().enumerate() {
        let msg = format!("Kernel panic - not syncing: {} {planted} tail", "p".repeat(start));
        a.event(base + i as i64 * 10, Severity::Emergency, EventSource::Kernel, &msg, &[EventTag::Panic]);
        let msg = format!("{} {planted} tail", "n".repeat(start));
        a.event(base + 5 + i as i64 * 10, Severity::Error, EventSource::Kernel, &msg, &[]);
    }
    // S3: test mismatch details straddling the 2000 character display cut
    let mut runs = Vec::new();
    for start in [1985_usize, 1995, 2005] {
        runs.push(a.test_with_mismatch(
            T0 + 100 * SEC + start as i64,
            T0 + 101 * SEC + start as i64,
            &format!("{}-{planted}-end", "y".repeat(start)),
        ));
    }
    let sa = a.abandon();
    // Session B: another boot with a drive and a Wi-Fi name that differ (compare_runs reads the changes).
    let mut b = Rec::start(&env.store, 2, T0 + 4 * 3600 * SEC, 'b');
    b.declare(&[("cpu.total.util", Unit::Percent)]);
    b.sample(T0 + 4 * 3600 * SEC + SEC, &[("cpu.total.util", 5.0)]);
    b.inventory(json!({
        "schema_version": 1,
        "taken_at": {"wall_ms": T0 + 4 * 3600 * SEC, "boot_ns": 0},
        "sections": {
            "drives": {"drives": [{"name": "nvme0n1", "model": {"Value": format!("Maker {planted}")},
                "serial": {"Value": planted}}]},
            "network": {"wifi": {"ssid": {"Value": planted}}},
            "identity": {"hostname": planted},
        }
    }));
    let sb = b.finish(EndReason::CleanStop);
    (
        sa.as_str().to_string(),
        sb.as_str().to_string(),
        runs.into_iter().map(|r| (sa.as_str().to_string(), r.0)).collect(),
    )
}

#[test]
fn no_identifier_survives_rewriting_at_any_site() {
    let mut hits: Vec<String> = Vec::new();
    for p in &PLANTS {
        let env = Env::new();
        let (sa, sb, runs) = record_attempt(&env, p);
        // the server must know the planted value only the way a real one would be known: through the context the
        // Env gives it (user, host, serial, SSID) and through patterns (addresses, UUIDs, tokens)
        env.grant(Scope::All);
        let mut c = Client::ready(&env);
        let mut calls: Vec<(&str, Value)> = vec![
            ("list_metrics", json!({"session": sa, "limit": 100})),
            ("search_events", json!({"session": sa, "limit": 200})),
            ("get_incident_report", json!({"session": sa})),
            ("get_incident_timeline", json!({"session": sa, "metrics": ["cpu.total.util"]})),
            ("get_previous_run", json!({"session": sa})),
            ("get_inventory", json!({"session": sb})),
            ("compare_runs", json!({"baseline": {"session": sa}, "candidate": {"session": sb}})),
            ("list_test_results", json!({"session": sa})),
        ];
        for (session, run) in &runs {
            calls.push(("get_test_result", json!({"session": session, "run": run})));
        }
        for (tool, args) in calls {
            let r = c.call(tool, args.clone());
            assert!(!r.is_protocol_error(), "{tool}: {}", r.raw);
            scan(tool, "table", p, &r, &mut hits);
        }
        // the shown metric ids are accepted back
        let shown = c.call("list_metrics", json!({"session": sa, "limit": 100}));
        for m in shown.data["metrics"].as_array().unwrap() {
            let id = m["id"].as_str().unwrap();
            let s = c.call("get_metric_series", json!({"session": sa, "metric": id, "buckets": 10}));
            assert!(!s.is_error, "{}: the shown id `{id}` was refused: {}", p.kind, s.raw);
            scan("get_metric_series", "metric id", p, &s, &mut hits);
        }
    }
    assert!(hits.is_empty(), "{} leak(s):\n{}", hits.len(), hits.join("\n"));
}

/// A boot that ended in a burst of long kernel lines used to make `get_previous_run` answer "too large".
#[test]
fn get_previous_run_answers_for_bursts_of_thousand_character_lines() {
    for (count, distinct) in [(60_usize, false), (120, true), (300, true)] {
        let env = Env::new();
        let mut a = Rec::start(&env.store, 1, T0, 'a');
        a.declare(&[("cpu.total.util", Unit::Percent)]);
        for i in 0..60 {
            a.sample(T0 + i * SEC, &[("cpu.total.util", 10.0)]);
        }
        for i in 0..count {
            let body = if distinct { format!("device {i} reports {}", "x".repeat(1000)) } else { "x".repeat(1000) };
            let msg = format!("watchdog: BUG: soft lockup - CPU#{} stuck for 22s! {body}", i % 16);
            a.event(T0 + 59 * SEC + i as i64, Severity::Error, EventSource::Kernel, &msg, &[EventTag::Lockup]);
        }
        a.event(
            T0 + 60 * SEC,
            Severity::Emergency,
            EventSource::Kernel,
            "Kernel panic - not syncing: hung",
            &[EventTag::Panic],
        );
        let session = a.abandon();
        env.grant(Scope::All);
        let mut c = Client::ready(&env);
        let r = c.call("get_previous_run", json!({"session": session.as_str()}));
        assert!(
            !r.is_error,
            "{count} lines (distinct: {distinct}): {}",
            r.raw.to_string().chars().take(300).collect::<String>()
        );
        assert!(r.envelope["data"]["ending"].is_object(), "the classification is still there");
    }
}

/// The same burst through the other analysis tools: 200 kernel lines of 4000 characters.
#[test]
fn the_timeline_and_the_report_answer_for_a_burst_of_four_thousand_character_lines() {
    let env = Env::new();
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    a.declare(&[("cpu.total.util", Unit::Percent)]);
    for i in 0..60 {
        a.sample(T0 + i * SEC, &[("cpu.total.util", 10.0)]);
    }
    for i in 0..200_usize {
        let msg = format!("watchdog: BUG: soft lockup - CPU#{} stuck for 22s! device {i} {}", i % 16, "x".repeat(4000));
        a.event(T0 + 59 * SEC + i as i64, Severity::Error, EventSource::Kernel, &msg, &[EventTag::Lockup]);
    }
    let session = a.abandon();
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    for tool in ["get_incident_timeline", "get_incident_report", "search_events"] {
        let r = c.call(tool, json!({"session": session.as_str()}));
        assert!(!r.is_error, "{tool}: {}", r.raw.to_string().chars().take(300).collect::<String>());
        assert!(r.raw.to_string().len() <= 1_000_000, "{tool} answered {} bytes", r.raw.to_string().len());
    }
}
