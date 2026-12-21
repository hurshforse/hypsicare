//! Incident analysis on synthetic sessions: ranked findings with evidence, explicit missing data, structured
//! test suggestions, and no crash claim without positive evidence.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::error::AnalyzeError;
use hypsicare_analyze::incident::{AssessmentState, IncidentReport, IncidentRequest, ShiftBasis, build_incident};
use hypsicare_analyze::previous_run::{CAVEAT_POWER_LOSS, CAVEAT_RECORDING_INTERRUPTION};
use hypsicare_analyze::query::Query;
use hypsicare_core::{
    Confidence, EndReason, EventSource, EventTag, Novelty, Severity, TestKind, Unavailable, Unit, Verdict,
};

const HOUR: i64 = 3_600_000;
const B2: i64 = T0 + 2 * HOUR;
const END2: i64 = B2 + 30 * MIN;

fn earlier_boot(e: &Env, oom_events: i64, kernel: &str) {
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("cpu.temp", Unit::Celsius)]);
    r.run(T0, T0 + 30 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 10.0), ("cpu.temp", 50.0)]);
    for i in 0..oom_events {
        r.kernel(T0 + 10 * MIN + i * 5 * SEC, Severity::Error, "Out of memory: Killed process 9 (x)", &[EventTag::Oom]);
    }
    r.inventory(&snapshot(T0 + SEC, kernel, "F1", None));
    r.finish_at(T0 + 31 * MIN, EndReason::CleanStop);
}

fn boot2(e: &Env, extra: &[(&str, Unit)]) -> Rec {
    let mut r = Rec::start(&e.store, 2, B2, 'b');
    let mut m = vec![("cpu.total.util", Unit::Percent), ("cpu.temp", Unit::Celsius)];
    m.extend_from_slice(extra);
    r.declare(&m);
    r
}

fn analyse(e: &Env) -> IncidentReport {
    let q = Query::new(&e.store, Scope::All);
    build_incident(&q, &IncidentRequest::new(sid(2))).unwrap()
}

fn ids(r: &IncidentReport) -> Vec<&str> {
    r.findings.iter().map(|f| f.id.as_str()).collect()
}

fn base_run(r: &mut Rec) {
    r.run(B2, END2, 5 * SEC, |_| vec![("cpu.total.util", 12.0), ("cpu.temp", 52.0)]);
}

#[test]
fn oom_storm_before_an_unterminated_stop_is_suspected_not_a_crash_claim() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[("psi.memory.some.avg10", Unit::Percent)]);
    base_run(&mut r);
    r.run(END2 - 6 * MIN, END2, 5 * SEC, |t| {
        vec![("psi.memory.some.avg10", 30.0 + ((t - (END2 - 6 * MIN)) / 10_000) as f64)]
    });
    for i in 0..20 {
        r.kernel(
            END2 - 100 * SEC + i * 4 * SEC,
            Severity::Error,
            "Out of memory: Killed process 4242 (stress)",
            &[EventTag::Oom],
        );
    }
    r.abandon();
    let rep = analyse(&e);
    let oom = rep.findings.iter().find(|f| f.id == "out-of-memory").unwrap();
    assert_eq!(oom.confidence, Confidence::Suspected);
    assert_eq!(oom.novelty, Novelty::NearIncident);
    assert!(!oom.evidence[0].events.is_empty());
    assert!(ids(&rep).iter().any(|i| i.starts_with("memory-pressure.")));
    assert_eq!(rep.assessment.state, AssessmentState::SuspectedCause);
    assert_eq!(rep.hypotheses[0].title, "Memory exhaustion");
    assert!(rep.suggested_tests.iter().any(|t| t.id == "ram.pattern" && t.needs_user_approval));
    assert!(rep.caveats.contains(&CAVEAT_RECORDING_INTERRUPTION.to_string()));
    assert!(rep.caveats.contains(&CAVEAT_POWER_LOSS.to_string()));
    assert!(!ids(&rep).iter().any(|i| i.contains("panic")));
    assert!(rep.missing.iter().any(|m| m.contains("journal")));
}

