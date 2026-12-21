//! Identifiers reach the client in many places (metric lists, series, incident shifts, timelines, comparisons,
//! finding ids). An id written by an earlier build can hold a mount point or an interface name in a spelling no
//! text rule knows (`fs.run_media_<account>_<uuid>.used_pct`); the server must not show it, and a client must
//! be able to hand back the id it was shown.
#![allow(missing_docs, clippy::unwrap_used)]
mod common;
use common::*;
use hypsicare_analyze::Scope;
use hypsicare_core::{EndReason, Unit};
use serde_json::{Value, json};

/// What an earlier build wrote for mounts such as `/run/media/plantuser/<uuid>`, `/home/plantuser` and a label that
/// equals a Wi-Fi name, and for predictable interface names.
const OLD_IDS: [&str; 8] = [
    "fs.run_media_plantuser_3f1d2c4b_1111_2222_3333_444455556666.used_pct",
    "fs.home_plantuser.used_pct",
    "fs.mnt_plantedwifinet_snplant12345x.used_pct",
    "net.enxaabbccddee77.rx_bps",
    "net.wlx0013ef123456.rx_bps",
    "disk.ata_samsung_ssd_860_evo_1tb_s3z9nb0k123456x.util",
    "hwmon.hid_a4c138abcdef_battery.temp1",
    "cpu.hwmon.k10temp.tdie_a4c138abcdef.temp",
];

/// Fragments of the planted values in every spelling an id gives them.
const FRAGMENTS: [&str; 16] = [
    "plantuser",
    "plantedwifinet",
    "snplant",
    "3f1d2c4b",
    "444455556666",
    "1111_2222",
    "run_media",
    "aabbccddee77",
    "aabbccdd",
    "0013ef",
    "samsung",
    "s3z9nb",
    "a4c138",
    "abcdef",
    "home_",
    "mnt_",
];

fn declare_all(a: &mut Rec) {
    let mut ids: Vec<(&str, Unit)> = vec![("cpu.total.util", Unit::Percent)];
    ids.extend(OLD_IDS.iter().map(|i| (*i, Unit::Percent)));
    a.declare(&ids);
}

/// 50 minutes of 5 s samples with a step from 40 to 97 in the last 5 minutes.
fn record(a: &mut Rec) {
    declare_all(a);
    for i in 0..600_i64 {
        let step = i >= 540;
        let v = if step { 97.0 } else { 40.0 + (i % 3) as f64 };
        let mut vals: Vec<(&str, f64)> = vec![("cpu.total.util", 10.0)];
        vals.extend(OLD_IDS.iter().map(|id| (*id, v)));
        a.sample(T0 + i * 5 * SEC, &vals);
    }
}

fn leak_in(text: &str) -> Option<&'static str> {
    let l = text.to_lowercase();
    FRAGMENTS.iter().copied().find(|f| l.contains(f))
}

fn collect_ids(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) if s.contains('.') && s.starts_with(|c: char| c.is_ascii_lowercase()) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| collect_ids(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_ids(x, out)),
        _ => {}
    }
}

#[test]
fn old_style_metric_ids_do_not_reach_any_tool_and_the_shown_id_is_accepted_back() {
    let env = Env::new();
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    record(&mut a);
    let first = a.abandon();
    let mut b = Rec::start(&env.store, 2, T0 + 2 * 3600 * SEC, 'b');
    record(&mut b);
    let second = b.finish(EndReason::CleanStop);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);

    // list_metrics: nothing leaks, and what was shown can be asked for
    let list = c.call("list_metrics", json!({"session": first.as_str(), "limit": 100}));
    list.ok();
    assert_eq!(leak_in(&list.raw.to_string()), None, "{}", list.raw);
    let shown: Vec<String> =
        list.data["metrics"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(shown.len(), OLD_IDS.len() + 1);
    assert!(shown.iter().any(|s| s == "cpu.total.util"));
    // ids that were shown stay distinct
    let mut uniq = shown.clone();
    uniq.sort();
    uniq.dedup();
    assert_eq!(uniq.len(), shown.len(), "{shown:?}");

    for id in shown.iter().filter(|s| s.as_str() != "cpu.total.util") {
        let r = c.call(
            "get_metric_series",
            json!({"session": first.as_str(), "metric": id, "start_ms": T0, "end_ms": T0 + 50 * MIN}),
        );
        r.ok();
        assert_eq!(leak_in(&r.raw.to_string()), None, "{}", r.raw);
        assert_eq!(r.data["metric"], json!(id), "the shown id is accepted back");
        assert!(r.data["stats"]["n"].as_u64().unwrap_or(0) > 0 || r.raw.to_string().contains("\"avg\""), "{}", r.raw);
    }

    // incident report (a step from 40 to 97 in the last minutes) and timeline with the shown ids drawn
    let rep = c.call("get_incident_report", json!({"session": first.as_str()}));
    rep.ok();
    assert_eq!(leak_in(&rep.raw.to_string()), None, "{}", rep.raw);
    let shifts = rep.data["what_changed"]["metric_shifts"].as_array().unwrap();
    assert!(
        shifts.iter().any(|s| s["metric"].as_str().is_some_and(|m| m.starts_with("fs.m"))),
        "the shifted filesystem is still listed, under an opaque id: {shifts:?}"
    );
    let tl = c.call(
        "get_incident_timeline",
        json!({"session": first.as_str(), "metrics": shown.iter().take(3).collect::<Vec<_>>()}),
    );
    tl.ok();
    assert_eq!(leak_in(&tl.raw.to_string()), None, "{}", tl.raw);
    assert!(tl.raw.to_string().contains(&shown[1]), "the timeline draws the metric that was asked for by its shown id");

    // comparing two recordings
    let cmp = c.call(
        "compare_runs",
        json!({"baseline": {"session": first.as_str()}, "candidate": {"session": second.as_str()}}),
    );
    cmp.ok();
    assert_eq!(leak_in(&cmp.raw.to_string()), None, "{}", cmp.raw);

    // every identifier-looking string anywhere in those answers is free of the planted fragments
    let mut ids = Vec::new();
    for r in [&list, &rep, &tl, &cmp] {
        collect_ids(&r.raw, &mut ids);
    }
    assert!(ids.iter().any(|i| i.starts_with("fs.m")), "{ids:?}");
    assert!(ids.iter().all(|i| leak_in(i).is_none()), "{ids:?}");
}

