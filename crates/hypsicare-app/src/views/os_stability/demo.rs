//! The synthetic machine behind `--demo` and the tests: findings in every novelty group, boot timing with
//! gaps, pressure that is partly unreadable, and a seeded probe result with one phase that could not run.
//! Everything here is made up.

use super::{StabilityData, StabilityProvider};
use hypsicare_core::{
    BootId, CancelToken, Confidence, Event, EventOrigin, EventSource, Evidence, Finding, Missing, Novelty, Reading,
    Score, Severity, TestKind, TestResult, TestRunId, TestSpec, Timestamp, Verdict,
};
use hypsicare_sysmgmt::stability::{
    BlameEntry, BootAnalysis, BootSummary, BootTiming, PressureSnapshot, PsiLine, ResourcePressure, StabilityReport,
    TimingSource,
};
use std::time::Duration;

/// A provider over a fixed synthetic report.
pub(crate) struct DemoStability {
    now_ms: i64,
    mode: Mode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Full,
    Empty,
    Failing,
}

impl DemoStability {
    pub(crate) fn new(now_ms: i64) -> Self {
        Self { now_ms, mode: Mode::Full }
    }
    /// A machine with a clean history: no findings at all.
    pub(crate) fn empty(now_ms: i64) -> Self {
        Self { now_ms, mode: Mode::Empty }
    }
    /// A machine whose journal cannot be read.
    pub(crate) fn failing(now_ms: i64) -> Self {
        Self { now_ms, mode: Mode::Failing }
    }
}

impl StabilityProvider for DemoStability {
    fn load(&self, _cancel: &CancelToken) -> Result<StabilityData, Missing> {
        match self.mode {
            Mode::Full => Ok(data(self.now_ms)),
            Mode::Empty => {
                let mut d = data(self.now_ms);
                d.report.findings.clear();
                d.events.clear();
                d.report.notes = vec!["Synthetic machine with nothing to report.".into()];
                Ok(d)
            }
            Mode::Failing => Err(Missing::permission_denied(
                "the journal is not readable by this user (member of systemd-journal or adm needed; synthetic)",
            )),
        }
    }

    fn probe_blocker(&self) -> Option<String> {
        None
    }

    fn is_demo(&self) -> bool {
        true
    }
}

fn boot(n: u8) -> BootId {
    BootId::parse(&format!("{n:02x}{}", "ab".repeat(15))).unwrap_or_else(|_| unreachable!("a 32 digit hex id parses"))
}

fn ev(now_ms: i64, ago_s: i64, id: u32, sev: Severity, src: EventSource, msg: &str) -> Event {
    let mut e = Event::new(
        Timestamp::new(now_ms - ago_s * 1000, (86_400 - ago_s.unsigned_abs()) * 1_000_000_000),
        sev,
        src,
        msg,
        EventOrigin::new("journal", format!("demo:stab:{id}")),
    );
    e.boot_id = Some(boot(3));
    e
}