#[test]
fn routine_noise_from_earlier_boots_is_demoted_and_listed_as_excluded() {
    let e = env();
    earlier_boot(&e, 20, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    for i in 0..20 {
        r.kernel(
            END2 - 100 * SEC + i * 4 * SEC,
            Severity::Error,
            "Out of memory: Killed process 4242 (stress)",
            &[EventTag::Oom],
        );
    }
    r.abandon();
    let rep = analyse(&e);
    let oom = rep.findings.iter().find(|f| f.id == "out-of-memory").unwrap();
    assert_eq!(oom.confidence, Confidence::Uncertain);
    assert!(rep.excluded.iter().any(|x| x.contains("out-of-memory")));
    assert!(rep.suggested_tests.is_empty(), "no tests for demoted noise");
    assert_eq!(rep.assessment.state, AssessmentState::WeakSignalsOnly);
}

#[test]
fn thermal_ramp_is_a_finding_but_clock_changes_are_only_descriptive() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[("cpu.freq", Unit::Hertz)]);
    r.run(B2, END2, 5 * SEC, |t| {
        let into = (t - (END2 - 8 * MIN)).max(0) as f64 / 1000.0;
        let freq = if t > END2 - 6 * MIN { 1.2e9 } else { 4.5e9 };
        vec![("cpu.total.util", 95.0), ("cpu.temp", (60.0 + into * 0.08).min(98.0)), ("cpu.freq", freq)]
    });
    r.abandon();
    let rep = analyse(&e);
    let f = rep.findings.iter().find(|f| f.id == "thermal-ramp.cpu.temp").unwrap();
    assert_eq!(f.confidence, Confidence::Suspected);
    assert!(f.evidence[0].metrics.iter().any(|(m, _)| m.as_str() == "cpu.temp"));
    assert!(rep.suggested_tests.iter().any(|t| t.id == "cpu_stress.burst"));
    let freq = rep.what_changed.metric_shifts.iter().find(|s| s.metric.as_str() == "cpu.freq").unwrap();
    assert!(freq.note.as_deref().unwrap().contains("never evidence"));
    assert!(!ids(&rep).iter().any(|i| i.contains("freq")));
    assert!(rep.hypotheses.iter().any(|h| h.title.contains("Overheating")));
}

#[test]
fn gpu_xid_during_a_gpu_test_is_verified_and_the_unfinished_test_is_only_uncertain() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    let run = r.next_run();
    r.test_started(&run, TestKind::GpuCompute, "gpu compute", END2 - 120 * SEC);
    r.test_progress(&run, END2 - 20 * SEC, 0);
    r.kernel(
        END2 - 15 * SEC,
        Severity::Error,
        "NVRM: Xid (PCI:0000:01:00): 79, pid=1, GPU has fallen off the bus.",
        &[EventTag::GpuReset],
    );
    r.kernel(END2 - 14 * SEC, Severity::Error, "nvidia-modeset: driver reset", &[EventTag::DriverReset]);
    r.abandon();
    let rep = analyse(&e);
    let xid = rep.findings.iter().find(|f| f.id == "gpu-xid.79").unwrap();
    assert_eq!(xid.confidence, Confidence::Verified);
    assert!(xid.summary.contains("fallen off the bus"));
    let t = rep.findings.iter().find(|f| f.id.starts_with("test-unfinished.")).unwrap();
    assert_eq!(t.confidence, Confidence::Uncertain);
    assert!(rep.suggested_tests.iter().any(|t| t.id == "vram.pattern"));
    assert_eq!(rep.assessment.state, AssessmentState::VerifiedFaultReport);
    assert_eq!(rep.findings[0].id, "gpu-xid.79", "verified evidence ranks first");
}

