//! Classifier corpus: real-looking kernel and journal lines per class, plus benign lookalikes that must
//! not match. The corpus lives in `tests/corpus/*.tsv` so it can grow without touching code.
//!
//! In the corpus the process column states the provenance the reader would have established: `kernel`
//! means "arrived with `_TRANSPORT=kernel`", `systemd` means "logged by PID 1"; anything else is a
//! user-space process. Scoped patterns trust provenance only, never the name a sender gives itself.

use hypsicare_sysmgmt::events::{Classifier, ClassifyInput, EventClass, Scope, builtin_specs, event_from_journal_json};
use serde_json::json;
use std::collections::BTreeSet;

fn rows(text: &str) -> Vec<Vec<&str>> {
    text.lines().filter(|l| !l.trim().is_empty() && !l.starts_with('#')).map(|l| l.split('\t').collect()).collect()
}

fn classify(process: &str, message: &str) -> Vec<EventClass> {
    Classifier::builtin()
        .classify(ClassifyInput {
            message,
            process: Some(process),
            kernel: process == "kernel",
            systemd: process == "systemd",
        })
        .into_iter()
        .map(|c| c.class)
        .collect()
}

#[test]
fn every_positive_line_gets_its_class() {
    let text = include_str!("corpus/positive.tsv");
    let rows = rows(text);
    assert!(rows.len() >= 120, "corpus too small: {}", rows.len());
    let mut seen = BTreeSet::new();
    let mut failures = Vec::new();
    for r in &rows {
        assert_eq!(r.len(), 3, "bad corpus row {r:?}");
        // The first column lists every class the line must get, comma separated: the set must match
        // exactly, so a pattern that over-matches (one incident reported as two classes) is caught.
        let mut want: Vec<EventClass> = r[0]
            .split(',')
            .map(|id| EventClass::from_id(id).unwrap_or_else(|| panic!("unknown class id {id}")))
            .collect();
        want.sort();
        seen.extend(want.iter().copied());
        let got = classify(r[1], r[2]);
        if got != want {
            failures.push(format!("{} <- [{}] {}  (got {got:?})", r[0], r[1], r[2]));
        }
    }
    assert!(failures.is_empty(), "{} misclassified:\n{}", failures.len(), failures.join("\n"));
    for c in EventClass::ALL {
        assert!(seen.contains(&c), "corpus has no line for {c:?}");
    }
}

#[test]
fn per_class_corpus_depth() {
    let text = include_str!("corpus/positive.tsv");
    for c in EventClass::ALL {
        let n = rows(text).iter().filter(|r| r[0].split(',').any(|id| id == c.id())).count();
        assert!(n >= 3, "{c:?} has only {n} corpus lines");
    }
}

#[test]
fn benign_lookalikes_do_not_match() {
    let text = include_str!("corpus/benign.tsv");
    let rows = rows(text);
    assert!(rows.len() >= 40, "benign corpus too small: {}", rows.len());
    let mut failures = Vec::new();
    for r in &rows {
        assert_eq!(r.len(), 2, "bad corpus row {r:?}");
        let got = classify(r[0], r[1]);
        if !got.is_empty() {
            failures.push(format!("[{}] {}  (matched {got:?})", r[0], r[1]));
        }
    }
    assert!(failures.is_empty(), "{} false positives:\n{}", failures.len(), failures.join("\n"));
}

fn journal_line(transport: &str, ident: &str, uid: u32, pid: u32, comm: &str, message: &str) -> hypsicare_core::Event {
    event_from_journal_json(&json!({
        "__CURSOR": "s=1;i=1",
        "__REALTIME_TIMESTAMP": "1797735093352842",
        "__MONOTONIC_TIMESTAMP": "5",
        "_BOOT_ID": "189bff635f8a467082e6b9d112526aff",
        "_TRANSPORT": transport,
        "SYSLOG_IDENTIFIER": ident,
        "_UID": uid.to_string(),
        "_PID": pid.to_string(),
        "_COMM": comm,
        "MESSAGE": message,
    }))
    .expect("event")
}

fn any_scope_only() -> Classifier {
    Classifier::new(builtin_specs().into_iter().filter(|s| s.scope == Scope::Any).collect()).expect("compiles")
}

/// An unprivileged user can write any `SYSLOG_IDENTIFIER` (`logger -t kernel`). Every scoped corpus line,
/// sent as such a spoof, must classify exactly like unscoped text: only `Scope::Any` patterns may fire.
#[test]
fn spoofed_kernel_and_systemd_identifiers_do_not_gain_scope() {
    let any = any_scope_only();
    let text = include_str!("corpus/positive.tsv");
    let mut checked = 0;
    for r in rows(text).iter().filter(|r| r[1] == "kernel" || r[1] == "systemd") {
        for (transport, ident, comm, pid) in [
            ("syslog", r[1], "logger", 4242),
            ("journal", r[1], r[1], 4243),
            ("syslog", "systemd", "systemd", 4244),
            ("syslog", "kernel", "kernel", 4245),
            ("stdout", "kernel", "sh", 4246),
        ] {
            let e = journal_line(transport, ident, 1000, pid, comm, r[2]);
            let got: Vec<EventClass> = Classifier::builtin().classify_event(&e).into_iter().map(|c| c.class).collect();
            let want: Vec<EventClass> = any
                .classify(ClassifyInput { message: r[2], process: None, kernel: false, systemd: false })
                .into_iter()
                .map(|c| c.class)
                .collect();
            assert_eq!(got, want, "spoof as {ident}/{transport} gained scope: {}", r[2]);
            assert_ne!(e.source, hypsicare_core::EventSource::Kernel);
            assert_ne!(e.source, hypsicare_core::EventSource::Service);
            checked += 1;
        }
    }
    assert!(checked > 500, "spoof corpus too small: {checked}");
}

/// The same text with genuine provenance still classifies, so the test above cannot pass by classifying nothing.
#[test]
fn genuine_provenance_keeps_scope() {
    let e = journal_line("kernel", "kernel", 0, 0, "swapper", "BUG: soft lockup - CPU#1 stuck for 22s! [x:1]");
    assert_eq!(e.source, hypsicare_core::EventSource::Kernel);
    assert!(e.tags.contains(&hypsicare_core::EventTag::Lockup));
    let e = journal_line("journal", "systemd", 0, 1, "systemd", "foo.service: Failed with result 'exit-code'.");
    assert_eq!(e.source, hypsicare_core::EventSource::Service);
    assert!(e.tags.contains(&hypsicare_core::EventTag::UnitFailed));
}
