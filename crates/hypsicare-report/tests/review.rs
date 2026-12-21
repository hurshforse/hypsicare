//! Regression tests for the independent review: inventory-change leaks, hostile-input cost and cancellation,
//! part bounds for every kind of part, hidden-character splitting, the default redaction policy, and the
//! deletion of a previous export through symlinks or a forged marker.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;

use common::*;
use hypsicare_analyze::{
    Query, Scope,
    incident::{IncidentRequest, build_incident},
};
use hypsicare_core::{
    CancelToken, EndReason, EventSource, RedactionContext, Redactor, Severity, TestKind, TestMismatch, TestResult,
    TestSpec, Verdict,
};
use hypsicare_report::{
    ExportRequest, ExportScope, Layout, MissingKind, ReportError, Scrub, export, preview, preview_with, snippet,
};
use std::path::Path;
use std::time::{Duration, Instant};

const DRIVE_SERIAL: &str = "S4EWNX0M999999";
const OLD_PASSWORD: &str = "hunter2-old";
const NEW_PASSWORD: &str = "hunter2-new";
const READING_SERIAL: &str = "WD-WCC4E7KEYONLY";

fn inventory_json(firmware: &str, password: &str) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "sections": {
            "kernel": { "release": "6.0.0-test" },
            "drives": [
                { "name": "nvme0n1", "model": "Samsung SSD 970", "serial": DRIVE_SERIAL, "firmware_rev": firmware },
                { "name": "sda", "model": "WDC WD40", "serial": { "Value": READING_SERIAL }, "firmware_rev": firmware }
            ],
            "net": { "wifi": { "password": password, "channel": 36 } }
        }
    })
}

/// A session whose two inventory snapshots differ in a drive firmware revision and a Wi-Fi password, with no
/// serial number known to the redactor (only the keys identify them).
fn inventory_store() -> (Env, hypsicare_core::SessionId) {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 5.0)]);
    r.inventory(T0 + 2 * SEC, inventory_json("1B2QEXM7", OLD_PASSWORD));
    r.kernel(T0 + 10 * SEC, Severity::Info, "boot complete", &[]);
    r.inventory(T0 + 20 * SEC, inventory_json("2B2QEXM7", NEW_PASSWORD));
    let id = r.finish(EndReason::CleanStop);
    (e, id)
}

fn all_text(dir: &Path) -> String {
    read_tree(dir).into_iter().map(|(_, t)| t).collect::<Vec<_>>().join("\n")
}

fn unescaped(s: &str) -> String {
    s.replace('\\', "")
}

#[test]
fn key_identified_values_in_inventory_changes_never_leak() {
    let (e, id) = inventory_store();
    // The incident report really has inventory changes in it (otherwise this would test half the leak).
    let q = Query::new(&e.store, Scope::session(id.clone()));
    let report = build_incident(&q, &IncidentRequest::new(id.clone())).unwrap();
    let changes = &report.what_changed.inventory.as_ref().expect("inventory comparison").changes;
    let raw: String = changes.iter().map(|c| format!("{c:?}")).collect();
    assert!(raw.contains(DRIVE_SERIAL) && raw.contains(OLD_PASSWORD), "the analysis puts them in the paths: {raw}");

    // Default policy, empty context: serials are only identified by their keys.
    for layout in [Layout::SingleFile, Layout::Directory] {
        let mut req = pure_everything();
        req.options.layout = layout;
        let dest = e.tmp.path().join(format!("inv-{layout:?}"));
        let res = export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
        let text = all_text(&dest);
        for secret in [DRIVE_SERIAL, OLD_PASSWORD, NEW_PASSWORD, READING_SERIAL] {
            assert!(!unescaped(&text).contains(secret), "{secret} written ({layout:?})");
            assert!(!format!("{res:?}").contains(secret));
        }
        // Still useful: the drive and the field that changed, and that the password changed.
        assert!(text.contains("firmware_rev") && text.contains("Samsung SSD 970"), "{text}");
        assert!(text.contains("wifi.password"), "{text}");
        // Two different secrets stay two different placeholders.
        let row = text.lines().find(|l| l.contains("wifi.password") && l.contains("Changed")).unwrap();
        let ph: Vec<&str> = row.split("secret-").skip(1).map(|x| x.split('>').next().unwrap()).collect();
        assert!(ph.len() >= 2 && ph[0] != ph[1], "{row}");
        // The preview reports what the export wrote.
        let p = preview(&e.store, &req).unwrap();
        assert!(!format!("{p:?}").contains(DRIVE_SERIAL));
        assert!(p.redactions.total() > 0);
    }
    // The clipboard snippet shares the renderer.
    let red = Redactor::new();
    let md = snippet::incident_to_markdown(&report, Some(&red));
    for secret in [DRIVE_SERIAL, OLD_PASSWORD, NEW_PASSWORD, READING_SERIAL] {
        assert!(!unescaped(&md).contains(secret), "{secret} in snippet:\n{md}");
    }
    assert!(md.contains("firmware_rev"));
}