#[test]
fn storage_timeouts_and_io_errors_suggest_a_read_only_scan_of_a_validated_device() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    for i in 0..5 {
        r.kernel(
            END2 - 60 * SEC + i * SEC,
            Severity::Error,
            "ata1.00: failed command: READ FPDMA QUEUED, timeout",
            &[EventTag::StorageTimeout],
        );
    }
    r.kernel(END2 - 50 * SEC, Severity::Error, "blk_update_request: I/O error, dev sda, sector 42 op 0x0:(READ)", &[]);
    r.kernel(END2 - 49 * SEC, Severity::Error, "blk_update_request: I/O error, dev ../../etc/shadow, sector 1", &[]);
    r.abandon();
    let rep = analyse(&e);
    let io = rep.findings.iter().find(|f| f.id == "storage-io-error.sda").unwrap();
    assert_eq!(io.confidence, Confidence::Verified);
    let scan = rep.suggested_tests.iter().find(|t| t.id == "storage_read.sda").unwrap();
    assert_eq!(scan.kind, TestKind::StorageRead);
    assert_eq!(scan.spec.params["path"], "/dev/sda");
    let all = serde_json::to_string(&rep.suggested_tests).unwrap();
    assert!(!all.contains("etc/shadow") && !all.contains(".."), "hostile device text must never reach params");
    assert!(rep.findings.iter().any(|f| f.id == "storage-io-error" && !f.missing.is_empty()));
}

#[test]
fn quiet_unterminated_session_is_inconclusive() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    r.abandon();
    let rep = analyse(&e);
    assert!(rep.findings.is_empty());
    assert_eq!(rep.assessment.state, AssessmentState::Inconclusive);
    assert!(rep.assessment.headline.contains("Inconclusive"));
    assert!(rep.assessment.headline.contains("does not by itself show a crash"));
    assert!(rep.suggested_tests.is_empty());
    assert!(rep.hypotheses.is_empty());
    assert!(rep.windows.incident_point_ms.is_some());
}

#[test]
fn clean_session_has_no_incident_point_and_no_findings() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    r.finish(EndReason::CleanStop);
    let rep = analyse(&e);
    assert!(rep.windows.incident_point_ms.is_none());
    assert!(rep.findings.is_empty());
    assert!(!rep.caveats.contains(&CAVEAT_POWER_LOSS.to_string()));
}

#[test]
fn lost_sensors_are_missing_but_a_sleeping_device_is_excluded() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[("gpu.0.temp", Unit::Celsius), ("gpu.1.temp", Unit::Celsius)]);
    for i in 0..(30 * 12) {
        let t = B2 + i * 5 * SEC;
        let late = t > END2 - 12 * MIN;
        if late {
            r.sample_mixed(
                t,
                &[("cpu.total.util", 5.0), ("cpu.temp", 50.0)],
                &[("gpu.0.temp", Unavailable::Error), ("gpu.1.temp", Unavailable::Asleep)],
            );
        } else {
            r.sample(t, &[("cpu.total.util", 5.0), ("cpu.temp", 50.0), ("gpu.0.temp", 60.0), ("gpu.1.temp", 40.0)]);
        }
    }
    r.abandon();
    let rep = analyse(&e);
    assert!(rep.missing.iter().any(|m| m.contains("gpu.0.temp") && m.contains("none inside it")));
    assert!(rep.excluded.iter().any(|m| m.contains("gpu.1.temp") && m.contains("asleep")));
    assert!(!rep.missing.iter().any(|m| m.contains("gpu.1.temp")));
}

#[test]
fn inventory_changes_between_boots_are_reported() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    r.inventory(&snapshot(B2 + SEC, "6.9.1", "F1", None));
    base_run(&mut r);
    r.abandon();
    let rep = analyse(&e);
    let inv = rep.what_changed.inventory.as_ref().unwrap();
    assert!(inv.notable >= 1);
    assert!(inv.changes.iter().any(|c| c.path.contains("kernel") && c.new.as_deref() == Some("6.9.1")));
}

