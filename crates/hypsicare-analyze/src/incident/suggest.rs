//! Structured follow-up tests. The parameters use only keys the engines accept (checked by an integration
//! test that decodes them into the engines' own `deny_unknown_fields` structs). A suggestion is never run by
//! this crate: it is data for the caller, and every one needs the user's go-ahead.

use super::rules::{GroupKind, valid_block_device, whole_disk};
use hypsicare_core::{TestKind, TestSpec};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

/// A test that would narrow the cause down.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuggestedTest {
    /// Stable id (`kind` plus target), unique inside a report.
    pub id: String,
    /// The kind of test.
    pub kind: TestKind,
    /// A ready-to-submit spec (kind, name, params, duration limit).
    pub spec: TestSpec,
    /// Why this test, in plain words.
    pub rationale: String,
    /// The findings it follows up (finding ids).
    pub for_findings: Vec<String>,
    /// Always `true`: the user must approve before anything runs.
    pub needs_user_approval: bool,
}

/// Advice for something the application cannot run itself (a test that needs a reboot into another
/// environment). It is text for the user, never a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineGuidance {
    /// Stable id.
    pub id: String,
    /// Short title.
    pub title: String,
    /// What to do, step by step.
    pub steps: Vec<String>,
    /// Why this helps and what its result can and cannot show.
    pub rationale: String,
    /// The findings it follows up (finding ids).
    pub for_findings: Vec<String>,
}

fn spec(kind: TestKind, name: &str, params: serde_json::Value, minutes: u64) -> TestSpec {
    let mut s = TestSpec::new(kind, name);
    s.params = params;
    s.duration_limit = Some(Duration::from_secs(minutes * 60));
    s
}

fn push(out: &mut Vec<SuggestedTest>, id: String, spec: TestSpec, why: &str, finding: &str) {
    if let Some(existing) = out.iter_mut().find(|t| t.id == id) {
        if !existing.for_findings.iter().any(|f| f == finding) {
            existing.for_findings.push(finding.to_string());
        }
        return;
    }
    out.push(SuggestedTest {
        id,
        kind: spec.kind,
        spec,
        rationale: why.to_string(),
        for_findings: vec![finding.to_string()],
        needs_user_approval: true,
    });
}

/// Suggestions for one finding (`kind`, optional detail such as a device name).
pub(crate) fn for_finding(kind: GroupKind, detail: Option<&str>, finding_id: &str, out: &mut Vec<SuggestedTest>) {
    let ram = || spec(TestKind::Ram, "RAM pattern test", json!({"fraction_of_available": 0.5, "passes": 2}), 15);
    let cpu = || {
        spec(
            TestKind::CpuStress,
            "CPU stress, one core at a time",
            json!({"mode": {"per_core": {"dwell_ms": 20_000}}, "pin": true}),
            15,
        )
    };
    let burst = || {
        spec(
            TestKind::CpuStress,
            "CPU load bursts",
            json!({"mode": {"burst": {"load_ms": 10_000, "idle_ms": 10_000}}}),
            10,
        )
    };
    let vram = || spec(TestKind::Vram, "VRAM pattern test", json!({"passes": 2}), 10);
    let ram_large = || {
        spec(TestKind::Ram, "RAM pattern test, larger coverage", json!({"fraction_of_available": 0.8, "passes": 4}), 45)
    };
    match kind {
        GroupKind::MachineCheck => {
            push(
                out,
                "cpu_stress.per_core".into(),
                cpu(),
                "A machine check can come from a CPU core that fails under load; testing one core at a time shows which.",
                finding_id,
            );
            push(out, "ram.pattern".into(), ram(), "Machine checks are also raised by memory faults.", finding_id);
        }
        GroupKind::MemoryUncorrected | GroupKind::MemoryCorrected => {
            push(
                out,
                "ram.pattern".into(),
                ram(),
                "The memory controller reported errors; a pattern test with verification can reproduce them.",
                finding_id,
            );
            push(
                out,
                "ram.coverage".into(),
                ram_large(),
                "A test that covers more of the memory for more passes has a better chance of reaching the failing cells than the quick one.",
                finding_id,
            );
        }
        GroupKind::OutOfMemory => {
            push(
                out,
                "ram.pattern".into(),
                ram(),
                "Rules out faulty memory as the reason available memory ran short (it does not examine what used the memory).",
                finding_id,
            );
        }
        GroupKind::GpuXid | GroupKind::GpuReset => {
            push(
                out,
                "vram.pattern".into(),
                vram(),
                "A GPU error report can come from video memory; a pattern test with verification checks it.",
                finding_id,
            );
            push(
                out,
                "gpu_compute.verify".into(),
                spec(TestKind::GpuCompute, "GPU compute with known answers", json!({}), 10),
                "A known-answer compute test shows whether the GPU computes correctly under load.",
                finding_id,
            );
            push(
                out,
                "gpu_stress.transitions".into(),
                moose_stress(),
                "Driver resets and GPU errors often happen when the load changes abruptly; Hypsi Bench stress alternates full load and idle to provoke that.",
                finding_id,
            );
        }
        GroupKind::StorageIoError | GroupKind::StorageTimeout | GroupKind::FilesystemError => {
            if let Some(dev) = detail.map(whole_disk).filter(|d| valid_block_device(d)) {
                push(
                    out,
                    format!("storage_read.{dev}"),
                    spec(
                        TestKind::StorageRead,
                        &format!("Read-only scan of {dev}"),
                        json!({"path": format!("/dev/{dev}")}),
                        30,
                    ),
                    "A read-only scan of the whole device shows whether the reported sectors or commands fail again. It writes nothing.",
                    finding_id,
                );
            }
        }
        GroupKind::ThermalEvent => {
            push(
                out,
                "cpu_stress.burst".into(),
                burst(),
                "Load bursts show how quickly the temperature climbs and whether cooling keeps up.",
                finding_id,
            );
        }
        GroupKind::Panic | GroupKind::Lockup | GroupKind::Watchdog => {
            push(
                out,
                "cpu_stress.per_core".into(),
                cpu(),
                "A hang or panic under load can come from an unstable CPU core.",
                finding_id,
            );
            push(out, "ram.pattern".into(), ram(), "A hang or panic can also come from unstable memory.", finding_id);
        }
        GroupKind::PcieFatal | GroupKind::PcieNonFatal | GroupKind::PcieCorrected => {
            push(
                out,
                "gpu_stress.transitions".into(),
                moose_stress(),
                "PCIe error reports often come from a heavily used device (commonly the GPU or an NVMe drive); alternating full load and idle also changes the link's power state, which is when a marginal link tends to fail. If the report names another device, test that device instead.",
                finding_id,
            );
        }
        GroupKind::ProcessCrash => {
            push(
                out,
                "ram.pattern".into(),
                ram(),
                "A single crashed program proves nothing, but repeated crashes of unrelated programs can come from faulty memory or an unstable CPU.",
                finding_id,
            );
            push(
                out,
                "cpu_stress.per_core".into(),
                cpu(),
                "Same reason: an unstable core corrupts whatever runs on it.",
                finding_id,
            );
        }
        GroupKind::UnitFailed => {
            push(
                out,
                "os_responsiveness.probe".into(),
                spec(TestKind::OsResponsiveness, "OS responsiveness probe", json!({}), 5),
                "A service that fails or times out while the machine is busy may be a symptom of stalls; the probe records scheduling and I/O latency without loading the machine.",
                finding_id,
            );
        }
        GroupKind::LinkDown => {
            push(
                out,
                "net_guided.probe".into(),
                spec(
                    TestKind::NetGuided,
                    "Guided network test",
                    json!({"duration_secs": 60.0, "outage_min_probes": 3}),
                    5,
                ),
                "The guided test probes the gateway, DNS and the route for a minute and tells apart a dead link, a lost gateway and a DNS problem.",
                finding_id,
            );
        }
        GroupKind::KernelWarn => {}
    }
}

