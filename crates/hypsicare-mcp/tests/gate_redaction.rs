//! Regression tests for the release-gate security findings that concern what an AI client can read:
//! drive serials and UUIDs in device and unit names, Wi-Fi names, and text cut before it was redacted.
#![allow(missing_docs, clippy::unwrap_used)]
mod common;
use common::*;
use hypsicare_analyze::Scope;
use hypsicare_core::{EndReason, EventSource, Severity};
use serde_json::{Value, json};

/// Messages are recorded as they are, every tool answers through the real server, and the answers are
/// searched for planted values.
fn all_text(r: &ToolResult) -> String {
    r.raw.to_string()
}

fn session_with_events(env: &Env, messages: &[String], inventory: Option<Value>) -> String {
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    if let Some(inv) = inventory {
        a.inventory(inv);
    }
    for (i, m) in messages.iter().enumerate() {
        a.event(T0 + MIN + i as i64 * SEC, Severity::Warning, EventSource::Journal, m, &[]);
    }
    a.finish(EndReason::CleanStop).as_str().to_string()
}

/// Every message of a session through `search_events`, following cursors.
fn all_event_texts(c: &mut Client, session: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..200 {
        let mut args = json!({"session": session, "limit": 200});
        if let Some(cur) = &cursor {
            args["cursor"] = json!(cur);
        }
        let r = c.call("search_events", args);
        r.ok();
        for row in r.data["events"].as_array().unwrap() {
            out.push(row["event"]["message"]["text"].as_str().unwrap_or_default().to_string());
        }
        match r.envelope["next_cursor"].as_str() {
            Some(n) => cursor = Some(n.to_string()),
            None => return out,
        }
    }
    panic!("too many pages");
}