#[test]
fn verified_test_errors_are_verified_findings_with_a_rerun_suggestion() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    let run = r.next_run();
    r.test_started(&run, TestKind::Ram, "ram", END2 - 5 * MIN);
    r.test_mismatch(&run, END2 - 4 * MIN, "0xdeadbeef");
    r.test_finished(&run, TestKind::Ram, "ram", END2 - 5 * MIN, END2 - 3 * MIN, Verdict::VerifiedErrors { count: 1 });
    r.abandon();
    let rep = analyse(&e);
    let f = rep.findings.iter().find(|f| f.id.starts_with("test-verified-errors.")).unwrap();
    assert_eq!(f.confidence, Confidence::Verified);
    assert!(f.evidence[0].test.is_some());
    assert!(rep.suggested_tests.iter().any(|t| t.id.starts_with("rerun.") && t.kind == TestKind::Ram));
}

#[test]
fn narrow_scope_hides_history_and_says_so() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    r.kernel(END2 - 20 * MIN, Severity::Error, "Out of memory: Killed process 1", &[EventTag::Oom]);
    r.abandon();
    let q = Query::new(&e.store, Scope::session(sid(2)));
    let rep = build_incident(&q, &IncidentRequest::new(sid(2))).unwrap();
    let f = rep.findings.iter().find(|f| f.id == "out-of-memory");
    assert!(f.is_none() || f.unwrap().novelty == Novelty::Unknown, "an absent analysis window or unknown novelty");
    let mut req = IncidentRequest::new(sid(2));
    req.before_minutes = 25;
    let rep = build_incident(&q, &req).unwrap();
    let f = rep.findings.iter().find(|f| f.id == "out-of-memory").unwrap();
    assert_eq!(f.novelty, Novelty::Unknown);
    assert!(rep.missing.iter().any(|m| m.contains("no earlier boot is visible")));
    assert!(rep.missing.iter().any(|m| m.contains("sharing scope")));
    let denied = build_incident(&q, &IncidentRequest::new(sid(1)));
    assert!(matches!(denied, Err(AnalyzeError::OutOfScope { .. })));
}

#[test]
fn unknown_session_and_unknown_boot_are_errors_not_panics() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let q = Query::new(&e.store, Scope::All);
    assert!(matches!(build_incident(&q, &IncidentRequest::new(sid(9))), Err(AnalyzeError::UnknownSession(_))));
    let mut req = IncidentRequest::new(sid(1));
    req.boot = Some(boot('z'));
    assert!(matches!(build_incident(&q, &req), Err(AnalyzeError::NotApplicable(_))));
}

#[test]
fn report_is_deterministic_and_has_no_nonfinite_numbers() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[("cpu.freq", Unit::Hertz)]);
    r.run(B2, END2, 5 * SEC, |t| {
        vec![("cpu.total.util", 50.0), ("cpu.temp", 50.0 + ((t - B2) / 60_000) as f64), ("cpu.freq", 4e9)]
    });
    r.kernel(
        END2 - 30 * SEC,
        Severity::Critical,
        "mce: [Hardware Error]: Machine check events logged",
        &[EventTag::Mce],
    );
    r.abandon();
    let a = serde_json::to_string(&analyse(&e)).unwrap();
    let b = serde_json::to_string(&analyse(&e)).unwrap();
    assert_eq!(a, b);
    assert!(!a.contains("NaN") && !a.contains("Infinity"));
    assert!(a.contains("machine-check"));
}

#[test]
fn hostile_messages_do_not_panic() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    let nasty = [
        "Xid",
        "NVRM: Xid (",
        "NVRM: Xid (PCI:",
        "Xid ((((((((((: 99999999999999999999",
        "dev ",
        "I/O error, dev \u{0}\u{1}\u{ffff}",
        "nvme nvme",
        "\u{202e}Kernel panic",
    ];
    for (i, m) in nasty.iter().enumerate() {
        r.event(
            END2 - 60 * SEC + i as i64 * SEC,
            Severity::Error,
            EventSource::Kernel,
            m,
            &[EventTag::StorageTimeout, EventTag::Edac, EventTag::PcieAer],
        );
    }
    r.abandon();
    let rep = analyse(&e);
    assert!(!rep.findings.is_empty());
}