#[test]
fn hostile_escape_floods_cost_milliseconds() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let flood = "\u{1b}]".repeat(100_000); // 200 kB, no terminator
    for i in 0..16 {
        r.event(T0 + i * SEC, Severity::Warning, EventSource::Journal, &format!("{flood} token ghp_{i}"), &[]);
    }
    r.finish(EndReason::CleanStop);
    let req = pure_everything();
    let t = Instant::now();
    let p = preview(&e.store, &req).unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "16 hostile events took {:?}", t.elapsed());
    assert_eq!(p.counts.events, 16);
}

#[test]
fn cancellation_is_polled_per_event_row_not_per_page() {
    // One page of 200 events whose messages are 16 kB of addresses each: many seconds of work in a debug
    // build (about 90 ms per message), which a check once per page would not interrupt.
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let msg = "10.1.2.3 aa:bb:cc:dd:ee:ff user=x ".repeat(480);
    for i in 0..200 {
        r.event(T0 + i, Severity::Warning, EventSource::Journal, &format!("{msg}{i}"), &[]);
    }
    r.finish(EndReason::CleanStop);
    let req = pure_everything();
    let cancel = CancelToken::new();
    let cancelled_at: std::sync::Arc<std::sync::Mutex<Option<Instant>>> = std::sync::Arc::default();
    let (c2, at2) = (cancel.clone(), cancelled_at.clone());
    let mut armed = false;
    let r = preview_with(&e.store, &req, &cancel, &mut |p| {
        if !armed && p.section == Some(hypsicare_report::SectionKind::Events) {
            armed = true;
            let (c3, at3) = (c2.clone(), at2.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                *at3.lock().unwrap() = Some(Instant::now());
                c3.cancel();
            });
        }
    });
    let back = Instant::now();
    assert!(matches!(r, Err(ReportError::Cancelled)), "{r:?}");
    let at = cancelled_at.lock().unwrap().expect("the timer fired");
    assert!(
        back.duration_since(at) < Duration::from_millis(1000),
        "stopped {:?} after the cancel",
        back.duration_since(at)
    );
}

#[test]
fn zero_width_and_control_characters_cannot_split_a_secret() {
    let s = Scrub::new(Redactor::new(), true);
    for split in ["\u{200b}", "\u{202e}", "\0", "\u{e000}", "\u{feff}", "\u{1b}[0m"] {
        let line = format!("token ghp_0123456789abcd{split}efghijklmnopqrstuvwxyzAB end");
        for out in [s.plain(&line), s.code(&line), s.cell(&line), s.block(&line, "text")] {
            assert!(!unescaped(&out).contains("ghp_0123456789abcd"), "{split:?}: {out}");
            assert!(!unescaped(&out).contains("efghijklmnopqrstuvwxyzAB"), "{split:?}: {out}");
        }
    }
    // The removed characters are named, and a line without a secret keeps them visible in place.
    let out = s.plain("token ghp_0123456789abcd\u{200b}efghijklmnopqrstuvwxyzAB");
    assert!(out.contains("hidden character(s) removed") && out.contains("U+200B"), "{out}");
    assert_eq!(s.plain("a\u{202e}b"), "a\u{27e8}U+202E\u{27e9}b");
    // One redaction pass per field: the counts equal what was written.
    let s = Scrub::new(Redactor::new(), true);
    let _ = s.plain("token ghp_0123456789abcd\u{200b}efghijklmnopqrstuvwxyzAB");
    assert_eq!(s.counts().total(), 1);
}