#[test]
fn the_gates_device_unit_and_network_manager_lines_do_not_leak_through_search_events() {
    let env = Env::new();
    let messages: Vec<String> = [
        "Error performing housekeeping for drive /org/freedesktop/UDisks2/drives/Samsung_SSD_970_EVO_Plus_1TB_S4EWNX0M999999: Error updating SMART data",
        r"Timed out waiting for device dev-disk-by\x2did-ata\x2dSamsung_SSD_860_EVO_1TB_S3Z9NB0K123456X\x2dpart1.device",
        r"Found device dev-disk-by\x2duuid-3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.device",
        r"Started systemd-cryptsetup@luks\x2d3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.service",
        "device (wlp3s0): Activation: failed for connection 'HomeNetPlanted'",
        "   bobbyplant : TTY=pts/0 ; PWD=/srv ; USER=root ; COMMAND=/usr/bin/ls",
        "New session 3 of user carolplant.",
        "session opened for user carolplant(uid=1001) by (uid=0)",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let session = session_with_events(&env, &messages, Some(inventory_json(T0)));
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let r = c.call("search_events", json!({"session": session, "limit": 50}));
    r.ok();
    let text = all_text(&r);
    for leak in
        ["S4EWNX0M999999", "S3Z9NB0K123456X", "3f1d2c4b", "444455556666", "HomeNetPlanted", "bobbyplant", "carolplant"]
    {
        assert!(!text.contains(leak), "{leak} leaked: {text}");
    }
    // The summary counts what was replaced.
    assert!(r.envelope["redactions"]["total"].as_u64().unwrap() >= 8, "{}", r.envelope["redactions"]);
    // One account, one placeholder (the sentence-final period used to split it in two).
    let texts = all_event_texts(&mut c, &session);
    let carol: Vec<&String> = texts.iter().filter(|t| t.contains("session")).collect();
    assert_eq!(carol.len(), 2);
    let ph = |t: &str| t.split("user ").nth(1).unwrap().split(['.', '(']).next().unwrap().to_string();
    assert_eq!(ph(carol[0]), ph(carol[1]), "{carol:?}");
    assert!(texts.iter().any(|t| t.contains("USER=root")), "root is not masked: {texts:?}");
    assert!(texts.iter().any(|t| t.contains("PWD=/srv")), "a working directory is not a secret: {texts:?}");
}

#[test]
fn serials_and_wifi_names_of_the_recorded_inventory_are_known_to_the_redactor() {
    let env = Env::new();
    let inv = json!({
        "schema_version": 1,
        "taken_at": {"wall_ms": T0, "boot_ns": 0},
        "sections": {
            "drives": {"drives": [{"name": "nvme0n1", "model": {"Value": "Samsung SSD 970"},
                "serial": {"Value": "ZQINVSERIAL0042"}, "wwid": {"Value": "eui.00253885ZQWWID99"}}]},
            "network": {"wifi": {"ssid": {"Value": "ZQInventoryNet"}}},
        }
    });
    let messages = vec![
        "nvme nvme0: I/O 12 QID 3 timeout on ZQINVSERIAL0042_part1".to_string(),
        "udisksd: drive /org/freedesktop/UDisks2/drives/Samsung_SSD_970_ZQINVSERIAL0042 gone; roaming away from ZQInventoryNet".to_string(),
        "wwid eui.00253885ZQWWID99 changed".to_string(),
    ];
    let session = session_with_events(&env, &messages, Some(inv));
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let texts = all_event_texts(&mut c, &session).join("\n");
    for leak in ["ZQINVSERIAL0042", "ZQInventoryNet", "ZQWWID99"] {
        assert!(!texts.contains(leak), "{leak} leaked: {texts}");
    }
    // One drive serial, one placeholder, whether bare or inside the UDisks2 path.
    assert_eq!(texts.matches("<serial-1>").count(), 2, "{texts}");
    assert!(texts.contains("Samsung_SSD_970_<serial-1>"), "{texts}");
}

#[test]
fn a_wifi_name_that_one_log_line_gives_away_is_redacted_in_every_other_line() {
    let env = Env::new();
    let messages = vec![
        "wlp3s0: roaming candidate list for CafeZQNetwork is empty".to_string(),
        "device (wlp3s0): Activation: starting connection 'CafeZQNetwork' (b0f1)".to_string(),
        "dhcp4 (wlp3s0): state changed CafeZQNetwork bound".to_string(),
    ];
    let session = session_with_events(&env, &messages, None);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let texts = all_event_texts(&mut c, &session).join("\n");
    assert!(!texts.contains("CafeZQNetwork"), "{texts}");
    assert_eq!(texts.matches("<ssid-1>").count(), 3, "{texts}");
}

/// Planted values and the cut display length: for every offset at which a planted value straddles the cut,
/// no prefix of four or more characters may reach the client. (The server used to cut at 2000 characters
/// and redact afterwards, so `203.0.113.77` came out as `203.` and `plantedhost-7` as `plan`.)
#[test]
fn no_prefix_of_a_planted_value_survives_a_cut_through_it() {
    let env = Env::new();
    let planted: Vec<(&str, String)> = vec![
        ("hostname", "plantedhost-7".to_string()),
        ("public ip", "203.0.113.77".to_string()),
        ("email", "zqmailer.longname@example.org".to_string()),
        ("known serial", "SNPLANT12345X".to_string()),
        ("pattern serial", "ZQSERIALPLANT8877".to_string()),
        ("mac", "aa:bb:cc:dd:ee:77".to_string()),
        ("quoted secret", "ZQsupersecretvalue99".to_string()),
        ("wifi name", "ZQWifiPlanted".to_string()),
    ];
    let wrap = |kind: &str, v: &str| match kind {
        "pattern serial" => format!("serial={v}"),
        "quoted secret" => format!("password=\"{v}\""),
        "wifi name" => format!("connection '{v}'"),
        _ => v.to_string(),
    };
    let cap = hypsicare_mcp::Limits::default().max_message_chars;
    let mut messages = Vec::new();
    let mut meta = Vec::new();
    for (kind, value) in &planted {
        let shown = wrap(kind, value);
        let len = shown.chars().count();
        // Fill so that the shown form starts anywhere from `len + 3` before the cut to just after it.
        for start in (cap.saturating_sub(len + 3))..=(cap + 2) {
            messages.push(format!("{} {shown} and more text after it", "x".repeat(start.saturating_sub(1))));
            meta.push((*kind, value.clone(), start));
        }
    }
    let session = session_with_events(&env, &messages, None);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let texts = all_event_texts(&mut c, &session);
    assert_eq!(texts.len(), messages.len());
    for (text, (kind, value, start)) in texts.iter().zip(&meta) {
        for n in 4..=value.chars().count() {
            let prefix: String = value.chars().take(n).collect();
            assert!(
                !text.contains(&prefix),
                "{kind} prefix `{prefix}` survived a cut at {start}: ...{}",
                &text[text.len().saturating_sub(120)..]
            );
        }
        assert!(text.chars().count() <= cap + 30, "{kind}: {} chars", text.chars().count());
    }
}

#[test]
fn every_free_text_field_is_redacted_before_it_is_cut() {
    let env = Env::new();
    let cap = 2000;
    // A mismatch detail (get_test_result) and an event annotation-like long string, with the host name planted
    // at every offset across the cut.
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    let mut runs = Vec::new();
    for start in (cap - 16)..=(cap + 1) {
        runs.push(a.test_with_mismatch(
            T0 + 30 * SEC + start as i64 * 10,
            T0 + 31 * SEC + start as i64 * 10,
            &format!("{}-{PLANT_HOST}-{PLANT_IP}-end", "y".repeat(start)),
        ));
    }
    let session = a.finish(EndReason::CleanStop);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    for run in runs {
        let r = c.call("get_test_result", json!({"session": session.as_str(), "run": run.0}));
        r.ok();
        let text = all_text(&r);
        for n in 4..=PLANT_HOST.len() {
            assert!(
                !text.contains(&PLANT_HOST[..n]),
                "host prefix `{}` leaked: {}",
                &PLANT_HOST[..n],
                &text[text.len().saturating_sub(300)..]
            );
        }
        for n in 4..=PLANT_IP.len() {
            assert!(!text.contains(&PLANT_IP[..n]), "ip prefix `{}` leaked", &PLANT_IP[..n]);
        }
    }
}

#[test]
fn a_megabyte_message_is_bounded_and_still_redacted() {
    let env = Env::new();
    let huge = format!("{} {PLANT_HOST} {PLANT_IP} end", "z".repeat(1_000_000));
    let session = session_with_events(&env, &[huge, format!("short {PLANT_HOST}")], None);
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let t = std::time::Instant::now();
    let texts = all_event_texts(&mut c, &session);
    assert!(t.elapsed() < std::time::Duration::from_secs(10), "{:?}", t.elapsed());
    assert!(texts.iter().all(|t| t.chars().count() < 2100 && !t.contains("plantedhost") && !t.contains("93.184")));
}

/// The analysis layer used to cut log text at 160 characters before any redactor ran, so a planted value that
/// straddled that cut left a prefix (`198.51.100`, `plantedhos`) in `get_previous_run` evidence and in
/// `get_incident_timeline` titles. Analysis keeps the full text now and every consumer cuts after redacting.
#[test]
fn no_prefix_of_a_planted_value_survives_in_previous_run_and_timeline_text() {
    let env = Env::new();
    let ip = "198.51.100.234";
    let name = "plantedhost-7";
    let mut a = Rec::start_on(&env.store, 1, T0, 'a', host_named(name));
    a.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    for i in 0..60 {
        a.sample(T0 + i * SEC, &[("cpu.total.util", 10.0)]);
    }
    let mut k = 0;
    for planted in [ip, name] {
        for start in 148..=158_usize {
            k += 1;
            let msg = format!("Kernel panic - not syncing: {} {planted} tail", "p".repeat(start));
            let tags = [hypsicare_core::EventTag::Panic];
            a.event(T0 + 60 * SEC + k * 10, Severity::Emergency, EventSource::Kernel, &msg, &tags);
            let msg = format!("{} {planted} tail", "n".repeat(start));
            a.event(T0 + 61 * SEC + k * 10, Severity::Error, EventSource::Kernel, &msg, &[]);
        }
    }
    let session = a.abandon();
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    for (tool, args) in [
        ("get_previous_run", json!({"session": session.as_str()})),
        ("get_incident_timeline", json!({"session": session.as_str()})),
        ("get_incident_report", json!({"session": session.as_str()})),
    ] {
        let r = c.call(tool, args);
        r.ok();
        let text = all_text(&r);
        for value in [ip, name] {
            for n in 6..=value.len() {
                assert!(!text.contains(&value[..n]), "{tool}: prefix `{}` of {value} leaked", &value[..n]);
            }
        }
    }
}

/// Unit names in service changes used to be cut at 64 characters and rewritten (`\x2d` became `_x2d`) before
/// any redactor ran, so the drive serial and the UUIDs in `dev-disk-by...` and `luks` unit names reached the
/// client through the incident report.
#[test]
fn service_change_unit_names_do_not_leak_serials_or_uuids_through_the_incident_report() {
    let env = Env::new();
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    a.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    for i in 0..60 {
        a.sample(T0 + i * SEC, &[("cpu.total.util", 10.0)]);
    }
    let units = [
        r"systemd-fsck@dev-disk-by\x2did-ata\x2dST1000DM003_Z1D5ABCD\x2dpart1.service",
        r"systemd-fsck@dev-disk-by\x2duuid-3f1d2c4b\x2d1111\x2d2222\x2d3333\x2d444455556666.service",
        r"systemd-cryptsetup@luks\x2d7e2a9c11\x2d1111\x2d2222\x2d3333\x2d555566667777.service",
        "padpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpadpad@198.51.100.234.service",
    ];
    for (i, u) in units.iter().enumerate() {
        a.service_change(T0 + 50 * SEC + i as i64 * SEC, u, "active/running", "failed/failed");
    }
    a.service_change(T0 + 55 * SEC, "quiet.service", "inactive/dead", "active/running");
    let session = a.abandon();
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let r = c.call("get_incident_report", json!({"session": session.as_str()}));
    r.ok();
    let text = all_text(&r);
    assert!(text.contains("fsck"), "the finding must be there: {text}");
    for leak in ["Z1D5ABCD", "3f1d2c4b", "444455556666", "7e2a9c11", "555566667777", "198.51.100"] {
        assert!(!text.contains(leak), "{leak} leaked: {text}");
    }
}

/// A boot that ended in a storm of kernel reports used to make `get_previous_run` answer "too large", with no way
/// to narrow it: the report lists the first and last items of each kind and counts the rest.
#[test]
fn get_previous_run_answers_for_a_boot_that_ended_in_a_burst_of_lockup_reports() {
    let env = Env::new();
    let mut a = Rec::start(&env.store, 1, T0, 'a');
    a.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    for i in 0..60 {
        a.sample(T0 + i * SEC, &[("cpu.total.util", 10.0)]);
    }
    for i in 0..400 {
        let msg = format!("watchdog: BUG: soft lockup - CPU#{} stuck for 22s! {}", i % 16, "x".repeat(300));
        a.event(T0 + 59 * SEC + i, Severity::Error, EventSource::Kernel, &msg, &[hypsicare_core::EventTag::Lockup]);
    }
    let session = a.abandon();
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let r = c.call("get_previous_run", json!({"session": session.as_str()}));
    r.ok();
    assert!(all_text(&r).contains("not itemised"), "{}", all_text(&r));
}