// ---- Review regressions and spec gaps ----

#[test]
fn user_controlled_log_text_is_never_a_verified_finding() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    r.event(END2 - 40 * SEC, Severity::Error, EventSource::Journal, "game[99]: I/O error reading savegame", &[]);
    r.event(END2 - 30 * SEC, Severity::Error, EventSource::Journal, "chat[7]: user wrote: xid 79", &[]);
    r.event(END2 - 20 * SEC, Severity::Error, EventSource::Journal, "x[1]: Kernel panic - not syncing", &[]);
    r.event(END2 - 10 * SEC, Severity::Error, EventSource::Recorder, "annotation: I/O error dev sda, Xid 79", &[]);
    r.event(
        END2 - 5 * SEC,
        Severity::Error,
        EventSource::Journal,
        "NVRM: Xid (PCI:0000:01:00): 79",
        &[EventTag::GpuReset],
    );
    r.abandon();
    let rep = analyse(&e);
    assert!(rep.findings.iter().all(|f| f.confidence != Confidence::Verified), "{:?}", ids(&rep));
    assert_ne!(rep.assessment.state, AssessmentState::VerifiedFaultReport);
    assert!(!ids(&rep).iter().any(|i| i.starts_with("storage-io-error") || i.contains("kernel-panic")));
    // A classifier tag from a non-kernel source is kept as a hint, capped at Uncertain.
    let xid = rep.findings.iter().find(|f| f.id == "gpu-xid.79").unwrap();
    assert_eq!(xid.confidence, Confidence::Uncertain);
}

#[test]
fn an_incident_time_outside_the_recorded_boot_is_rejected() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    for ms in [B2 - HOUR, i64::MIN, i64::MAX, END2 + HOUR] {
        let mut req = IncidentRequest::new(sid(2));
        req.incident_ms = Some(ms);
        assert!(matches!(build_incident(&q, &req), Err(AnalyzeError::InvalidRequest(_))), "{ms}");
    }
    let mut req = IncidentRequest::new(sid(2));
    req.incident_ms = Some(END2 - 10 * SEC);
    assert!(build_incident(&q, &req).is_ok());
}

#[test]
fn unfinished_and_broken_tests_are_not_a_fault_reproduced_by_a_test() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    let run = r.next_run();
    r.test_started(&run, TestKind::Ram, "ram", END2 - 120 * SEC);
    r.test_progress(&run, END2 - 20 * SEC, 0);
    let run2 = r.next_run();
    r.test_started(&run2, TestKind::CpuStress, "cpu", END2 - 300 * SEC);
    r.test_finished(
        &run2,
        TestKind::CpuStress,
        "cpu",
        END2 - 300 * SEC,
        END2 - 250 * SEC,
        Verdict::Failed { reason: "worker panic".into() },
    );
    r.abandon();
    let rep = analyse(&e);
    assert!(ids(&rep).iter().any(|i| i.starts_with("test-unfinished.")));
    assert!(ids(&rep).iter().any(|i| i.starts_with("test-failed.")));
    assert!(!rep.hypotheses.iter().any(|h| h.title.contains("reproduced by a test")), "{:?}", rep.hypotheses);
}

#[test]
fn a_live_session_is_not_called_interrupted() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    // The writer is still alive: the session is being recorded.
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(2))).unwrap();
    assert!(rep.windows.incident_point_ms.is_none(), "no incident point is invented for a live recording");
    assert!(!rep.caveats.contains(&CAVEAT_RECORDING_INTERRUPTION.to_string()));
    assert!(!rep.assessment.headline.contains("ended"), "{}", rep.assessment.headline);
    assert!(rep.assessment.headline.contains("still running"));
    assert!(rep.missing.iter().any(|m| m.contains("still being recorded")));
    r.abandon();
}