fn many_long_tests(e: &Env, n: u32, mismatches: usize) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let long = |c: char| format!("{} | `` ``` # [x](y) <b> {}", c.to_string().repeat(400), c.to_string().repeat(400));
    for i in 0..n {
        let run = r.next_run();
        let start = T0 + i64::from(i) * 100 * SEC;
        r.test_started(&run, TestKind::Ram, &format!("test {i} {}", long('n')), start);
        let mut res = TestResult::with_verdict(
            run,
            TestSpec::new(TestKind::Ram, long('n')),
            ts(start),
            ts(start + 10 * SEC),
            Verdict::VerifiedErrors { count: mismatches as u64 },
        );
        for m in 0..mismatches {
            res.mismatches.push(TestMismatch {
                ts: ts(start + 1000 + m as i64),
                worker: 0,
                location: long('l'),
                expected: long('e'),
                actual: long('a'),
                detail: long('d'),
            });
        }
        res.notes.push(long('z'));
        r.test_finished_result(res);
    }
    r.finish(EndReason::CleanStop);
}

#[test]
fn every_kind_of_part_is_bounded_by_max_part_bytes() {
    let e = env();
    many_long_tests(&e, 12, 30);
    let mut req = pure_everything();
    req.options.layout = Layout::Directory;
    req.options.max_part_bytes = 16 * 1024;
    let dest = e.tmp.path().join("bounded");
    let res = export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let tests: Vec<_> = res.files.iter().filter(|f| f.path.contains("/tests-")).collect();
    assert!(tests.len() >= 8, "12 tests with 30 long mismatches each must span many files: {}", tests.len());
    assert!(!res.files.iter().any(|f| f.path.ends_with("/tests.md")));
    // The documented bound: a part exceeds the limit by at most one line (a line is under 32 KiB).
    for f in res.files.iter().filter(|f| f.path != "index.md") {
        assert!(f.bytes <= 16 * 1024 + 32 * 1024, "{} has {} bytes", f.path, f.bytes);
    }
    // Every test is in exactly one file, tables repeat their header, and every link resolves.
    let text = all_text(&dest);
    for i in 1..=12 {
        assert_eq!(text.matches(&format!("### Test S1-T{i:02}\n")).count(), 1, "test {i}");
    }
    assert!(assert_links_resolve(&dest) > 12);
    for (p, t) in read_tree(&dest).iter().filter(|(p, _)| p.contains("/tests-00") && !p.ends_with("001.md")) {
        if t.contains("| Time (UTC) |") || t.contains("| Ref |") {
            assert!(t.contains("| --- |"), "{p}");
        }
        assert!(t.contains("Continued from the previous file") || t.contains("### Test"), "{p}");
    }
    // The preview says the same.
    let p = preview(&e.store, &req).unwrap();
    assert_eq!(p.files, res.files);
}

#[test]
fn the_missing_data_list_is_bounded_in_size() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    let long = "x".repeat(5000);
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 1.0)]);
    for i in 0..30 {
        r.gap(T0 + 10 * SEC + i * 1000, T0 + 10 * SEC + i * 1000 + 500, &format!("{long}{i}"));
    }
    r.abandon();
    let p = preview(&e.store, &pure_everything()).unwrap();
    let gaps: Vec<_> = p.missing.iter().filter(|m| m.kind == MissingKind::Gap).collect();
    assert!(gaps.len() >= 20);
    assert!(gaps.iter().all(|m| m.detail.chars().count() < 400), "{}", gaps[0].detail.len());
}

#[test]
fn the_default_policy_is_explicit_about_what_it_does_not_know() {
    let e = env();
    small_session(&e.store, 1, "pol");
    // Patterns only: the preview warns.
    let mut req = pure_everything();
    let p = preview(&e.store, &req).unwrap();
    assert!(p.warnings.iter().any(|w| w.contains("Redaction knows nothing about this machine")), "{:?}", p.warnings);
    // With a user name known, it does not.
    req.redaction.context = RedactionContext::new().with_username(USERNAME);
    let p = preview(&e.store, &req).unwrap();
    assert!(!p.warnings.iter().any(|w| w.contains("knows nothing")), "{:?}", p.warnings);
    // `ExportRequest::new` reads this machine's identifiers; `for_root` reads them through a root.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("proc/sys/kernel")).unwrap();
    std::fs::write(tmp.path().join("proc/sys/kernel/hostname"), "fixture-box-9\n").unwrap();
    let req = ExportRequest::for_root(ExportScope::Everything, &hypsicare_core::SysRoot::new(tmp.path()));
    assert!(req.redaction.context.hostnames.contains(&"fixture-box-9".to_string()));
    let this = ExportRequest::everything();
    if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        assert!(this.redaction.context.hostnames.contains(&h.trim().to_string()));
    }
}

