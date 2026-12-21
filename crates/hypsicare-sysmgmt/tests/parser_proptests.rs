//! Property tests for every parser that touches untrusted text: journald JSON, `/dev/kmsg`, log-file lines,
//! pstore dumps, `systemctl` JSON and `show` output, `modinfo`, modprobe configuration, module-alias globs
//! and PSI. They check that nothing panics on arbitrary input and that the security-relevant invariants
//! hold (provenance only from trusted fields, bounded output, no data invented from garbage).

use hypsicare_core::{CancelToken, EventSource, Reading, SysRoot};
use hypsicare_sysmgmt::MAX_MESSAGE_BYTES;
use hypsicare_sysmgmt::devices::{
    glob_match, normalize_module, parse_cmdline_blacklist, parse_modinfo, parse_modprobe_conf,
};
use hypsicare_sysmgmt::events::{
    Classifier, ClassifyInput, EventQuery, EventSourceReader, LocalZone, LogFormat, LogTimeConfig, PstoreReader, Scope,
    builtin_specs, event_from_journal_json, parse_kmsg_stream, parse_log_line, parse_log_line_in_zone,
    parse_pstore_reason,
};
use hypsicare_sysmgmt::services::{
    ServiceScope, parse_show_blocks, parse_systemctl_unit_files, parse_systemctl_units, valid_unit_name,
};
use hypsicare_sysmgmt::stability::parse_psi;
use proptest::prelude::*;
use serde_json::{Map, Value, json};

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| json!(n)),
        "\\PC{0,60}".prop_map(Value::String),
        proptest::collection::vec(any::<u8>(), 0..40).prop_map(|b| json!(b)),
    ];
    leaf.prop_recursive(2, 16, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            proptest::collection::vec(("[A-Z_]{1,12}", inner), 0..4)
                .prop_map(|kv| Value::Object(kv.into_iter().collect::<Map<String, Value>>())),
        ]
    })
}

fn journal_entry() -> impl Strategy<Value = Value> {
    (
        json_value(),
        prop_oneof![Just("kernel".to_string()), Just("syslog".to_string()), Just("journal".to_string()), "\\PC{0,12}"],
        "\\PC{0,24}",
        prop_oneof![Just("1".to_string()), Just("0".to_string()), "[0-9]{1,6}", "\\PC{0,6}"],
        json_value(),
        proptest::collection::vec(("[A-Z_]{1,16}", json_value()), 0..6),
    )
        .prop_map(|(message, transport, ident, pid, uid, extra)| {
            let mut m: Map<String, Value> = extra.into_iter().collect();
            m.insert("__REALTIME_TIMESTAMP".into(), json!("1797735093352842"));
            m.insert("_TRANSPORT".into(), json!(transport));
            m.insert("SYSLOG_IDENTIFIER".into(), json!(ident));
            m.insert("_PID".into(), json!(pid));
            m.insert("_UID".into(), uid);
            m.insert("MESSAGE".into(), message);
            Value::Object(m)
        })
}

