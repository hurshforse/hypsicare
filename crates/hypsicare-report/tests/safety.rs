//! Redaction, cancellation, destination safety, permissions and the clipboard snippets.
#![allow(clippy::unwrap_used, missing_docs)]

mod common;

use common::*;
use hypsicare_analyze::{
    Query, Scope,
    incident::{IncidentRequest, build_incident},
};
use hypsicare_core::{
    CancelToken, RedactionContext, Redactor, TestKind, TestResult, TestRunId, TestSpec, Timestamp, Verdict,
};
use hypsicare_report::{ExportRequest, ExportScope, Layout, Phase, ReportError, export, snippet};
use std::os::unix::fs::PermissionsExt;

const PLANTED: [&str; 6] = [HOSTNAME, USERNAME, MAC, PUBLIC_IP, SERIAL, TOKEN];

fn request(layout: Layout) -> ExportRequest {
    let mut r = pure_everything();
    r.redaction.context = RedactionContext::new().with_username(USERNAME).with_serial(SERIAL);
    r.options.layout = layout;
    r
}

#[test]
fn planted_values_never_reach_a_written_byte_and_placeholders_are_stable() {
    let e = env();
    small_session(&e.store, 1, "red");
    small_session(&e.store, 2, "red");
    for layout in [Layout::SingleFile, Layout::Directory] {
        let dest = e.tmp.path().join(format!("red-{layout:?}"));
        let res = export(&e.store, &request(layout), &dest, &CancelToken::new(), &mut |_| {}).unwrap();
        assert!(res.redactions.total() > 0);
        let bytes = unescaped(&all_bytes(&dest));
        for v in PLANTED {
            assert!(!contains(&bytes, v), "{v} leaked in {layout:?}");
        }
        // Including the staging marker and every file name.
        let tree = read_tree(&dest);
        assert!(tree.iter().all(|(p, _)| PLANTED.iter().all(|v| !p.contains(v))));
        // The same host is the same placeholder in every file and both sessions.
        let with = tree.iter().filter(|(_, t)| t.contains("<host-1>")).count();
        assert!(with >= 1);
        assert!(tree.iter().all(|(_, t)| !t.contains("<host-2>")), "one host must stay <host-1>");
    }
    // The placeholder numbering is identical for identical input (deterministic across runs).
    let a = e.tmp.path().join("red-SingleFile");
    let b = e.tmp.path().join("red-again");
    export(&e.store, &request(Layout::SingleFile), &b, &CancelToken::new(), &mut |_| {}).unwrap();
    assert_eq!(all_bytes(&a), all_bytes(&b));
}

#[test]
fn switching_redaction_off_is_stated_in_the_export() {
    let e = env();
    small_session(&e.store, 1, "off");
    let mut req = request(Layout::SingleFile);
    req.redaction.enabled = false;
    let dest = e.tmp.path().join("off");
    export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let text = read_tree(&dest).into_iter().map(|(_, t)| t).collect::<String>();
    assert!(text.contains("Redaction was switched off for this export"));
    assert!(text.contains(HOSTNAME));
}

#[test]
fn cancelling_leaves_nothing_behind() {
    let e = env();
    small_session(&e.store, 1, "cancel");
    // Cancelled before it starts, and cancelled from the progress callback at every phase.
    let dest = e.tmp.path().join("c0");
    let t = CancelToken::new();
    t.cancel();
    let r = export(&e.store, &request(Layout::Directory), &dest, &t, &mut |_| {});
    assert!(matches!(r, Err(ReportError::Cancelled)), "{r:?}");
    assert!(read_tree(&dest).iter().all(|(p, _)| p.starts_with('.') && !p.ends_with(".md")), "no export files");

    let mut phases = Vec::new();
    let probe =
        export(&e.store, &request(Layout::Directory), &e.tmp.path().join("probe"), &CancelToken::new(), &mut |p| {
            phases.push(p.phase);
        });
    assert!(probe.is_ok());
    assert!(phases.len() >= 3, "{phases:?}");
    assert!(phases.contains(&Phase::Rendering));

    for n in 1..=phases.len() {
        let t = CancelToken::new();
        let dest = e.tmp.path().join(format!("cp{n}"));
        let mut seen = 0;
        let r = export(&e.store, &request(Layout::Directory), &dest, &t, &mut |_| {
            seen += 1;
            if seen == n {
                t.cancel();
            }
        });
        // Either it noticed the cancellation, or it had already finished its last callback.
        match r {
            Err(ReportError::Cancelled) => {
                let left: Vec<_> = read_tree(&dest).into_iter().filter(|(p, _)| p.ends_with(".md")).collect();
                assert!(left.is_empty(), "cancelled export left {:?}", left.iter().map(|x| &x.0).collect::<Vec<_>>());
                let entries: Vec<_> = std::fs::read_dir(&dest).unwrap().flatten().map(|d| d.file_name()).collect();
                assert!(entries.iter().all(|n| n.to_string_lossy().starts_with('.')), "{entries:?}");
            }
            Ok(_) => assert_eq!(n, phases.len()),
            Err(other) => panic!("{other:?}"),
        }
    }
}