#[test]
fn voltage_sag_exhaustion_and_network_dropouts_are_findings_with_next_tests() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(
        &e,
        &[
            ("hwmon.nct6798.in1", Unit::Volts),
            ("hwmon.nct6798.vcore", Unit::Volts),
            ("mem.used", Unit::Bytes),
            ("mem.total", Unit::Bytes),
            ("gpu.0.vram.used", Unit::Bytes),
            ("gpu.0.vram.total", Unit::Bytes),
            ("net.eth0.carrier", Unit::None),
        ],
    );
    let gib = 1_073_741_824.0;
    r.run(B2, END2, 5 * SEC, |t| {
        let late = t > END2 - 4 * MIN;
        let into = (t - (END2 - 4 * MIN)).max(0) as f64 / (4.0 * 60_000.0);
        vec![
            ("cpu.total.util", 30.0),
            ("cpu.temp", 55.0),
            ("hwmon.nct6798.in1", if late { 11.0 } else { 12.0 }),
            ("hwmon.nct6798.vcore", if late { 0.6 } else { 1.3 }),
            ("mem.total", 32.0 * gib),
            ("mem.used", if late { (0.80 + 0.19 * into) * 32.0 * gib } else { 0.4 * 32.0 * gib }),
            ("gpu.0.vram.total", 12.0 * gib),
            ("gpu.0.vram.used", if late { 11.9 * gib } else { 4.0 * gib }),
            ("net.eth0.carrier", if t > END2 - 90 * SEC { 0.0 } else { 1.0 }),
        ]
    });
    r.abandon();
    let rep = analyse(&e);
    let by = |id: &str| rep.findings.iter().find(|f| f.id == id).unwrap_or_else(|| panic!("{id} in {:?}", ids(&rep)));
    assert_eq!(by("voltage-sag.hwmon.nct6798.in1").confidence, Confidence::Uncertain);
    assert!(!ids(&rep).iter().any(|i| i.contains("vcore")), "a core voltage follows load: {:?}", ids(&rep));
    assert!(rep.excluded.iter().any(|x| x.contains("vcore")));
    let ram = by("memory-exhaustion.ram");
    assert_eq!(ram.confidence, Confidence::Suspected);
    assert!(ram.summary.contains("still rising"), "{}", ram.summary);
    assert_eq!(by("vram-exhaustion.gpu.0").confidence, Confidence::Suspected);
    let net = by("network-dropout.eth0");
    assert!(net.next_tests.contains(&"net_guided.probe".to_string()));
    assert!(rep.suggested_tests.iter().any(|t| t.kind == TestKind::NetGuided && t.needs_user_approval));
    assert!(rep.hypotheses.iter().any(|h| h.title == "Memory exhaustion"));
    assert!(rep.hypotheses.iter().any(|h| h.title == "Network problem"));
}