#[test]
fn a_previous_export_behind_a_symlink_is_never_deleted_through_it() {
    // Repro A of the review, through the public API.
    let e = env();
    small_session(&e.store, 1, "symlink");
    let dest = e.tmp.path().join("dest");
    let mut dir = pure_everything();
    dir.options.layout = Layout::Directory;
    let first = export(&e.store, &dir, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let outside = e.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let mut planted = Vec::new();
    for f in first.files.iter().filter(|f| f.path.starts_with("sessions/")) {
        let to = outside.join(f.path.strip_prefix("sessions/").unwrap());
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, b"outside data").unwrap();
        planted.push(to);
    }
    assert!(planted.len() >= 5);
    std::fs::remove_dir_all(dest.join("sessions")).unwrap();
    std::os::unix::fs::symlink(&outside, dest.join("sessions")).unwrap();
    let mut single = pure_everything();
    single.options.layout = Layout::SingleFile;
    let r = export(&e.store, &single, &dest, &CancelToken::new(), &mut |_| {});
    assert!(matches!(r, Err(ReportError::UnsafeDestination(_))), "{r:?}");
    for p in &planted {
        assert_eq!(std::fs::read(p).unwrap(), b"outside data", "{} was touched", p.display());
    }
    assert!(planted[0].parent().unwrap().is_dir());
    assert!(!dest.join("hypsicare-export.md").exists());
}

#[test]
fn a_forged_marker_cannot_delete_foreign_files() {
    // Repro B of the review, through the public API.
    let e = env();
    small_session(&e.store, 1, "forged");
    let dest = e.tmp.path().join("dest");
    std::fs::create_dir(&dest).unwrap();
    let outside = e.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("victim.txt"), b"victim").unwrap();
    std::fs::write(dest.join("mine.txt"), b"mine").unwrap();
    std::os::unix::fs::symlink(&outside, dest.join("link")).unwrap();
    std::fs::write(
        dest.join(hypsicare_report::MARKER_FILE),
        br#"{"format":"hypsicare-export","version":1,"complete":true,"layout":"directory","files":["mine.txt","link/victim.txt"]}"#,
    )
    .unwrap();
    let go = |allow: bool| {
        let mut req = pure_everything();
        req.options.allow_non_empty_destination = allow;
        export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {})
    };
    assert!(matches!(go(false), Err(ReportError::DestinationNotEmpty(_))));
    assert_eq!(std::fs::read(dest.join("mine.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(outside.join("victim.txt")).unwrap(), b"victim");
    // Even with permission, files that are not verifiably the previous export's are kept.
    go(true).unwrap();
    assert_eq!(std::fs::read(dest.join("mine.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(outside.join("victim.txt")).unwrap(), b"victim");
}

#[test]
fn the_session_summary_is_cut_to_size_too() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 1.0)]);
    for i in 0..60 {
        let reason = format!("{} | ` ``` # [x](y) {} {i}", "g".repeat(1200), "h".repeat(1200));
        r.gap(T0 + 10 * SEC + i * 1000, T0 + 10 * SEC + i * 1000 + 500, &reason);
    }
    for i in 0..40 {
        r.service_change(T0 + 200 * SEC + i, &format!("{}{i}.service", "u".repeat(250)), &"a".repeat(250), "failed");
    }
    r.abandon();
    let mut req = pure_everything();
    req.options.layout = Layout::Directory;
    req.options.max_part_bytes = 16 * 1024;
    let dest = e.tmp.path().join("summary");
    let res = export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let pieces: Vec<_> = res.files.iter().filter(|f| f.path.contains("/summary-")).collect();
    assert!(pieces.len() >= 4, "{:?}", res.files.iter().map(|f| (&f.path, f.bytes)).collect::<Vec<_>>());
    assert!(!res.files.iter().any(|f| f.path.ends_with("/summary.md")));
    for f in &pieces {
        assert!(f.bytes <= 16 * 1024 + 32 * 1024, "{} has {} bytes", f.path, f.bytes);
    }
    assert!(assert_links_resolve(&dest) > 3);
    let index = read_tree(&dest).into_iter().find(|(p, _)| p == "index.md").unwrap().1;
    assert!(index.contains("summary-001.md") && index.contains("summary-002.md"));
}