fn evidence(description: &str, ids: &[u32]) -> Evidence {
    Evidence {
        description: description.into(),
        events: ids.iter().map(|i| EventOrigin::new("journal", format!("demo:stab:{i}"))).collect(),
        metrics: Vec::new(),
        test: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn finding(
    id: &str,
    title: &str,
    conf: Confidence,
    sev: Severity,
    novelty: Novelty,
    summary: &str,
    evidence: Vec<Evidence>,
    missing: &[&str],
    next: &[&str],
) -> Finding {
    Finding {
        id: id.into(),
        title: title.into(),
        confidence: conf,
        severity: sev,
        summary: summary.into(),
        evidence,
        missing: missing.iter().map(|s| (*s).into()).collect(),
        next_tests: next.iter().map(|s| (*s).into()).collect(),
        novelty,
    }
}

fn psi(a10: f64, a60: f64, a300: f64) -> Reading<PsiLine> {
    Reading::Value(PsiLine { avg10: a10, avg60: a60, avg300: a300, total_us: 12_345_678 })
}

/// The synthetic machine at `now_ms`.
#[allow(clippy::too_many_lines)]
pub(crate) fn data(now_ms: i64) -> StabilityData {
    let events = vec![
        ev(
            now_ms,
            1500,
            1,
            Severity::Error,
            EventSource::Kernel,
            "Out of memory: Killed process 4242 (demo-render) total-vm:9123456kB",
        ),
        ev(
            now_ms,
            1498,
            2,
            Severity::Error,
            EventSource::Kernel,
            "oom_reaper: reaped process 4242 (demo-render), now anon-rss:0kB",
        ),
        ev(
            now_ms,
            1490,
            3,
            Severity::Error,
            EventSource::Journal,
            "demo-compositor.service: Main process exited, code=dumped, status=11/SEGV",
        ),
        ev(
            now_ms,
            3400,
            4,
            Severity::Warning,
            EventSource::Kernel,
            "amdgpu 0000:01:00.0: [drm] ring gfx_0.0.0 timeout, signaled seq=1234 (synthetic message)",
        ),
        ev(
            now_ms,
            7200,
            5,
            Severity::Warning,
            EventSource::Kernel,
            "WARNING: CPU: 3 PID: 812 at drivers/demo/demo.c:123 demo_probe+0x4f/0x80",
        ),
        ev(
            now_ms,
            7100,
            6,
            Severity::Warning,
            EventSource::Kernel,
            "WARNING: CPU: 5 PID: 901 at drivers/demo/demo.c:123 demo_probe+0x4f/0x80",
        ),
        ev(
            now_ms,
            9000,
            7,
            Severity::Error,
            EventSource::Journal,
            "demo-indexer.service: Failed with result 'exit-code'.",
        ),
        ev(
            now_ms,
            8000,
            8,
            Severity::Warning,
            EventSource::Kernel,
            "nvme nvme0: I/O 77 QID 3 timeout, completion polled (synthetic message)",
        ),
        ev(
            now_ms,
            20_000,
            9,
            Severity::Notice,
            EventSource::Kernel,
            "CPU3: Core temperature above threshold, cpu clock throttled (total events = 31)",
        ),
    ];

    let findings = vec![
        finding(
            "stability.oom-kill.03",
            "2 out-of-memory kill(s)",
            Confidence::Verified,
            Severity::Error,
            Novelty::NearIncident,
            "The kernel killed demo-render 25 minutes ago, shortly before the compositor crashed. No earlier boot in the history shows an OOM kill.",
            vec![
                evidence("The kernel log names the killed process and its memory use.", &[1, 2]),
                evidence("History: not seen in any of the 4 earlier boots.", &[]),
            ],
            &["Memory use over time is only available while the recorder was running."],
            &["RAM test (TestKind::Ram) to rule out faulty memory", "Memory pressure review in the Timeline"],
        ),
        finding(
            "stability.crash.demo-compositor.03",
            "demo-compositor crashed (1x)",
            Confidence::Verified,
            Severity::Error,
            Novelty::NearIncident,
            "The service manager recorded a segmentation fault (signal 11) of demo-compositor right after the OOM kill.",
            vec![evidence("The unit exited with code=dumped, status=11/SEGV.", &[3])],
            &["No coredump metadata was available (coredumpctl not installed)."],
            &[],
        ),
        finding(
            "stability.gpu-reset.03",
            "1 GPU reset/hang event(s)",
            Confidence::Suspected,
            Severity::Warning,
            Novelty::New,
            "The log shows a graphics ring timeout. This is the first time it appears in the retained history.",
            vec![evidence("amdgpu reported a ring timeout.", &[4])],
            &["GPU clocks and temperature around the event were not recorded."],
            &["GPU stress test", "Hypsi Bench run to compare against earlier scores"],
        ),
        finding(
            "stability.kernel-warn.03",
            "2 kernel warning(s)",
            Confidence::Suspected,
            Severity::Warning,
            Novelty::Repeated,
            "The same warning from demo_probe appeared in 3 of 4 earlier boots, but twice as often this time.",
            vec![
                evidence("Two warnings with identical call sites.", &[5, 6]),
                evidence("History: seen in 3 of 4 earlier boots.", &[]),
            ],
            &[],
            &[],
        ),
        finding(
            "stability.unit-failed.demo-indexer.service.03",
            "Unit demo-indexer.service failed (3x)",
            Confidence::Verified,
            Severity::Error,
            Novelty::Repeated,
            "The unit failed three times this boot and in 2 of 4 earlier boots.",
            vec![evidence("Journal lines from the service manager.", &[7])],
            &[],
            &["Open the unit in Services to see its restart history"],
        ),
        finding(
            "stability.storage.03",
            "1 storage timeout/I-O error event(s)",
            Confidence::Suspected,
            Severity::Warning,
            Novelty::Routine,
            "An NVMe command timeout was resolved by polling. The same line appears in every earlier boot at a similar rate.",
            vec![
                evidence("The kernel log shows a completion that was polled.", &[8]),
                evidence("History: seen in 4 of 4 earlier boots.", &[]),
            ],
            &[],
            &[],
        ),
        finding(
            "stability.thermal.03",
            "1 thermal event(s)",
            Confidence::Suspected,
            Severity::Notice,
            Novelty::Routine,
            "Core 3 reported a brief thermal throttle. Earlier boots show the same at a similar rate.",
            vec![evidence("The kernel reports a throttle counter.", &[9])],
            &["Temperatures before the event were not recorded."],
            &[],
        ),
        finding(
            "stability.boot-delay.03",
            "Boot took longer than usual",
            Confidence::Uncertain,
            Severity::Notice,
            Novelty::Unknown,
            "Operating system boot time was 52 s. There are no earlier timings to compare with, so whether this is usual cannot be said.",
            vec![evidence("systemd-analyze blame: NetworkManager-wait-online took 18 s.", &[])],
            &["No boot timings of earlier boots were kept."],
            &[],
        ),
    ];

    let report = StabilityReport {
        focus_boot: Some(boot(3)),
        boots: (0..5u8)
            .map(|i| BootSummary {
                boot_id: Some(boot(i)),
                first_event_ms: now_ms - (86_400_000 * (5 - i64::from(i))) - 3_600_000,
                last_event_ms: now_ms - (86_400_000 * (4 - i64::from(i))),
                events: 800 + usize::from(i) * 37,
            })
            .collect(),
        findings,
        notes: vec!["Synthetic data: nothing here was read from this computer.".into()],
    };

    let dur = |ms: u64| Reading::Value(Duration::from_millis(ms));
    let boot_analysis = BootAnalysis {
        timing: Reading::Value(BootTiming {
            firmware: Reading::Unavailable(Missing::unsupported("firmware time is not exposed on this machine")),
            loader: dur(3100),
            kernel: dur(2400),
            initrd: dur(4800),
            userspace: dur(45_200),
            total: dur(55_500),
            target: Some(("graphical.target".into(), Duration::from_millis(52_400))),
        }),
        blame: Reading::Value(vec![
            BlameEntry { unit: "NetworkManager-wait-online.service".into(), duration: Duration::from_secs(18) },
            BlameEntry { unit: "demo-indexer.service".into(), duration: Duration::from_millis(9400) },
            BlameEntry { unit: "docker.service".into(), duration: Duration::from_millis(4100) },
        ]),
        malformed: 0,
        critical_chain: Reading::Unavailable(Missing::service_absent("systemd-analyze critical-chain")),
        timing_source: Some(TimingSource::SystemdAnalyze),
    };

    StabilityData {
        report,
        boot: Some(boot_analysis),
        pressure: Reading::Value(PressureSnapshot {
            cpu: ResourcePressure {
                some: psi(3.2, 2.1, 1.4),
                full: Reading::Unavailable(Missing::unsupported("CPU full pressure needs kernel 5.13")),
            },
            memory: ResourcePressure { some: psi(12.5, 9.8, 7.1), full: psi(2.4, 1.1, 0.6) },
            io: ResourcePressure { some: psi(0.4, 0.3, 0.2), full: psi(0.1, 0.0, 0.0) },
        }),
        gaps: vec!["kernel ring buffer: permission denied (synthetic)".into()],
        events,
    }
}

/// The synthetic result shown before the probe was run: two phases measured, the third could not run.
pub(crate) fn example_result(now_ms: i64) -> TestResult {
    let mut r = TestResult::with_verdict(
        TestRunId("demo-example-probe".into()),
        TestSpec::new(TestKind::OsResponsiveness, "Responsiveness probe (example)"),
        Timestamp::new(now_ms - 3_600_000, 0),
        Timestamp::new(now_ms - 3_595_000, 0),
        Verdict::CompletedNoErrors,
    );
    let score = |name: &str, v: f64| Score { name: name.into(), value: v, unit: "us".into(), higher_is_better: false };
    r.scores = vec![
        score("wakeup_overshoot_p50", 118.0),
        score("wakeup_overshoot_p99", 940.0),
        score("wakeup_overshoot_max", 2410.0),
        score("fsync_p50", 1850.0),
        score("fsync_p99", 21_400.0),
        score("fsync_max", 48_200.0),
    ];
    r.notes = vec![
        "scheduler wake-up: 200 of 200 samples".into(),
        "fsync: 30 of 30 samples".into(),
        "spawn phase skipped: no `true` binary found in the standard locations".into(),
        "Latencies are relative to this machine's own baseline; no pass/fail threshold is applied.".into(),
    ];
    r
}
