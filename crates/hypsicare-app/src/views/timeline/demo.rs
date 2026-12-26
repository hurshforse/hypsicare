//! Synthetic recordings for `--demo` and the tests: a small, deterministic world of four stored sessions
//! (one still recording, two that ended without a stop record, one that ended cleanly), described with the
//! very types `hypsicare-analyze` returns so the views draw demo and real data with the same code.
//!
//! Everything is anchored to `now_ms`, clearly synthetic (host names, units, log lines are made up) and
//! covers every data state: values, `needs permission`, `unsupported`, `asleep`, `not present`, gaps,
//! unfinished and running tests, hatched not-recorded time, two boots in one session.

use crate::widgets::chips::verdict_text;
use hypsicare_analyze::incident::{
    AssessmentState, Hypothesis, IncidentAssessment, IncidentReport, IncidentWindows, InventoryChanges, MetricShift,
    OfflineGuidance, ShiftBasis, SuggestedTest, WhatChanged,
};
use hypsicare_analyze::inventory::{Change, ChangeClass, ChangeKind};
use hypsicare_analyze::previous_run::{
    AlignedEvent, CAVEAT_POWER_LOSS, CAVEAT_RECORDING_INTERRUPTION, EndingAssessment, EndingClass, EvidenceItem,
    LogsUnavailable, MissingSamples, NextBoot, NextBootSource, PreviousBootLogs, PreviousRunReport, RecordingEnd,
    UnavailableMetric,
};
use hypsicare_analyze::query::{
    EventHit, GapItem, MetricEntry, Provenance, SeriesResult, ServiceChangeItem, SessionSummary, TestEntry, TestState,
    UNFINISHED_TEST_REASON,
};
use hypsicare_analyze::timeline::{
    AnnotationMark, BootMark, DensityBucket, EventLane, EventLaneMode, EventTick, Lanes, MetricLane, RecordingSpan,
    RecordingState, ServiceMark, TestBar, Timeline,
};
use hypsicare_core::{
    BootId, Confidence, EndReason, Event, EventOrigin, EventSource, EventTag, Evidence, Finding, MetricId, Missing,
    Novelty, Reading, SessionId, Severity, Stats, TestKind, TestRunId, TestSpec, TimeRange, Timestamp, Unavailable,
    Unit, Verdict,
};
use hypsicare_store::{Bucket, BucketStats, RecoveryReport, Series, SessionState};
use std::cell::Cell;

const MIN: i64 = 60_000;

/// Which demo session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Live,
    Previous,
    TwoBoots,
    Clean,
}

/// One synthetic session.
#[derive(Debug, Clone)]
pub(crate) struct SessionDef {
    kind: Kind,
    /// Its id.
    pub(crate) id: SessionId,
    /// First record.
    pub(crate) start: i64,
    /// Last metric sample.
    pub(crate) last_sample: i64,
    /// Last record of any kind.
    pub(crate) last_record: i64,
    /// Boots: (id, start).
    boots: Vec<(BootId, i64)>,
    state: SessionState,
}

/// The synthetic world, anchored at `now`.
#[derive(Debug, Clone)]
pub(crate) struct World {
    /// The current time (unix ms).
    pub(crate) now: i64,
}