#[test]
fn the_unfiltered_list_prefix_filter_works_on_shown_ids() {
    let env = Env::new();
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    record(&mut a);
    let s = a.finish(EndReason::CleanStop);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let r = c.call("list_metrics", json!({"session": s.as_str(), "prefix": "fs."}));
    r.ok();
    assert_eq!(r.data["metrics"].as_array().unwrap().len(), 3, "{}", r.raw);
}

/// Old-build ids whose units make the incident rules fire (temperature, rail voltage, fan speed): the finding ids
/// are built from the metric id and must not carry the old spelling.
const OLD_RULE_IDS: [(&str, Unit, f64, f64); 5] = [
    ("hwmon.hid_a4c138abcdef_battery.temp1", Unit::Celsius, 40.0, 99.0),
    ("hwmon.nvme_s4ewnx0m999999.in1", Unit::Volts, 12.0, 9.0),
    ("disk.dev_disk_by_id_ata_samsung_ssd_860_evo_1tb_s3z9nb0k123456x.smart.temp", Unit::Celsius, 40.0, 99.0),
    ("cpu.hwmon.k10temp.tdie_a4c138abcdef.temp", Unit::Celsius, 40.0, 99.0),
    ("hwmon.hid_aabbccddee77_fan.fan1", Unit::Rpm, 1500.0, 0.0),
];
const RULE_FRAGMENTS: [&str; 7] = ["a4c138", "abcdef", "s4ewnx", "999999", "s3z9nb", "samsung", "aabbccddee77"];

#[test]
fn finding_ids_built_from_old_thermal_voltage_and_fan_ids_are_opaque_everywhere() {
    let env = Env::new();
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    let mut decl: Vec<(&str, Unit)> = vec![("cpu.total.util", Unit::Percent)];
    decl.extend(OLD_RULE_IDS.iter().map(|(i, u, _, _)| (*i, *u)));
    a.declare(&decl);
    for i in 0..600_i64 {
        let mut vals: Vec<(&str, f64)> = vec![("cpu.total.util", 10.0)];
        // a fan that stopped for good half way; the others step in the last five minutes
        vals.extend(OLD_RULE_IDS.iter().map(|(id, u, lo, hi)| {
            let step = if *u == Unit::Rpm { i >= 300 } else { i >= 540 };
            (*id, if step { *hi } else { *lo })
        }));
        a.sample(T0 + i * 5 * SEC, &vals);
    }
    let first = a.abandon();
    let mut b = Rec::start(&env.store, 2, T0 + 2 * 3600 * SEC, 'b');
    b.declare(&[("cpu.total.util", Unit::Percent)]);
    b.sample(T0 + 2 * 3600 * SEC + SEC, &[("cpu.total.util", 5.0)]);
    b.finish(EndReason::CleanStop);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let rep = c.call("get_incident_report", json!({"session": first.as_str()}));
    rep.ok();
    let text = rep.raw.to_string();
    let l = text.to_lowercase();
    for f in RULE_FRAGMENTS {
        assert!(!l.contains(f), "{f} leaked: {text}");
    }
    let findings = rep.data["findings"].as_array().unwrap();
    let ids: Vec<&str> = findings.iter().filter_map(|f| f["id"].as_str()).collect();
    for prefix in ["thermal-ramp.", "voltage-sag.", "fan-stopped."] {
        assert!(ids.iter().any(|i| i.starts_with(prefix)), "no {prefix} finding in {ids:?}");
    }
    let prev = c.call("get_previous_run", json!({"session": first.as_str()}));
    prev.ok();
    let pl = prev.raw.to_string().to_lowercase();
    assert!(RULE_FRAGMENTS.iter().all(|f| !pl.contains(f)), "{pl}");
}