#[test]
fn destination_safety() {
    let e = env();
    small_session(&e.store, 1, "dest");
    let req = request(Layout::Directory);
    let go = |d: &std::path::Path| export(&e.store, &req, d, &CancelToken::new(), &mut |_| {});

    // A symlinked destination is refused and nothing is written through it.
    let real = e.tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = e.tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(matches!(go(&link), Err(ReportError::UnsafeDestination(_))));
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);

    // A non-empty foreign directory is refused and untouched.
    let foreign = e.tmp.path().join("foreign");
    std::fs::create_dir(&foreign).unwrap();
    std::fs::write(foreign.join("notes.txt"), "mine").unwrap();
    assert!(matches!(go(&foreign), Err(ReportError::DestinationNotEmpty(_))));
    assert_eq!(std::fs::read_to_string(foreign.join("notes.txt")).unwrap(), "mine");

    // A planted symlink for a session directory cannot redirect the writes outside.
    let outside = e.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let ok = e.tmp.path().join("ok");
    go(&ok).unwrap();
    std::fs::remove_dir_all(ok.join("sessions")).unwrap();
    std::os::unix::fs::symlink(&outside, ok.join("sessions")).unwrap();
    let r = go(&ok);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "nothing may be written through a symlink");

    // A regular file as destination.
    let file = e.tmp.path().join("afile");
    std::fs::write(&file, "x").unwrap();
    assert!(go(&file).is_err());
}

#[test]
fn files_are_private_and_a_previous_export_is_replaced_cleanly() {
    let e = env();
    small_session(&e.store, 1, "perm");
    let dest = e.tmp.path().join("perm");
    let req = request(Layout::Directory);
    let run = || export(&e.store, &req, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    run();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dest), 0o700);
    assert_eq!(mode(&dest.join("index.md")), 0o600);
    assert_eq!(mode(&dest.join("sessions")), 0o700);
    let first = read_tree(&dest);
    // Exporting again over the old export gives the same bytes and no leftovers.
    run();
    assert_eq!(
        first.iter().map(|x| &x.0).collect::<Vec<_>>(),
        read_tree(&dest).iter().map(|x| &x.0).collect::<Vec<_>>()
    );
    // A single file export into the same place replaces the old files, not leaving stale ones.
    let mut single = request(Layout::SingleFile);
    single.scope = ExportScope::Everything;
    export(&e.store, &single, &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let names: Vec<_> = read_tree(&dest).into_iter().map(|x| x.0).filter(|p| !p.starts_with('.')).collect();
    assert_eq!(names, vec!["hypsicare-export.md".to_string()]);
}

#[test]
fn clipboard_snippets_are_inert_and_redacted() {
    let e = env();
    let id = small_session(&e.store, 1, "snip");
    let q = Query::new(&e.store, Scope::session(id.clone()));
    let sq = q.session(&id).unwrap();
    let report = build_incident(&q, &IncidentRequest::new(id.clone())).unwrap();
    let red = Redactor::with_context(
        &RedactionContext::new().with_hostname(HOSTNAME).with_username(USERNAME).with_serial(SERIAL),
    );
    let md = snippet::incident_to_markdown(&report, Some(&red));
    assert!(md.contains("what changed before the failure"), "{md}");
    let md_plain = md.replace('\\', "");
    for v in PLANTED {
        assert!(!md_plain.contains(v), "{v} in snippet");
    }
    parse(&md);
    // Without a redactor the text is as recorded but still data.
    let plain = snippet::incident_to_markdown(&report, None);
    assert!(plain.contains("Untrusted data"));
    for f in &report.findings {
        let s = snippet::finding_to_markdown(f, Some(&red));
        let label = format!("{:?}", f.confidence);
        assert!(s.contains(&label), "confidence {label} missing from {s}");
        assert!(!f.evidence.is_empty());
        assert!(s.to_lowercase().contains("evidence"), "{s}");
        assert!(!s.replace('\\', "").contains(TOKEN));
    }
    for t in &sq.tests().unwrap().tests {
        let s = snippet::test_entry_to_markdown(t, Some(&red));
        assert!(s.contains("no errors detected") || s.contains("Errors detected") || s.contains("Interrupted"), "{s}");
        assert!(!s.contains("hardware OK"));
    }
    let tr = TestResult::with_verdict(
        TestRunId("r-1".into()),
        TestSpec::new(TestKind::Ram, "x"),
        Timestamp { wall_ms: T0, boot_ns: 1 },
        Timestamp { wall_ms: T0 + 1000, boot_ns: 2 },
        Verdict::CompletedNoErrors,
    );
    let s2 = snippet::test_result_to_markdown(&tr, None);
    assert!(s2.contains("no errors detected"), "{s2}");
    assert!(!s2.contains("hardware OK"));
}

#[test]
fn credentials_in_basic_auth_form_and_free_text_serials_never_reach_a_written_byte() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", hypsicare_core::Unit::Percent)]);
    r.sample(T0 + SEC, &[("cpu.total.util", 5.0)]);
    let lines = [
        "request failed: Authorization: Basic dXNlcjpwbGFudGVkcGFzczEyMw== for the mirror",
        "retrying with curl -u planteduser:plantedpass123 https://mirror.example.invalid/repo",
        "fetching //planteduser2:plantedpass456@mirror.example.invalid/repo",
        "board serial number: PLANTSERIAL98765 reported by the BMC",
    ];
    for (i, l) in lines.iter().enumerate() {
        r.kernel(T0 + (2 + i as i64) * SEC, hypsicare_core::Severity::Warning, l, &[]);
    }
    r.finish(hypsicare_core::EndReason::CleanStop);
    let dest = e.tmp.path().join("creds");
    export(&e.store, &pure_everything(), &dest, &CancelToken::new(), &mut |_| {}).unwrap();
    let bytes = unescaped(&all_bytes(&dest));
    for v in ["dXNlcjpwbGFudGVkcGFzczEyMw", "plantedpass123", "plantedpass456", "PLANTSERIAL98765"] {
        assert!(!contains(&bytes, v), "{v} reached the export");
    }
    // the events themselves are still there (the export did not drop them to be safe)
    assert!(contains(&bytes, "request failed"), "the event text is kept around the redacted part");
}