fn boot_id(tag: &str) -> BootId {
    BootId(tag.repeat(32 / tag.len()).chars().take(32).collect())
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A deterministic number in `[0, 1)`.
fn rnd(seed: u64, i: u64) -> f64 {
    (splitmix(seed.wrapping_mul(0x1000_0000_01B3).wrapping_add(i)) >> 11) as f64 / (1u64 << 53) as f64
}

fn stamp(ms: i64) -> Timestamp {
    Timestamp::new(ms, u64::try_from(ms.rem_euclid(1 << 40)).unwrap_or(0).saturating_mul(1_000_000))
}

fn prov(session: &SessionId, source: &str, locator: &str, at: Option<i64>) -> Provenance {
    Provenance {
        session: session.clone(),
        boot: None,
        at: at.map(stamp),
        range: None,
        source: source.to_string(),
        locator: locator.to_string(),
        store_pos: None,
    }
}

/// A noise line of the synthetic journal: title, severity, source, tags.
type Noise<'a> = (&'a str, Severity, EventSource, &'a [EventTag]);

/// A synthetic event with everything a log line has.
struct DemoEvent {
    at: i64,
    sev: Severity,
    source: EventSource,
    title: String,
    tags: Vec<EventTag>,
    locator: String,
}

/// For how long after the first demo world of a process the later ones are the same.
const ANCHOR_MS: i64 = 60 * MIN;

thread_local! {
    /// The time the first demo world was made at.
    static ANCHOR: Cell<Option<i64>> = const { Cell::new(None) };
}

impl World {
    /// The world at `now`. Every view makes its own when it is first opened, and the ids of the recordings hold their
    /// start time: so all worlds of the UI thread within an hour are anchored to the first one, and what one view
    /// hands over the next one finds.
    pub(crate) fn new(now: i64) -> Self {
        let first = ANCHOR.get().filter(|first| (*first..*first + ANCHOR_MS).contains(&now));
        let now = first.unwrap_or(now);
        ANCHOR.set(Some(now));
        Self { now }
    }

    /// The sessions, newest first.
    pub(crate) fn defs(&self) -> Vec<SessionDef> {
        let n = self.now;
        let live_start = n - 5_025_000;
        let prev_start = n - 3 * 60 * MIN;
        let two_start = n - 52 * 60 * MIN;
        let clean_start = n - 30 * 60 * MIN;
        vec![
            SessionDef {
                kind: Kind::Live,
                id: SessionId::new(live_start, 0xFA_CE),
                start: live_start,
                last_sample: n - 1_000,
                last_record: n - 1_000,
                boots: vec![(boot_id("c4e91b27d0a8"), live_start)],
                state: SessionState::Active,
            },
            SessionDef {
                kind: Kind::Previous,
                id: SessionId::new(prev_start, 0xD3_70),
                start: prev_start,
                last_sample: prev_start + 4_447_000,
                last_record: prev_start + 4_456_000,
                boots: vec![(boot_id("9f3c21a7b04d"), prev_start)],
                state: SessionState::Unterminated,
            },
            SessionDef {
                kind: Kind::Clean,
                id: SessionId::new(clean_start, 0x01_D5),
                start: clean_start,
                last_sample: clean_start + 40 * MIN,
                last_record: clean_start + 40 * MIN + 1_000,
                boots: vec![(boot_id("5ab07e3c91f2"), clean_start)],
                state: SessionState::EndedCleanly(EndReason::CleanStop),
            },
            SessionDef {
                kind: Kind::TwoBoots,
                id: SessionId::new(two_start, 0xB0_07),
                start: two_start,
                last_sample: two_start + 95 * MIN,
                last_record: two_start + 95 * MIN + 6_000,
                boots: vec![(boot_id("1d84c6f0a3b9"), two_start), (boot_id("e27a5d19c840"), two_start + 41 * MIN)],
                state: SessionState::Unterminated,
            },
        ]
    }

    /// The session `id`, if it is one of the demo sessions.
    pub(crate) fn def(&self, id: &SessionId) -> Option<SessionDef> {
        self.defs().into_iter().find(|d| &d.id == id)
    }

    /// The session list as the query layer would return it.
    pub(crate) fn summaries(&self) -> Vec<SessionSummary> {
        self.defs().iter().map(|d| self.summary(d)).collect()
    }

    fn summary(&self, d: &SessionDef) -> SessionSummary {
        SessionSummary {
            id: d.id.clone(),
            boot_ids: d.boots.iter().map(|b| b.0.clone()).collect(),
            state: Some(d.state),
            start_ms: Some(d.start),
            last_record_ms: Some(d.last_record),
            last_sample_ms: Some(d.last_sample),
            span: Some(d.span()),
            size_bytes: Some(((d.last_record - d.start) / 1000 * 2400).unsigned_abs()),
            segments: Some(1),
            pinned: false,
            record_counts: Some(vec![
                ("event".into(), 140),
                ("metrics".into(), ((d.last_sample - d.start) / 1000).unsigned_abs()),
            ]),
            recovery: Some(RecoveryReport {
                torn_bytes: u64::from(d.kind == Kind::Previous) * 37,
                unsynced_tail_bytes: u64::from(d.kind == Kind::Previous) * 11_264,
                ..RecoveryReport::default()
            }),
            restricted: false,
            provenance: prov(&d.id, "store", "session", None),
        }
    }

    /// The metric catalogue of a session.
    pub(crate) fn catalogue(&self, d: &SessionDef) -> Vec<MetricEntry> {
        let m = |id: &str, unit: Unit, label: &str, source: &str| MetricEntry {
            id: MetricId::new(id),
            unit,
            label: label.to_string(),
            source: source.to_string(),
            mapping_confidence: Confidence::Verified,
            provenance: prov(&d.id, source, &format!("metric_table:{id}"), None),
        };
        vec![
            m("cpu.total.util", Unit::Percent, "CPU utilisation", "/proc/stat"),
            m("cpu.package.0.temp", Unit::Celsius, "CPU package temperature", "/sys/class/hwmon/hwmon3/temp1_input"),
            m(
                "cpu.rapl.package_0.power",
                Unit::Watts,
                "CPU package power",
                "/sys/class/powercap/intel-rapl:0/energy_uj",
            ),
            m("gpu.0.util", Unit::Percent, "GPU utilisation", "nvml"),
            m("gpu.0.temp", Unit::Celsius, "GPU temperature", "nvml"),
            m("gpu.0.power", Unit::Watts, "GPU power", "nvml"),
            m("gpu.0.fan_rpm", Unit::Rpm, "GPU fan speed", "nvml"),
            m("gpu.0.vram.used", Unit::Bytes, "VRAM used", "nvml"),
            m("mem.used", Unit::Bytes, "Memory used", "/proc/meminfo"),
            m("disk.nvme0n1.util", Unit::Percent, "nvme0n1 busy", "/proc/diskstats"),
            m(
                "hwmon.nvme.composite",
                Unit::Celsius,
                "NVMe composite temperature",
                "/sys/class/hwmon/hwmon1/temp1_input",
            ),
            m("net.enp5s0.rx_bps", Unit::BytesPerSec, "enp5s0 receive", "/sys/class/net/enp5s0/statistics/rx_bytes"),
        ]
    }

    fn events(&self, d: &SessionDef) -> Vec<DemoEvent> {
        let seed = d.start.unsigned_abs();
        let span = (d.last_record - d.start).max(1);
        let mut out: Vec<DemoEvent> = Vec::new();
        let noise: [Noise<'_>; 8] = [
            ("systemd[1]: Started Session of User demo.", Severity::Info, EventSource::Journal, &[]),
            ("NetworkManager: dhcp4 (enp5s0): state changed bound to bound", Severity::Info, EventSource::Journal, &[]),
            ("audit: type=1100 pid=1 uid=0 msg='op=PAM:authentication'", Severity::Notice, EventSource::Journal, &[]),
            (
                "gnome-shell: Window manager warning: Overwriting existing binding",
                Severity::Warning,
                EventSource::Journal,
                &[],
            ),
            (
                "pcieport 0000:00:01.0: AER: Corrected error received: 0000:00:01.0",
                Severity::Warning,
                EventSource::Hardware,
                &[EventTag::PcieAer],
            ),
            ("kernel: usb 3-2: reset full-speed USB device number 4", Severity::Notice, EventSource::Kernel, &[]),
            (
                "demo-daemon.service: Main process exited, code=exited, status=1/FAILURE",
                Severity::Error,
                EventSource::Service,
                &[EventTag::UnitFailed],
            ),
            (
                "kernel: nvidia-modeset: WARNING: GPU:0: Correcting invalid timings",
                Severity::Warning,
                EventSource::Kernel,
                &[EventTag::KernelWarn],
            ),
        ];
        let n = match d.kind {
            Kind::Live => 640,
            Kind::Previous => 520,
            Kind::TwoBoots => 300,
            Kind::Clean => 120,
        };
        for i in 0..n {
            let r = rnd(seed, i);
            let at = d.start + (rnd(seed ^ 7, i) * span as f64) as i64;
            let k = if r < 0.55 {
                0
            } else if r < 0.75 {
                1
            } else if r < 0.82 {
                2
            } else if r < 0.9 {
                5
            } else if r < 0.94 {
                3
            } else if r < 0.97 {
                4
            } else if r < 0.985 {
                7
            } else {
                6
            };
            let (title, sev, source, tags) = &noise[k];
            out.push(DemoEvent {
                at,
                sev: *sev,
                source: *source,
                title: (*title).to_string(),
                tags: tags.to_vec(),
                locator: format!("demo-j-{}-{i}", d.id.as_str().chars().rev().take(4).collect::<String>()),
            });
        }
        match d.kind {
            Kind::Previous => {
                let s = d.last_sample;
                for (dt, sev, src, title, tags, loc) in [
                    (
                        -410_000_i64,
                        Severity::Warning,
                        EventSource::Kernel,
                        "NVRM: GPU at PCI:0000:08:00: GPU-demo0001: temperature 88 C, throttling clocks",
                        vec![EventTag::Thermal],
                        "demo-thermal-1",
                    ),
                    (
                        -95_000,
                        Severity::Error,
                        EventSource::Kernel,
                        "NVRM: Xid (PCI:0000:08:00): 79, pid=2210, GPU has fallen off the bus.",
                        vec![EventTag::GpuReset],
                        "demo-xid-79",
                    ),
                    (
                        -94_000,
                        Severity::Warning,
                        EventSource::Kernel,
                        "pcieport 0000:00:01.0: AER: Uncorrected (Non-Fatal) error received: 0000:08:00.0",
                        vec![EventTag::PcieAer],
                        "demo-aer-1",
                    ),
                    (
                        -22_000,
                        Severity::Error,
                        EventSource::Journal,
                        "gnome-shell: GPU process crashed unexpectedly; restarting",
                        vec![EventTag::Crash],
                        "demo-gpuproc-1",
                    ),
                ] {
                    out.push(DemoEvent {
                        at: s + dt,
                        sev,
                        source: src,
                        title: title.into(),
                        tags,
                        locator: loc.into(),
                    });
                }
            }
            Kind::Live => {
                out.push(DemoEvent {
                    at: d.last_record - 18 * MIN,
                    sev: Severity::Error,
                    source: EventSource::Test,
                    title: "network-guided: 3 probes lost at the gateway".into(),
                    tags: vec![EventTag::NetLinkDown],
                    locator: "demo-net-loss-1".into(),
                });
            }
            Kind::TwoBoots | Kind::Clean => {}
        }
        out.sort_by_key(|e| e.at);
        out.retain(|e| e.at >= d.start && e.at <= d.last_record);
        out
    }

    fn annotations(&self, d: &SessionDef) -> Vec<(i64, String)> {
        match d.kind {
            Kind::Live => vec![
                (d.start + 12 * MIN, "Started the benchmark loop".into()),
                (d.start + 55 * MIN, "Fans set to manual curve".into()),
            ],
            Kind::Previous => vec![(d.start + 61 * MIN, "Launching the stress scene".into())],
            Kind::TwoBoots | Kind::Clean => Vec::new(),
        }
    }

    fn services(&self, d: &SessionDef) -> Vec<(i64, &'static str, &'static str, &'static str)> {
        match d.kind {
            Kind::Live => vec![
                (d.start + 20 * MIN, "bluetooth.service", "running", "dead"),
                (d.start + 47 * MIN, "demo-daemon.service", "running", "failed"),
                (d.start + 47 * MIN + 5_000, "demo-daemon.service", "failed", "running"),
            ],
            Kind::Previous => vec![
                (d.start + 30 * MIN, "NetworkManager.service", "running", "running"),
                (d.last_sample - 3 * MIN, "demo-daemon.service", "running", "failed"),
            ],
            Kind::TwoBoots | Kind::Clean => Vec::new(),
        }
    }

    fn gaps(&self, d: &SessionDef) -> Vec<(i64, i64, &'static str)> {
        match d.kind {
            Kind::Live => {
                vec![(d.start + 25 * MIN, d.start + 26 * MIN, "sampling stalled: a collector overran its deadline")]
            }
            Kind::Previous => {
                vec![(d.last_sample - 6 * MIN, d.last_sample - 6 * MIN + 80_000, "disk space low: events only")]
            }
            Kind::TwoBoots => vec![(d.boots[1].1 - 12 * MIN, d.boots[1].1, "recorder resumed in a new boot")],
            Kind::Clean => Vec::new(),
        }
    }

    /// The tests of a session, as the query layer reports them.
    pub(crate) fn tests(&self, d: &SessionDef) -> Vec<TestEntry> {
        let run = |n: &str| TestRunId(format!("demo-{}-{n}", d.id.as_str().chars().rev().take(4).collect::<String>()));
        let mut v = Vec::new();
        let mut add = |name: &str,
                       kind: TestKind,
                       key: &str,
                       a: i64,
                       b: Option<i64>,
                       last: i64,
                       state: TestState,
                       verdict: Verdict,
                       recorded: bool,
                       errors: u64| {
            let headline = if state == TestState::Running { "Running".to_string() } else { verdict_text(&verdict) };
            v.push(TestEntry {
                run: run(key),
                kind: Some(kind),
                name: Some(name.to_string()),
                spec: Some(TestSpec::new(kind, name)),
                started: Some(stamp(a)),
                ended: b.map(stamp),
                last_seen: Some(stamp(last)),
                state,
                verdict,
                verdict_recorded: recorded,
                headline,
                error_count: errors,
                mismatches: Vec::new(),
                time_to_first_error_ms: (errors > 0).then_some(95_000),
                scores: Vec::new(),
                coverage: None,
                notes: Vec::new(),
                findings: Vec::new(),
                last_progress: None,
                provenance: prov(&d.id, "test", key, Some(a)),
            });
        };
        match d.kind {
            Kind::Live => {
                add(
                    "CPU stress, sustained",
                    TestKind::CpuStress,
                    "cpu",
                    d.start + 8 * MIN,
                    Some(d.start + 18 * MIN),
                    d.start + 18 * MIN,
                    TestState::Finished,
                    Verdict::CompletedNoErrors,
                    true,
                    0,
                );
                add(
                    "Network guided test",
                    TestKind::NetGuided,
                    "net",
                    d.start + 30 * MIN,
                    Some(d.start + 36 * MIN),
                    d.start + 36 * MIN,
                    TestState::Finished,
                    Verdict::ProblemsDetected { count: 3 },
                    true,
                    3,
                );
                add(
                    "Hypsi Bench stress",
                    TestKind::GpuStress,
                    "gpu",
                    d.start + 62 * MIN,
                    None,
                    d.last_record,
                    TestState::Running,
                    Verdict::Interrupted { reason: "still running".into() },
                    false,
                    0,
                );
            }
            Kind::Previous => {
                add(
                    "RAM test, 2 passes",
                    TestKind::Ram,
                    "ram",
                    d.start + 5 * MIN,
                    Some(d.start + 21 * MIN),
                    d.start + 21 * MIN,
                    TestState::Finished,
                    Verdict::CompletedNoErrors,
                    true,
                    0,
                );
                add(
                    "Storage read",
                    TestKind::StorageRead,
                    "disk",
                    d.start + 24 * MIN,
                    Some(d.start + 29 * MIN),
                    d.start + 29 * MIN,
                    TestState::Finished,
                    Verdict::Interrupted { reason: "stopped by the user".into() },
                    true,
                    0,
                );
                add(
                    "Hypsi Bench stress",
                    TestKind::GpuStress,
                    "gpu",
                    d.start + 62 * MIN,
                    None,
                    d.last_sample,
                    TestState::Unfinished,
                    Verdict::Interrupted { reason: UNFINISHED_TEST_REASON.into() },
                    false,
                    0,
                );
                add(
                    "CPU stress, per core",
                    TestKind::CpuStress,
                    "cpu",
                    d.start + 66 * MIN,
                    None,
                    d.last_sample - 20_000,
                    TestState::Unfinished,
                    Verdict::Interrupted { reason: UNFINISHED_TEST_REASON.into() },
                    false,
                    0,
                );
            }
            Kind::TwoBoots => {
                add(
                    "RAM test, 4 passes",
                    TestKind::Ram,
                    "ram",
                    d.start + 10 * MIN,
                    Some(d.start + 38 * MIN),
                    d.start + 38 * MIN,
                    TestState::Finished,
                    Verdict::VerifiedErrors { count: 2 },
                    true,
                    2,
                );
            }
            Kind::Clean => {
                add(
                    "CPU benchmark",
                    TestKind::CpuBench,
                    "cpu",
                    d.start + 3 * MIN,
                    Some(d.start + 8 * MIN),
                    d.start + 8 * MIN,
                    TestState::Finished,
                    Verdict::CompletedNoErrors,
                    true,
                    0,
                );
            }
        }
        v
    }

    fn bar(e: &TestEntry) -> TestBar {
        TestBar {
            run: e.run.clone(),
            kind: e.kind,
            name: e.name.clone(),
            range: e.span().unwrap_or(TimeRange::new(0, 1)),
            state: e.state,
            verdict: e.verdict.clone(),
            headline: e.headline.clone(),
            error_count: e.error_count,
            time_to_first_error_ms: e.time_to_first_error_ms,
            provenance: e.provenance.clone(),
        }
    }

    /// The value of a demo metric at `t`, or why there is none. `None` inside a gap.
    fn metric_value(&self, d: &SessionDef, id: &str, t: i64) -> Result<f64, Unavailable> {
        let rel = (t - d.start) as f64 / 1000.0;
        let seed = d.start.unsigned_abs() ^ id.len() as u64;
        let noise = (rnd(seed, (rel as u64) / 3) - 0.5) * 2.0;
        let stress_from = match d.kind {
            Kind::Live | Kind::Previous => 62.0 * 60.0,
            _ => f64::INFINITY,
        };
        let load = if rel >= stress_from { 1.0 } else { 0.25 + 0.15 * (rel / 600.0).sin().abs() };
        let to_end = (d.last_sample - t) as f64 / 1000.0;
        match id {
            "cpu.total.util" => Ok((20.0 + 60.0 * load + 6.0 * noise).clamp(1.0, 100.0)),
            "cpu.package.0.temp" => Ok(46.0 + 24.0 * load + 2.0 * noise),
            "cpu.rapl.package_0.power" => Err(Unavailable::PermissionDenied),
            "gpu.0.util" => {
                Ok((10.0 + 88.0 * (if rel >= stress_from { 1.0 } else { 0.1 }) + 2.0 * noise).clamp(0.0, 100.0))
            }
            "gpu.0.temp" => {
                let ramp = if d.kind == Kind::Previous && rel >= stress_from {
                    ((to_end.max(0.0) - 480.0).min(0.0) / 480.0 + 1.0).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let ramp = if d.kind == Kind::Previous && rel >= stress_from {
                    1.0 - (to_end / 480.0).clamp(0.0, 1.0) + ramp * 0.0
                } else {
                    0.0
                };
                Ok(44.0 + 26.0 * (if rel >= stress_from { 1.0 } else { 0.1 }) + 21.0 * ramp + noise)
            }
            "gpu.0.power" => Ok(30.0 + 250.0 * (if rel >= stress_from { 1.0 } else { 0.1 }) + 8.0 * noise),
            "gpu.0.fan_rpm" => Err(Unavailable::Unsupported),
            "gpu.0.vram.used" => Ok(2.1e9 + 5.2e9 * (if rel >= stress_from { 1.0 } else { 0.1 }) + 4e6 * noise),
            "mem.used" => Ok(9.4e9 + 1.2e9 * (rel / 3600.0) + 30e6 * noise),
            "disk.nvme0n1.util" => Ok((4.0 + 30.0 * rnd(seed, (rel as u64) / 7).powi(3)).clamp(0.0, 100.0)),
            "hwmon.nvme.composite" => {
                if ((rel / 600.0) as i64) % 4 == 3 {
                    Err(Unavailable::Asleep)
                } else {
                    Ok(38.0 + 6.0 * load + noise)
                }
            }
            "net.enp5s0.rx_bps" => Ok(250_000.0 + 8e6 * rnd(seed, (rel as u64) / 5).powi(4)),
            _ => Err(Unavailable::NotPresent),
        }
    }

    #[allow(clippy::too_many_arguments)] // one metric of one session over one range, all of it needed
    fn series(
        &self,
        d: &SessionDef,
        id: &str,
        unit: Unit,
        label: &str,
        source: &str,
        range: TimeRange,
        buckets: usize,
    ) -> SeriesResult {
        let n = i64::try_from(buckets.clamp(8, 400)).unwrap_or(120);
        let width = (range.len_ms() / n).max(1);
        let gaps = self.gaps(d);
        let mut out = Vec::new();
        let mut missing_buckets = 0_u64;
        let mut acc = Stats { current: 0.0, min: f64::INFINITY, max: f64::NEG_INFINITY, avg: 0.0, n: 0, missing: 0 };
        let mut sum = 0.0;
        for i in 0..n {
            let a = range.start_ms + i * width;
            let b = (a + width).min(range.end_ms);
            let in_gap = gaps.iter().any(|(g0, g1, _)| a < *g1 && b > *g0);
            let past_end = a > d.last_sample;
            let before_start = b <= d.start;
            if in_gap || past_end || before_start {
                missing_buckets += 1;
                out.push(Bucket { start_ms: a, end_ms: b, stats: None, missing: 0, unavailable: None, in_gap });
                continue;
            }
            // a few samples per bucket
            let (mut mn, mut mx, mut total, mut cnt, mut bad) = (f64::INFINITY, f64::NEG_INFINITY, 0.0, 0_u64, None);
            for k in 0..4 {
                let t = a + (b - a) * (2 * k + 1) / 8;
                match self.metric_value(d, id, t) {
                    Ok(v) => {
                        mn = mn.min(v);
                        mx = mx.max(v);
                        total += v;
                        cnt += 1;
                    }
                    Err(u) => bad = Some(u),
                }
            }
            if cnt == 0 {
                missing_buckets += 1;
                out.push(Bucket { start_ms: a, end_ms: b, stats: None, missing: 4, unavailable: bad, in_gap: false });
            } else {
                let avg = total / cnt as f64;
                sum += total;
                acc.n += cnt;
                acc.min = acc.min.min(mn);
                acc.max = acc.max.max(mx);
                acc.current = avg;
                out.push(Bucket {
                    start_ms: a,
                    end_ms: b,
                    stats: Some(BucketStats { min: mn, max: mx, avg, n: cnt }),
                    missing: 4 - cnt,
                    unavailable: bad,
                    in_gap: false,
                });
            }
        }
        let stats = (acc.n > 0).then(|| Stats { avg: sum / acc.n as f64, missing: missing_buckets, ..acc });
        SeriesResult {
            metric: MetricId::new(id),
            unit,
            label: label.to_string(),
            source: source.to_string(),
            range,
            clamped: false,
            series: Series {
                metric: MetricId::new(id),
                unit,
                range,
                bucket_ms: width,
                buckets: out,
                samples: 4 * n as u64,
                skipped_frames: 0,
                gap_frames_skipped: 0,
            },
            missing_buckets,
            stats,
            provenance: prov(&d.id, source, id, None),
        }
    }

    /// The timeline of a session: the same lanes `hypsicare_analyze::timeline::build_timeline` returns.
    pub(crate) fn timeline(
        &self,
        d: &SessionDef,
        range: Option<TimeRange>,
        min_severity: Option<Severity>,
        metrics: &[MetricId],
        max_ticks: usize,
        buckets: usize,
    ) -> Timeline {
        let span = d.span();
        let range = range.and_then(|r| r.intersect(&span)).unwrap_or(span);
        let mut missing = Vec::new();
        let tests: Vec<TestBar> = self.tests(d).iter().map(Self::bar).filter(|b| b.range.overlaps(&range)).collect();
        let events: Vec<DemoEvent> = self
            .events(d)
            .into_iter()
            .filter(|e| range.contains(e.at) && min_severity.is_none_or(|m| e.sev.is_at_least(m)))
            .collect();
        let tick = |e: &DemoEvent| EventTick {
            at: stamp(e.at),
            severity: e.sev,
            source: e.source,
            tags: e.tags.clone(),
            title: e.title.chars().take(160).collect(),
            provenance: prov(&d.id, "journal", &e.locator, Some(e.at)),
        };
        let n = 120_i64;
        let width = (range.len_ms() / n).max(1);
        let count = usize::try_from((range.len_ms() + width - 1) / width).unwrap_or(1).max(1);
        let mut density: Vec<DensityBucket> = (0..count)
            .map(|i| {
                let a = range.start_ms + i64::try_from(i).unwrap_or(0) * width;
                DensityBucket {
                    range: TimeRange::new(a, (a + width).min(range.end_ms)),
                    by_severity: vec![0; 8],
                    total: 0,
                }
            })
            .collect();
        for e in &events {
            let idx = usize::try_from((e.at - range.start_ms) / width).unwrap_or(0);
            if let Some(b) = density.get_mut(idx) {
                b.by_severity[usize::from(e.sev.as_syslog())] += 1;
                b.total += 1;
            }
        }
        let total = events.len() as u64;
        let lane = if events.len() <= max_ticks {
            EventLane {
                total,
                truncated: false,
                mode: EventLaneMode::Ticks,
                ticks: events.iter().map(tick).collect(),
                density,
            }
        } else {
            EventLane {
                total,
                truncated: false,
                mode: EventLaneMode::Density,
                ticks: events.iter().filter(|e| e.sev.is_at_least(Severity::Error)).take(50).map(tick).collect(),
                density,
            }
        };
        let services = self
            .services(d)
            .into_iter()
            .filter(|s| range.contains(s.0))
            .map(|(at, unit, from, to)| ServiceMark {
                at: stamp(at),
                unit: unit.into(),
                from: from.into(),
                to: to.into(),
                provenance: prov(&d.id, "store", "service_change", Some(at)),
            })
            .collect();
        let annotations = self
            .annotations(d)
            .into_iter()
            .filter(|a| range.contains(a.0))
            .map(|(at, text)| AnnotationMark {
                at: stamp(at),
                text,
                provenance: prov(&d.id, "annotation", &format!("a-{at}"), Some(at)),
            })
            .collect();
        let boots = d
            .boots
            .iter()
            .filter(|b| range.contains(b.1))
            .map(|(b, at)| BootMark {
                boot_id: b.clone(),
                at: stamp(*at),
                label: b.as_str().chars().rev().take(8).collect::<String>().chars().rev().collect(),
                provenance: prov(&d.id, "store", "session_start", Some(*at)),
            })
            .collect();
        let mut recording: Vec<RecordingSpan> = Vec::new();
        let mut cursor = d.start;
        for (g0, g1, why) in self.gaps(d) {
            recording.push(RecordingSpan { range: TimeRange::new(cursor, g0), state: RecordingState::Recording });
            recording.push(RecordingSpan {
                range: TimeRange::new(g0, g1),
                state: RecordingState::Gap { reason: why.into() },
            });
            cursor = g1;
        }
        recording.push(RecordingSpan { range: TimeRange::new(cursor, span.end_ms), state: RecordingState::Recording });
        if range.end_ms > span.end_ms {
            recording.push(RecordingSpan {
                range: TimeRange::new(span.end_ms, range.end_ms),
                state: RecordingState::NotRecorded {
                    why: "the recording ends here without an end record (the recorder stopped or the machine did)"
                        .into(),
                },
            });
        }
        let recording: Vec<RecordingSpan> = recording
            .into_iter()
            .filter_map(|s| s.range.intersect(&range).map(|r| RecordingSpan { range: r, state: s.state }))
            .collect();
        let cat = self.catalogue(d);
        let metric_lanes = metrics
            .iter()
            .map(|m| MetricLane {
                metric: m.clone(),
                series: match cat.iter().find(|c| &c.id == m) {
                    Some(c) => Reading::Value(self.series(d, m.as_str(), c.unit, &c.label, &c.source, range, buckets)),
                    None => Reading::Unavailable(Missing::with_detail(
                        Unavailable::NotPresent,
                        "not recorded in this session",
                    )),
                },
            })
            .collect();
        if d.kind == Kind::Previous {
            missing.push("the final write was cut short: 37 bytes of the newest segment were not valid".to_string());
        }
        Timeline {
            session: d.id.clone(),
            range,
            clamped: false,
            lanes: Lanes { tests, events: lane, services, recording, boots, annotations, metrics: metric_lanes },
            missing,
            skipped_frames: 0,
        }
    }

    /// The previous-run report of a session, or why there is none.
    pub(crate) fn previous_run(&self, d: &SessionDef, final_minutes: u32) -> Result<PreviousRunReport, String> {
        if d.state == SessionState::Active {
            return Err(format!(
                "session {} is still being recorded; the previous-run view is for recordings that ended",
                d.id
            ));
        }
        let ref_ms = d.last_sample;
        let final_start = (ref_ms - i64::from(final_minutes.max(1)) * MIN).max(d.start);
        let boot_start = d.boots.last().map_or(d.start, |b| b.1);
        let final_start = final_start.max(boot_start);
        let key: Vec<MetricId> = [
            "gpu.0.temp",
            "gpu.0.util",
            "gpu.0.power",
            "cpu.total.util",
            "mem.used",
            "cpu.rapl.package_0.power",
            "hwmon.nvme.composite",
        ]
        .iter()
        .map(|s| MetricId::new(*s))
        .collect();
        let timeline = self.timeline(
            d,
            Some(TimeRange::new(final_start, d.last_record + 1)),
            Some(Severity::Notice),
            &key,
            400,
            100,
        );
        let unfinished: Vec<TestEntry> =
            self.tests(d).into_iter().filter(|t| t.state == TestState::Unfinished).collect();
        let aligned = |at: i64, sev: Severity, src: EventSource, msg: &str, tags: Vec<EventTag>, loc: &str| {
            let mut e = Event::new(stamp(at), sev, src, msg, EventOrigin::new("journal", loc));
            e.boot_id = d.boots.last().map(|b| b.0.clone());
            e.tags = tags;
            AlignedEvent { offset_ms: at - ref_ms, event: e }
        };
        let (class, confidence, summary, reasons, mut missing, logs, next_boot, others, recording_end) = match d.kind {
            Kind::Previous => (
                EndingClass::PowerLossOrHardResetSuspected,
                Confidence::Suspected,
                "The recording stopped abruptly and the machine started again about two minutes later. No shutdown sequence and no kernel panic, oops or lockup was seen. This fits a power loss or a hard reset, and it fits other causes too.".to_string(),
                vec![
                    "No stop record was written, and the newest segment ends in a torn frame.".to_string(),
                    "The system journal of the boot shows no orderly shutdown and no panic, oops, lockup or watchdog reset.".to_string(),
                    "The GPU reported it had fallen off the bus 95 s before the last sample; that can cause a freeze or a reset but is not by itself a crash of Linux.".to_string(),
                ],
                vec!["whether the journal's last entries were flushed to disk before the stop".to_string()],
                PreviousBootLogs::Available {
                    boot_id: d.boots.last().map(|b| b.0.clone()).unwrap_or_else(|| boot_id("0")),
                    events: vec![
                        aligned(ref_ms - 95_000, Severity::Error, EventSource::Kernel, "NVRM: Xid (PCI:0000:08:00): 79, pid=2210, GPU has fallen off the bus.", vec![EventTag::GpuReset], "demo-xid-79"),
                        aligned(ref_ms - 94_000, Severity::Warning, EventSource::Hardware, "pcieport 0000:00:01.0: AER: Uncorrected (Non-Fatal) error received: 0000:08:00.0", vec![EventTag::PcieAer], "demo-aer-1"),
                        aligned(ref_ms - 22_000, Severity::Error, EventSource::Journal, "gnome-shell: GPU process crashed unexpectedly; restarting", vec![EventTag::Crash], "demo-gpuproc-1"),
                        aligned(ref_ms + 2_000, Severity::Info, EventSource::Journal, "systemd-journald[412]: Journal stopped", vec![], "demo-j-last"),
                    ],
                    truncated: false,
                    dropped_other_boot: 0,
                    malformed: 0,
                    notes: vec!["synthetic demo journal".to_string()],
                },
                Some(NextBoot { source: NextBootSource::JournalBootList, boot_id: Some(boot_id("c4e91b27d0a8")), first_seen_ms: ref_ms + 131_000, session: None }),
                self.defs().first().map(|live| NextBoot { source: NextBootSource::LaterSession, boot_id: live.boots.first().map(|b| b.0.clone()), first_seen_ms: live.start, session: Some(live.id.clone()) }).into_iter().collect(),
                RecordingEnd::NoEndRecord,
            ),
            Kind::TwoBoots => (
                EndingClass::Unknown,
                Confidence::Uncertain,
                "The recording ends without a stop record. Nothing in the recording or in the available logs decides why.".to_string(),
                vec!["No stop record was written.".to_string(), "The system journal does not retain this boot, so its last lines could not be read.".to_string()],
                vec!["the system journal for this boot".to_string()],
                PreviousBootLogs::Unavailable { reason: LogsUnavailable::BootNotRetained, detail: "this boot is not retained by the journal".into() },
                None,
                Vec::new(),
                RecordingEnd::NoEndRecord,
            ),
            _ => (
                EndingClass::CleanShutdownSeen,
                Confidence::Verified,
                "The recording ended with a stop record: it was stopped on purpose.".to_string(),
                vec!["A stop record (clean stop) is the last record of the recording.".to_string()],
                Vec::new(),
                PreviousBootLogs::Unavailable { reason: LogsUnavailable::JournalAbsent, detail: "journalctl: not installed".into() },
                None,
                Vec::new(),
                RecordingEnd::CleanStop,
            ),
        };
        let evidence = match d.kind {
            Kind::Previous => vec![EvidenceItem {
                description: "NVIDIA Xid 79 (GPU has fallen off the bus) 95 s before the last sample".into(),
                from: "journal".into(),
                origin: Some(EventOrigin::new("journal", "demo-xid-79")),
                at_ms: Some(ref_ms - 95_000),
            }],
            _ => Vec::new(),
        };
        let gap_ms = next_boot.as_ref().map(|n| n.first_seen_ms - ref_ms);
        missing.push("the sampling interval of the recorder for the last samples is not recorded".to_string());
        let gaps = self
            .gaps(d)
            .into_iter()
            .filter(|g| g.1 > final_start && g.0 < ref_ms)
            .map(|(a, b, why)| GapItem {
                from_ms: a,
                to_ms: b,
                duration_ms: b - a,
                reason: why.into(),
                provenance: prov(&d.id, "store", "gap", Some(a)),
            })
            .collect();
        Ok(PreviousRunReport {
            session: d.id.clone(),
            boot_id: d.boots.last().map(|b| b.0.clone()),
            boot_range: TimeRange::new(boot_start, d.last_record + 1),
            last_sample: Some(stamp(ref_ms)),
            last_record: Some(stamp(d.last_record)),
            recording_end,
            ending: EndingAssessment { class, confidence, summary, reasons, evidence, missing: missing.clone() },
            next_boot,
            other_next_boot_evidence: others,
            gap_ms,
            final_window: TimeRange::new(final_start, ref_ms + 1),
            timeline,
            unfinished_tests: unfinished
                .into_iter()
                .map(|mut t| {
                    t.verdict = Verdict::Interrupted { reason: UNFINISHED_TEST_REASON.into() };
                    t
                })
                .collect(),
            missing_samples: MissingSamples {
                expected_interval_ms: Some(1000),
                silent_tail_ms: Some(d.last_record - ref_ms),
                gaps,
                unavailable_metrics: vec![
                    UnavailableMetric {
                        metric: MetricId::new("cpu.rapl.package_0.power"),
                        reasons: vec![(Unavailable::PermissionDenied, 600)],
                        never_had_a_value: true,
                    },
                    UnavailableMetric {
                        metric: MetricId::new("hwmon.nvme.composite"),
                        reasons: vec![(Unavailable::Asleep, 120)],
                        never_had_a_value: false,
                    },
                ],
                torn_tail_bytes: u64::from(d.kind == Kind::Previous) * 37,
                unsynced_tail_bytes: u64::from(d.kind == Kind::Previous) * 11_264,
                skipped_frames: 0,
            },
            recorded_events: Vec::new(),
            previous_boot_logs: logs,
            caveats: vec![CAVEAT_RECORDING_INTERRUPTION.to_string(), CAVEAT_POWER_LOSS.to_string()],
            missing,
        })
    }

    /// The incident report of a session around `incident_ms` (default: the last saved sample).
    pub(crate) fn incident(&self, d: &SessionDef, incident_ms: Option<i64>) -> Result<IncidentReport, String> {
        let point = incident_ms.unwrap_or(d.last_sample).clamp(d.start, d.last_record);
        let win = TimeRange::new((point - 10 * MIN).max(d.start), point + 1);
        let base = TimeRange::new((win.start_ms - 30 * MIN).max(d.start), win.start_ms);
        let ev = |loc: &str| EventOrigin::new("journal", loc);
        let live = d.state == SessionState::Active;
        let mut missing = vec!["no earlier boot is visible with the same hardware, so whether the GPU reports are new or routine cannot be judged".to_string()];
        if live {
            missing.push(
                "the session is still being recorded; the analysed window ends at the latest saved record".into(),
            );
        }
        let findings = if d.kind == Kind::Previous {
            vec![
                Finding {
                    id: "gpu-xid.79".into(),
                    title: "GPU reported Xid 79: it fell off the bus".into(),
                    confidence: Confidence::Verified,
                    severity: Severity::Error,
                    summary: "The NVIDIA driver logged Xid 79 (kernel source) 95 s before the last saved sample, together with a PCIe AER report from the GPU's slot. Xid 79 is a hardware-level report: the GPU stopped answering on the bus.".into(),
                    evidence: vec![Evidence {
                        description: "kernel log lines of the Xid and the AER report".into(),
                        events: vec![ev("demo-xid-79"), ev("demo-aer-1")],
                        metrics: vec![(MetricId::new("gpu.0.temp"), TimeRange::new(point - 6 * MIN, point))],
                        test: Some(TestRunId(format!("demo-{}-gpu", d.id.as_str().chars().rev().take(4).collect::<String>()))),
                    }],
                    missing: vec!["Xid 79 can come from the GPU, its power delivery, the PCIe slot or the driver; the log alone does not say which".into()],
                    next_tests: vec!["gpu_stress.transitions".into()],
                    novelty: Novelty::NearIncident,
                },
                Finding {
                    id: "thermal.gpu".into(),
                    title: "GPU temperature rose to 91 °C during the stress test".into(),
                    confidence: Confidence::Suspected,
                    severity: Severity::Warning,
                    summary: "The GPU temperature climbed about 3 °C per minute for the last 8 minutes and the driver reported throttling. A thermal ramp can contribute; clock changes alone are not treated as evidence.".into(),
                    evidence: vec![Evidence {
                        description: "temperature ramp and the throttling report".into(),
                        events: vec![ev("demo-thermal-1")],
                        metrics: vec![(MetricId::new("gpu.0.temp"), TimeRange::new(point - 8 * MIN, point)), (MetricId::new("gpu.0.power"), TimeRange::new(point - 8 * MIN, point))],
                        test: None,
                    }],
                    missing: vec!["fan speed was not readable (unsupported by the driver)".into()],
                    next_tests: vec!["gpu_stress.transitions".into()],
                    novelty: Novelty::NearIncident,
                },
                Finding {
                    id: "process-crash.gnome-shell".into(),
                    title: "The desktop's GPU process crashed 22 s before the last sample".into(),
                    confidence: Confidence::Uncertain,
                    severity: Severity::Error,
                    summary: "A user-space log line says the compositor's GPU process crashed. Log text from user space is never treated as verified.".into(),
                    evidence: vec![Evidence { description: "journal line".into(), events: vec![ev("demo-gpuproc-1")], metrics: Vec::new(), test: None }],
                    missing: Vec::new(),
                    next_tests: Vec::new(),
                    novelty: Novelty::New,
                },
                Finding {
                    id: "unit-failed.demo-daemon".into(),
                    title: "demo-daemon.service failed".into(),
                    confidence: Confidence::Uncertain,
                    severity: Severity::Notice,
                    summary: "The unit fails now and then in earlier boots at a similar rate.".into(),
                    evidence: vec![Evidence { description: "service change".into(), events: Vec::new(), metrics: Vec::new(), test: None }],
                    missing: Vec::new(),
                    next_tests: vec!["os_responsiveness.probe".into()],
                    novelty: Novelty::Routine,
                },
            ]
        } else {
            Vec::new()
        };
        let tests = if d.kind == Kind::Previous {
            let mut spec = TestSpec::new(TestKind::GpuStress, "Hypsi Bench stress with load/idle transitions");
            spec.params = serde_json::json!({"mode": "stress", "transitions": true});
            spec.duration_limit = Some(std::time::Duration::from_secs(900));
            let mut spec2 = TestSpec::new(TestKind::OsResponsiveness, "Responsiveness probe");
            spec2.params = serde_json::json!({});
            vec![
                SuggestedTest { id: "gpu_stress.transitions".into(), kind: TestKind::GpuStress, spec, rationale: "Hypsi Bench with load and idle transitions reproduces the sudden power-state changes that often trigger a GPU falling off the bus. If it fails again, the GPU, its power delivery or the slot is implicated.".into(), for_findings: vec!["gpu-xid.79".into(), "thermal.gpu".into()], needs_user_approval: true },
                SuggestedTest { id: "os_responsiveness.probe".into(), kind: TestKind::OsResponsiveness, spec: spec2, rationale: "A short controlled latency and recovery probe shows whether the failed unit affects responsiveness.".into(), for_findings: vec!["unit-failed.demo-daemon".into()], needs_user_approval: true },
            ]
        } else {
            Vec::new()
        };
        let assessment = if d.kind == Kind::Previous {
            IncidentAssessment {
                state: AssessmentState::VerifiedFaultReport,
                headline: "A hardware-level fault report precedes the stop: the GPU fell off the bus. The recording alone does not show why the machine stopped.".into(),
                verified: 1,
                suspected: 1,
                uncertain: 2,
            }
        } else {
            IncidentAssessment {
                state: AssessmentState::Inconclusive,
                headline: if live {
                    "The session is still being recorded; nothing in it explains an incident.".into()
                } else {
                    "Nothing in the recording explains an incident.".into()
                },
                verified: 0,
                suspected: 0,
                uncertain: 0,
            }
        };
        let services = self
            .services(d)
            .into_iter()
            .filter(|s| win.contains(s.0))
            .map(|(at, unit, from, to)| ServiceChangeItem {
                at: stamp(at),
                unit: unit.into(),
                from: from.into(),
                to: to.into(),
                provenance: prov(&d.id, "store", "service_change", Some(at)),
            })
            .collect();
        let annotations = self
            .annotations(d)
            .into_iter()
            .filter(|a| win.contains(a.0))
            .map(|(at, text)| {
                let mut e = Event::new(
                    stamp(at),
                    Severity::Notice,
                    EventSource::Recorder,
                    text,
                    EventOrigin::new("annotation", format!("a-{at}")),
                );
                e.boot_id = d.boots.last().map(|b| b.0.clone());
                EventHit { event: e, provenance: prov(&d.id, "annotation", &format!("a-{at}"), Some(at)) }
            })
            .collect();
        Ok(IncidentReport {
            session: d.id.clone(),
            boot_id: d.boots.last().map(|b| b.0.clone()),
            windows: IncidentWindows {
                incident: win,
                baseline: base,
                incident_point_ms: Some(point),
                near_ms: 120_000,
            },
            what_changed: WhatChanged {
                inventory: (d.kind == Kind::Previous).then(|| InventoryChanges {
                    compared: "the inventory snapshot of the previous recording against this one".into(),
                    changes: vec![Change {
                        path: "kernel.release".into(),
                        kind: ChangeKind::Changed,
                        old: Some("6.12.4-demo".into()),
                        new: Some("6.12.9-demo".into()),
                        class: ChangeClass::Kernel,
                        notable: true,
                    }],
                    notable: 1,
                }),
                services,
                metric_shifts: if d.kind == Kind::Previous {
                    vec![
                        MetricShift {
                            basis: ShiftBasis::BaselineWindow,
                            metric: MetricId::new("gpu.0.temp"),
                            unit: Unit::Celsius,
                            baseline_median: 70.0,
                            window_median: 83.5,
                            delta: 13.5,
                            z: 6.2,
                            note: None,
                        },
                        MetricShift {
                            basis: ShiftBasis::BaselineWindow,
                            metric: MetricId::new("gpu.0.power"),
                            unit: Unit::Watts,
                            baseline_median: 281.0,
                            window_median: 279.0,
                            delta: -2.0,
                            z: 0.3,
                            note: Some("clock and power moves alone are not evidence".into()),
                        },
                    ]
                } else {
                    Vec::new()
                },
                annotations,
            },
            findings,
            missing,
            suggested_tests: tests,
            offline_guidance: if d.kind == Kind::Previous {
                vec![OfflineGuidance {
                    id: "memtest.offline".into(),
                    title: "Run an offline memory test".into(),
                    steps: vec!["Boot a memory tester from a USB stick (for example MemTest86+).".into(), "Let at least two full passes finish.".into(), "Note any reported address and come back with the result.".into()],
                    rationale: "While Linux runs, part of RAM cannot be tested. An offline test can cover it. It is advice for memory suspicion only; nothing here points at memory yet.".into(),
                    for_findings: Vec::new(),
                }]
            } else {
                Vec::new()
            },
            assessment,
            hypotheses: if d.kind == Kind::Previous {
                vec![
                    Hypothesis {
                        title: "The GPU or its slot failed under sustained load".into(),
                        confidence: Confidence::Suspected,
                        supported_by: vec!["gpu-xid.79".into(), "thermal.gpu".into()],
                        against: vec!["a single event is not a pattern: it happened once in this recording".into()],
                    },
                    Hypothesis {
                        title: "A sudden power interruption".into(),
                        confidence: Confidence::Uncertain,
                        supported_by: Vec::new(),
                        against: vec![
                            "the GPU reported a fault before the stop, which is not what a plain power cut looks like"
                                .into(),
                        ],
                    },
                ]
            } else {
                Vec::new()
            },
            caveats: vec![
                "Clock frequency changes are never used as evidence of instability.".into(),
                "A recording that stops does not by itself show that Linux crashed.".into(),
                "Verified means a deterministic or explicit hardware/kernel report, not a diagnosis of the part."
                    .into(),
            ],
            excluded: vec!["GPU clock changes (they follow load and power state)".into()],
        })
    }
}

impl SessionDef {
    /// `start ..= last record` as a range.
    pub(crate) fn span(&self) -> TimeRange {
        TimeRange::new(self.start, self.last_record + 1)
    }

    /// `true` for a recording that ended without a stop record.
    pub(crate) fn is_unterminated(&self) -> bool {
        self.state == SessionState::Unterminated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_store::BucketStatus;

    const NOW: i64 = 1_797_735_600_000;

    fn all_metrics(w: &World, d: &SessionDef) -> Vec<MetricId> {
        let mut ids: Vec<MetricId> = w.catalogue(d).into_iter().map(|c| c.id).collect();
        ids.push(MetricId::new("mem.swap.used"));
        ids
    }

    #[test]
    fn the_world_has_four_sessions_newest_first_with_one_live() {
        let w = World::new(NOW);
        let defs = w.defs();
        assert_eq!(defs.len(), 4);
        assert_eq!(defs.iter().filter(|d| d.state == SessionState::Active).count(), 1);
        assert!(defs.windows(2).all(|p| p[0].start > p[1].start), "newest first");
        assert_eq!(w.summaries().len(), 4);
        assert!(w.def(&defs[1].id).is_some());
        assert!(w.def(&SessionId::new(1, 1)).is_none());
    }

    #[test]
    fn metric_lanes_cover_every_unavailable_state_and_never_hold_a_zero_for_them() {
        let w = World::new(NOW);
        let live = &w.defs()[0];
        let tl = w.timeline(live, None, Some(Severity::Warning), &all_metrics(&w, live), 400, 120);
        let lane = |id: &str| tl.lanes.metrics.iter().find(|l| l.metric.as_str() == id).unwrap();
        let series = |id: &str| lane(id).series.value().unwrap().series.clone();
        let reasons = |id: &str| -> Vec<Option<Unavailable>> {
            series(id).buckets.iter().filter(|b| b.stats.is_none() && !b.in_gap).map(|b| b.unavailable).collect()
        };
        assert!(reasons("cpu.rapl.package_0.power").iter().all(|r| *r == Some(Unavailable::PermissionDenied)));
        assert!(reasons("gpu.0.fan_rpm").iter().all(|r| *r == Some(Unavailable::Unsupported)));
        assert!(reasons("hwmon.nvme.composite").contains(&Some(Unavailable::Asleep)));
        assert!(series("cpu.total.util").buckets.iter().any(|b| b.in_gap), "a gap is a break, not a value");
        assert!(series("cpu.total.util").buckets.iter().any(|b| b.stats.is_some()));
        match &lane("mem.swap.used").series {
            Reading::Unavailable(m) => assert_eq!(m.kind, Unavailable::NotPresent),
            other => panic!("{other:?}"),
        }
        for l in &tl.lanes.metrics {
            if let Some(s) = l.series.value() {
                for b in &s.series.buckets {
                    assert_eq!(b.status() == BucketStatus::Data, b.stats.is_some());
                    if let Some(st) = &b.stats {
                        assert!(st.min.is_finite() && st.avg.is_finite() && st.max.is_finite());
                    }
                }
            }
        }
    }

    #[test]
    fn the_live_session_has_a_running_test_a_gap_notes_and_service_changes() {
        let w = World::new(NOW);
        let live = &w.defs()[0];
        let tl = w.timeline(live, None, None, &[], 400, 120);
        assert!(tl.lanes.tests.iter().any(|b| b.state == TestState::Running && b.range.end_ms >= live.last_record));
        assert!(tl.lanes.tests.iter().any(|b| b.state == TestState::Finished));
        assert!(tl.lanes.recording.iter().any(|s| matches!(s.state, RecordingState::Gap { .. })));
        assert!(!tl.lanes.annotations.is_empty());
        assert!(!tl.lanes.services.is_empty());
        assert_eq!(tl.lanes.boots.len(), 1);
    }

    #[test]
    fn many_events_turn_into_density_and_the_filter_reduces_them() {
        let w = World::new(NOW);
        let live = &w.defs()[0];
        let dense = w.timeline(live, None, Some(Severity::Debug), &[], 10, 60);
        assert_eq!(dense.lanes.events.mode, EventLaneMode::Density);
        assert_eq!(
            dense.lanes.events.density.iter().map(|b| u64::from(b.total)).sum::<u64>(),
            dense.lanes.events.total
        );
        let sparse = w.timeline(live, None, Some(Severity::Error), &[], 400, 60);
        assert!(sparse.lanes.events.total < dense.lanes.events.total);
        assert!(sparse.lanes.events.ticks.iter().all(|t| t.severity.is_at_least(Severity::Error)));
    }

    #[test]
    fn the_unterminated_sessions_show_unfinished_tests_hatched_time_and_two_boots() {
        let w = World::new(NOW);
        let defs = w.defs();
        let prev = defs.iter().find(|d| d.kind == Kind::Previous).unwrap();
        let tl = w.timeline(
            prev,
            Some(TimeRange::new(prev.last_sample - 5 * MIN, prev.last_record + 4 * MIN)),
            None,
            &[],
            400,
            60,
        );
        assert!(tl.lanes.tests.iter().any(|b| b.state == TestState::Unfinished));
        let two = defs.iter().find(|d| d.kind == Kind::TwoBoots).unwrap();
        let tl = w.timeline(two, None, None, &[], 400, 60);
        assert_eq!(tl.lanes.boots.len(), 2);
        assert!(tl.lanes.boots.iter().all(|b| b.label.len() == 8));
    }

    #[test]
    fn previous_run_reports_differ_by_session_and_the_live_one_is_not_applicable() {
        let w = World::new(NOW);
        let defs = w.defs();
        let get = |k: Kind| defs.iter().find(|d| d.kind == k).unwrap();
        let prev = w.previous_run(get(Kind::Previous), 10).unwrap();
        assert_eq!(prev.ending.class, EndingClass::PowerLossOrHardResetSuspected);
        assert!(matches!(prev.previous_boot_logs, PreviousBootLogs::Available { .. }));
        assert_eq!(prev.unfinished_tests.len(), 2);
        assert!(
            prev.unfinished_tests
                .iter()
                .all(|t| matches!(&t.verdict, Verdict::Interrupted { reason } if reason == UNFINISHED_TEST_REASON))
        );
        let two = w.previous_run(get(Kind::TwoBoots), 10).unwrap();
        assert_eq!(two.ending.class, EndingClass::Unknown);
        assert!(matches!(
            two.previous_boot_logs,
            PreviousBootLogs::Unavailable { reason: LogsUnavailable::BootNotRetained, .. }
        ));
        let clean = w.previous_run(get(Kind::Clean), 10).unwrap();
        assert_eq!(clean.ending.class, EndingClass::CleanShutdownSeen);
        assert!(w.previous_run(get(Kind::Live), 10).is_err());
        for r in [&prev, &two, &clean] {
            assert!(r.final_window.start_ms < r.final_window.end_ms);
            assert!(r.caveats.iter().any(|c| c == CAVEAT_RECORDING_INTERRUPTION));
        }
    }

    #[test]
    fn incident_reports_are_clamped_and_only_the_failed_session_has_findings() {
        let w = World::new(NOW);
        let defs = w.defs();
        let prev = defs.iter().find(|d| d.kind == Kind::Previous).unwrap();
        let r = w.incident(prev, Some(i64::MAX)).unwrap();
        assert!(r.windows.incident_point_ms.unwrap() <= prev.last_record);
        assert_eq!(r.findings.len(), 4);
        assert_eq!(r.suggested_tests.len(), 2);
        assert_eq!(r.assessment.verified + r.assessment.suspected + r.assessment.uncertain, 4);
        let live = w.incident(&defs[0], None).unwrap();
        assert!(live.findings.is_empty() && live.suggested_tests.is_empty());
        assert_eq!(live.assessment.state, AssessmentState::Inconclusive);
    }

    #[test]
    fn worlds_made_within_an_hour_hold_the_same_recordings() {
        // a time of its own: the anchor belongs to the thread, and one thread may run several tests
        let now = NOW + 1000 * 24 * 60 * MIN;
        let ids = |now| World::new(now).defs().into_iter().map(|d| d.id).collect::<Vec<_>>();
        let first = ids(now);
        assert_eq!(ids(now + 5 * MIN), first, "a view opened later shows the same recordings");
        assert_eq!(ids(now + 59 * MIN), first);
        assert_ne!(ids(now + 61 * MIN), first, "an old world is not kept for ever");
        assert_ne!(ids(now), ids(now + 61 * MIN), "a clock that goes back starts a new one");
    }

    #[test]
    fn the_world_is_deterministic() {
        let a = World::new(NOW);
        let b = World::new(NOW);
        let d = &a.defs()[1];
        let m = [MetricId::new("gpu.0.temp")];
        assert_eq!(a.timeline(d, None, None, &m, 400, 80), b.timeline(d, None, None, &m, 400, 80));
        assert_eq!(a.incident(d, None).unwrap(), b.incident(d, None).unwrap());
    }
}