#[test]
fn metric_levels_are_compared_with_earlier_boots() {
    let e = env();
    // Three earlier boots at about 40 degrees, then a boot that sits at 70 for its whole length (so the
    // in-boot baseline sees no change).
    for n in 1..=3_u32 {
        let start = T0 + i64::from(n) * 3 * HOUR;
        let mut r = Rec::start(&e.store, n, start, (b'a' + n as u8 - 1) as char);
        r.declare(&[("cpu.temp", Unit::Celsius)]);
        r.run(start, start + 30 * MIN, 5 * SEC, |t| vec![("cpu.temp", 40.0 + ((t / 5000) % 3) as f64)]);
        r.finish_at(start + 31 * MIN, EndReason::CleanStop);
    }
    let start = T0 + 10 * HOUR;
    let mut r = Rec::start(&e.store, 4, start, 'd');
    r.declare(&[("cpu.temp", Unit::Celsius)]);
    r.run(start, start + 30 * MIN, 5 * SEC, |t| vec![("cpu.temp", 70.0 + ((t / 5000) % 3) as f64)]);
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(4))).unwrap();
    let s = rep
        .what_changed
        .metric_shifts
        .iter()
        .find(|s| matches!(s.basis, ShiftBasis::EarlierBoots { .. }) && s.metric.as_str() == "cpu.temp")
        .unwrap_or_else(|| panic!("{:?}", rep.what_changed.metric_shifts));
    assert_eq!(s.basis, ShiftBasis::EarlierBoots { boots: 3 });
    assert!(s.delta > 25.0 && s.baseline_median < 45.0);
    // With fewer than three earlier boots nothing is claimed and the gap is listed.
    let e2 = env();
    earlier_boot(&e2, 0, "6.8.0");
    let mut r = boot2(&e2, &[]);
    base_run(&mut r);
    r.abandon();
    let rep = analyse(&e2);
    assert!(!rep.what_changed.metric_shifts.iter().any(|s| matches!(s.basis, ShiftBasis::EarlierBoots { .. })));
    assert!(rep.missing.iter().any(|m| m.contains("fewer than three earlier boots")), "{:?}", rep.missing);
}

/// Longer than 64 characters, with systemd escapes: both used to be destroyed before any redactor saw them.
const UNIT_WITH_ESCAPES: &str = r"systemd-fsck@dev-disk-by\x2did-ata\x2dST1000DM003_Z1D5ABCD\x2dpart1.service";

#[test]
fn service_changes_become_findings_and_hostile_unit_names_are_sanitised() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    // The recorder writes `active state/sub state`.
    r.service_change(END2 - 60 * SEC, "foo.service", "active/running", "failed/failed");
    r.service_change(END2 - 55 * SEC, UNIT_WITH_ESCAPES, "active/running", "failed/failed");
    r.service_change(END2 - 50 * SEC, "bar.service", "inactive/dead", "active/running");
    r.service_change(END2 - 40 * SEC, "evil\n$(rm -rf ~)`.service", "active", "failed");
    r.abandon();
    let rep = analyse(&e);
    assert!(ids(&rep).contains(&"service-changes"));
    // `failed/failed` is the failed state: one finding per unit, with an opaque id and the whole unit name shown
    // untouched (a rewritten or cut name would hide a serial or UUID from the redactors).
    let failed: Vec<_> = rep.findings.iter().filter(|f| f.id.starts_with("unit-failed.")).collect();
    assert_eq!(failed.len(), 3, "{:?}", ids(&rep));
    assert!(failed.iter().any(|f| f.title.contains("foo.service")));
    let esc = failed.iter().find(|f| f.title.contains(r"\x2did-ata")).expect("escaped unit kept as written");
    assert!(esc.title.contains(UNIT_WITH_ESCAPES), "{}", esc.title);
    assert!(esc.id.chars().skip("unit-failed.".len()).all(|c| c.is_ascii_hexdigit()), "{}", esc.id);
    for id in ids(&rep) {
        assert!(
            id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '@' | '-')),
            "unsafe id {id:?}"
        );
    }
    let svc = rep.findings.iter().find(|f| f.id == "service-changes").unwrap();
    assert_eq!(svc.confidence, Confidence::Uncertain);
    assert!(!svc.evidence[0].events.is_empty(), "evidence points at the stored records");
    assert!(rep.suggested_tests.iter().any(|t| t.id == "os_responsiveness.probe"));
}