fn any_scope_only() -> Classifier {
    Classifier::new(builtin_specs().into_iter().filter(|s| s.scope == Scope::Any).collect()).expect("compiles")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn journal_json_never_panics_and_provenance_comes_only_from_trusted_fields(v in journal_entry()) {
        let Some(e) = event_from_journal_json(&v) else { return Ok(()) };
        prop_assert!(e.message.len() <= MAX_MESSAGE_BYTES + 128);
        let transport = v["_TRANSPORT"].as_str().unwrap_or_default();
        let pid: Option<u32> = v["_PID"].as_str().and_then(|p| p.trim().parse().ok());
        prop_assert_eq!(e.source == EventSource::Kernel, transport == "kernel");
        if transport != "kernel" {
            prop_assert_eq!(e.source == EventSource::Service, pid == Some(1));
        }
        // An event without kernel or PID 1 provenance classifies exactly like unscoped text.
        if !matches!(e.source, EventSource::Kernel | EventSource::Service) {
            let want = any_scope_only()
                .classify(ClassifyInput { message: &e.message, process: None, kernel: false, systemd: false });
            let got = Classifier::builtin().classify_event(&e);
            prop_assert_eq!(got, want);
        }
    }

    #[test]
    fn arbitrary_json_values_never_panic_the_journal_decoder(v in json_value()) {
        let _ = event_from_journal_json(&v);
    }

    #[test]
    fn kmsg_stream_accounts_for_every_line(data in proptest::collection::vec(any::<u8>(), 0..600)) {
        let (recs, bad) = parse_kmsg_stream(&data);
        let lines = data.split(|b| *b == b'\n').filter(|l| !l.is_empty() && l[0] != b' ').count() as u64;
        prop_assert!(recs.len() as u64 + bad <= lines + 1, "{} records + {} malformed from {} lines", recs.len(), bad, lines);
        for r in &recs {
            prop_assert!(r.level <= 7);
        }
    }

    #[test]
    fn kmsg_structured_records_round_trip(
        pri in 0u32..192, seq in 0u64..1_000_000, usec in 0u64..10_000_000_000, msg in "[^\\n\\x00]{0,80}"
    ) {
        let line = format!("{pri},{seq},{usec},-;{msg}\n");
        let (recs, bad) = parse_kmsg_stream(line.as_bytes());
        prop_assert_eq!(bad, 0);
        prop_assert_eq!(recs.len(), 1);
        prop_assert_eq!(u32::from(recs[0].level), pri & 7);
        prop_assert_eq!(u32::from(recs[0].facility), pri >> 3);
        prop_assert_eq!(recs[0].seq, seq);
        prop_assert_eq!(&recs[0].message, &msg);
    }

    #[test]
    fn log_lines_never_panic_in_any_format_or_zone(line in "\\PC{0,200}") {
        let cfg = LogTimeConfig::now();
        let zone = LocalZone::posix("CET-1CEST,M3.5.0,M10.5.0/3");
        for fmt in [LogFormat::Auto, LogFormat::Syslog, LogFormat::Iso, LogFormat::Dmesg, LogFormat::DmesgCtime] {
            let _ = parse_log_line(&line, fmt, &cfg);
            let _ = parse_log_line_in_zone(&line, fmt, &cfg, zone.as_ref());
        }
    }

    #[test]
    fn structured_syslog_lines_parse_to_the_stamp_they_state(
        mon in 0usize..12, day in 1u32..=28, h in 0u32..24, m in 0u32..60, s in 0u32..60,
        tag in "[a-z][a-z0-9_-]{0,12}", pid in 1u32..99999, msg in "[ -~]{0,60}"
    ) {
        const MONTHS: [&str; 12] = ["Jan","Feb","Mar","Apr","May","Jun","Jul","Aug","Sep","Oct","Nov","Dec"];
        let line = format!("{} {day:2} {h:02}:{m:02}:{s:02} host {tag}[{pid}]: {msg}", MONTHS[mon]);
        let cfg = LogTimeConfig { reference_ms: 1_800_000_000_000, utc_offset_secs: 0, boot_clock: None };
        let p = parse_log_line(&line, LogFormat::Syslog, &cfg).expect("well-formed line");
        prop_assert_eq!(p.process.as_deref(), Some(tag.as_str()));
        prop_assert_eq!(p.pid, Some(pid));
        prop_assert_eq!(p.wall_ms.rem_euclid(86_400_000) / 1000, i64::from(h * 3600 + m * 60 + s));
    }

    #[test]
    fn pstore_reason_never_panics(line in "\\PC{0,80}") {
        let _ = parse_pstore_reason(&line);
    }

    #[test]
    fn systemctl_json_never_panics_and_only_valid_unit_names_survive(text in "\\PC{0,300}") {
        for u in parse_systemctl_units(&text, ServiceScope::System).unwrap_or_default() {
            prop_assert!(valid_unit_name(&u.name, true));
        }
        let _ = parse_systemctl_unit_files(&text);
    }

    #[test]
    fn systemctl_json_rows_with_arbitrary_names(names in proptest::collection::vec("\\PC{0,40}", 0..8)) {
        let rows: Vec<Value> = names
            .iter()
            .map(|n| json!({"unit": n, "load": "loaded", "active": "active", "sub": "running", "description": n}))
            .collect();
        let text = Value::Array(rows).to_string();
        for u in parse_systemctl_units(&text, ServiceScope::User).expect("array") {
            prop_assert!(valid_unit_name(&u.name, true), "{:?}", u.name);
        }
    }

    #[test]
    fn show_blocks_have_clean_keys(text in "\\PC{0,400}") {
        for b in parse_show_blocks(&text) {
            for k in b.keys() {
                prop_assert!(!k.is_empty() && k.bytes().all(|c| c.is_ascii_alphanumeric()));
            }
        }
    }

    #[test]
    fn modinfo_and_modprobe_config_never_panic(text in "\\PC{0,400}") {
        let _ = parse_modinfo(&text);
        let _ = parse_modprobe_conf(&text, "/etc/modprobe.d/x.conf");
        let _ = parse_cmdline_blacklist(&text);
        let n = normalize_module(&text);
        prop_assert!(!n.contains('-'));
    }

    #[test]
    fn glob_match_laws(text in "[ -~]{0,60}", pat in "[ -~]{0,30}") {
        let _ = glob_match(&pat, &text);
        // A pattern without wildcards matches exactly itself; `*` matches everything.
        let literal: String = pat.chars().filter(|c| !matches!(c, '*' | '?' | '[' | ']' | '\\')).collect();
        prop_assert!(glob_match(&literal, &literal));
        prop_assert!(glob_match("*", &text));
        let (with_star, extended) = (format!("{literal}*"), format!("{literal}{text}"));
        prop_assert!(glob_match(&with_star, &extended));
        if !text.is_empty() {
            prop_assert!(!glob_match(&literal, &extended));
        }
    }

    #[test]
    fn psi_never_panics_and_values_are_sane(text in "\\PC{0,200}") {
        let r = parse_psi(&text);
        for l in [r.some, r.full] {
            if let Reading::Value(v) = l {
                prop_assert!(v.avg10.is_finite() && v.avg10 >= 0.0);
                prop_assert!(v.avg300.is_finite() && v.avg300 >= 0.0);
            }
        }
    }

    #[test]
    fn psi_structured_lines_round_trip(a in 0.0f64..100.0, b in 0.0f64..100.0, c in 0.0f64..100.0, t in any::<u64>()) {
        let text = format!("some avg10={a:.2} avg60={b:.2} avg300={c:.2} total={t}\n");
        let r = parse_psi(&text);
        let v = r.some.value().copied().expect("parsed");
        prop_assert_eq!(v.total_us, t);
        prop_assert!((v.avg300 - c).abs() < 0.006);
        prop_assert!(r.full.is_unavailable());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn pstore_reader_survives_arbitrary_dump_content(body in proptest::collection::vec(any::<u8>(), 0..2000)) {
        let d = tempfile::tempdir().expect("tmp");
        let root = SysRoot::new(d.path());
        std::fs::create_dir_all(root.path("/sys/fs/pstore")).expect("mkdir");
        std::fs::write(root.path("/sys/fs/pstore/dmesg-efi-1"), &body).expect("w");
        let lines = body.split(|b| *b == b'\n').count();
        if let Reading::Value(b) = PstoreReader::new(&root).read(&EventQuery::default(), &CancelToken::new()) {
            prop_assert!(b.events.len() <= lines + 1);
            for e in &b.events {
                prop_assert!(e.origin.locator.starts_with("dmesg-efi-1:"));
                prop_assert!(e.message.len() <= MAX_MESSAGE_BYTES + 128);
            }
        }
    }
}