/// The Hypsi Bench stress test with alternating load and idle phases. The parameters are the serialised
/// `BenchConfig` of `hypsicare-gpu` for the `Calf` preset in stress mode; a test in this crate's suite decodes
/// them into that type and runs its validation, so a drifting field fails there.
fn moose_stress() -> TestSpec {
    spec(
        TestKind::GpuStress,
        "Hypsi Bench stress with load transitions",
        json!({
            "frames": 1800,
            "frames_in_flight": 2,
            "gen_threads": 2,
            "integrity_pass": false,
            "integrity_settings": null,
            "preset": "Calf",
            "settings": {
                "density": "Low",
                "height": 720,
                "lighting": "Basic",
                "mesh": "High",
                "msaa": 2,
                "reflection": "Off",
                "shadows": {"key_and_rims": false, "resolution": 1024},
                "sim": "Guard",
                "strand_scale": 1.0,
                "width": 1280
            },
            "stress": {"transitions": {"idle_seconds": 10.0, "load_seconds": 20.0}},
            "warmup_frames": 60
        }),
        10,
    )
}

/// Offline memory-test advice for a finding kind, if memory is a candidate cause.
pub(crate) fn offline_for(kind: GroupKind, finding_id: &str, out: &mut Vec<OfflineGuidance>) {
    if !matches!(
        kind,
        GroupKind::MachineCheck
            | GroupKind::MemoryUncorrected
            | GroupKind::MemoryCorrected
            | GroupKind::Panic
            | GroupKind::Lockup
            | GroupKind::Watchdog
    ) {
        return;
    }
    offline_memtest(finding_id, out);
}

/// Adds (or extends) the offline memory-test advice.
pub(crate) fn offline_memtest(finding_id: &str, out: &mut Vec<OfflineGuidance>) {
    if let Some(g) = out.iter_mut().find(|g| g.id == "memtest.offline") {
        if !g.for_findings.iter().any(|f| f == finding_id) {
            g.for_findings.push(finding_id.to_string());
        }
        return;
    }
    out.push(OfflineGuidance {
        id: "memtest.offline".into(),
        title: "Test the memory from outside the operating system".into(),
        steps: vec![
            "Prepare a memory tester that boots on its own (for example MemTest86+, which many distributions offer as a boot menu entry or a bootable image).".into(),
            "Reboot into it with the machine at its normal settings (the same memory profile and clocks as when the problem occurred).".into(),
            "Let it complete at least four full passes; an intermittent fault can need many hours.".into(),
            "Write down the pass count and any reported error addresses, then compare with a run at stock settings.".into(),
        ],
        rationale: "A tester that runs without an operating system can reach almost all of the memory, which an in-system test cannot (the system keeps part of it). Errors it reports are deterministic mismatches; a clean run does not prove the memory is good.".into(),
        for_findings: vec![finding_id.to_string()],
    });
}

/// Suggestion for a rising temperature without a log line.
pub(crate) fn for_thermal_ramp(finding_id: &str, out: &mut Vec<SuggestedTest>) {
    for_finding(GroupKind::ThermalEvent, None, finding_id, out);
}