#[test]
fn suggestions_cover_pcie_links_crashes_memory_and_offline_testing() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let mut r = boot2(&e, &[]);
    base_run(&mut r);
    r.kernel(
        END2 - 50 * SEC,
        Severity::Critical,
        "pcieport 0000:00:01.0: AER: Fatal error received",
        &[EventTag::PcieAer],
    );
    r.kernel(END2 - 45 * SEC, Severity::Error, "EDAC MC0: 1 UE memory read error on CPU_SrcID#0", &[EventTag::Edac]);
    r.kernel(END2 - 40 * SEC, Severity::Warning, "r8169 0000:03:00.0 eth0: Link is Down", &[EventTag::NetLinkDown]);
    r.event(END2 - 35 * SEC, Severity::Error, EventSource::Journal, "app[5]: segfault at 0", &[EventTag::Crash]);
    r.abandon();
    let rep = analyse(&e);
    let tests: Vec<&str> = rep.suggested_tests.iter().map(|t| t.id.as_str()).collect();
    for id in ["gpu_stress.transitions", "ram.coverage", "net_guided.probe", "ram.pattern"] {
        assert!(tests.contains(&id), "{id} in {tests:?}");
    }
    let off = rep.offline_guidance.iter().find(|g| g.id == "memtest.offline").unwrap();
    assert!(off.steps.len() >= 3 && off.for_findings.iter().any(|f| f.starts_with("memory-uncorrected")));
    let stress = rep.suggested_tests.iter().find(|t| t.id == "gpu_stress.transitions").unwrap();
    assert_eq!(stress.kind, TestKind::GpuStress);
    assert!(stress.spec.params["stress"]["transitions"]["load_seconds"].as_f64().is_some());
}

#[test]
fn finding_ids_and_test_references_never_embed_an_old_style_metric_name() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let hot = "hwmon.hid_a4c138abcdef_battery.temp1";
    let rail = "hwmon.nvme_s4ewnx0m999999.in1";
    let fan = "hwmon.hid_aabbccddee77_fan.fan1";
    let mut r = boot2(&e, &[(hot, Unit::Celsius), (rail, Unit::Volts), (fan, Unit::Rpm)]);
    r.run(B2, END2, 5 * SEC, |t| {
        let late = t > END2 - 6 * MIN;
        vec![
            ("cpu.total.util", 20.0),
            ("cpu.temp", 52.0),
            (hot, if late { 99.0 } else { 40.0 }),
            (rail, if late { 9.0 } else { 12.0 }),
            (fan, if t > B2 + 10 * MIN { 0.0 } else { 1500.0 }),
        ]
    });
    r.abandon();
    let rep = analyse(&e);
    let found = ids(&rep);
    for prefix in ["thermal-ramp.", "voltage-sag.", "fan-stopped."] {
        let id = found.iter().find(|i| i.starts_with(prefix)).unwrap_or_else(|| panic!("no {prefix} in {found:?}"));
        for raw in ["a4c138", "abcdef", "s4ewnx", "999999", "aabbccddee77", "hid_", "nvme_"] {
            assert!(!id.contains(raw), "{id} embeds {raw}");
        }
        assert!(id.contains(".hwmon.h"), "{id}");
    }
    for t in &rep.suggested_tests {
        for f in &t.for_findings {
            assert!(!f.contains("a4c138") && !f.contains("s4ewnx"), "{f}");
        }
    }
}

#[test]
fn a_renamed_interface_keeps_an_opaque_finding_id_and_a_readable_title() {
    let e = env();
    earlier_boot(&e, 0, "6.8.0");
    let id = hypsicare_core::MetricId::net_segment("wlx0013ef123456");
    let carrier: &'static str = Box::leak(format!("net.{id}.carrier").into_boxed_str());
    let mut r = boot2(&e, &[(carrier, Unit::None)]);
    r.run(B2, END2, 5 * SEC, |t| {
        vec![("cpu.total.util", 20.0), ("cpu.temp", 52.0), (carrier, if t > END2 - 6 * MIN { 0.0 } else { 1.0 })]
    });
    r.abandon();
    let rep = analyse(&e);
    let f = rep.findings.iter().find(|f| f.id.starts_with("network-dropout.")).expect("dropout finding");
    assert!(f.id.contains(&id) && !f.id.contains("wlx0013"), "{}", f.id);
}
