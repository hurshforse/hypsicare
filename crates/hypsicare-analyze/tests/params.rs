//! Suggested-test parameters must decode into the engines' own strict parameter structs.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_analyze::Scope;
use hypsicare_analyze::incident::{IncidentRequest, build_incident};
use hypsicare_analyze::query::Query;
use hypsicare_core::{EventTag, Severity, TestKind, Unit};
use hypsicare_engines::cpu::CpuStressParams;
use hypsicare_engines::ram::RamParams;
use hypsicare_engines::storage::StorageVerifyParams;

#[test]
fn every_suggested_cpu_ram_and_storage_param_decodes_strictly() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 20 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 5.0)]);
    let end = T0 + 20 * MIN;
    r.kernel(
        end - 30 * SEC,
        Severity::Critical,
        "mce: [Hardware Error]: Machine check events logged",
        &[EventTag::Mce],
    );
    r.kernel(end - 29 * SEC, Severity::Error, "Out of memory: Killed process 1 (x)", &[EventTag::Oom]);
    r.kernel(end - 28 * SEC, Severity::Error, "blk_update_request: I/O error, dev nvme0n1, sector 5", &[]);
    r.kernel(
        end - 27 * SEC,
        Severity::Warning,
        "CPU temperature above threshold, cpu clock throttled",
        &[EventTag::Thermal],
    );
    r.kernel(
        end - 26 * SEC,
        Severity::Error,
        "NVRM: Xid (PCI:0000:01:00): 79, GPU has fallen off the bus.",
        &[EventTag::GpuReset],
    );
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    let mut kinds = std::collections::BTreeSet::new();
    for t in &rep.suggested_tests {
        assert_eq!(t.spec.kind, t.kind);
        match t.kind {
            TestKind::CpuStress => {
                let p: CpuStressParams = serde_json::from_value(t.spec.params.clone()).unwrap();
                let _ = p;
            }
            TestKind::Ram => {
                let p: RamParams = serde_json::from_value(t.spec.params.clone()).unwrap();
                assert!(p.fraction_of_available > 0.0 && p.fraction_of_available < 1.0);
            }
            TestKind::StorageRead => {
                let p: StorageVerifyParams = serde_json::from_value(t.spec.params.clone()).unwrap();
                assert_eq!(t.spec.params["path"], "/dev/nvme0n1");
                let _ = p;
            }
            // Vram and GpuCompute engines live in hypsicare-gpu, which this crate must not link;
            // their keys were checked against its source (VramParams: `passes`).
            _ => {}
        }
        kinds.insert(format!("{:?}", t.kind));
    }
    for k in ["CpuStress", "Ram", "StorageRead", "Vram", "GpuCompute"] {
        assert!(kinds.contains(k), "missing suggestion kind {k}: {kinds:?}");
    }
}

/// Every key of `suggested` must survive a decode into `T` and back: the GPU and network parameter types do
/// not reject unknown keys, so a renamed key would otherwise be silently ignored at run time.
fn keys_survive<T: serde::Serialize + serde::de::DeserializeOwned>(suggested: &serde_json::Value) -> T {
    let decoded: T = serde_json::from_value(suggested.clone()).unwrap();
    let back = serde_json::to_value(&decoded).unwrap();
    for (k, v) in suggested.as_object().unwrap() {
        assert_eq!(back.get(k), Some(v), "key {k} did not round-trip: {back}");
    }
    decoded
}

#[test]
fn gpu_and_network_suggestions_decode_into_the_engines_own_types() {
    let e = env();
    let mut r = Rec::start(&e.store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    r.run(T0, T0 + 20 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 5.0)]);
    let end = T0 + 20 * MIN;
    r.kernel(
        end - 30 * SEC,
        Severity::Critical,
        "pcieport 0000:00:01.0: AER: Fatal error received",
        &[EventTag::PcieAer],
    );
    r.kernel(
        end - 28 * SEC,
        Severity::Error,
        "NVRM: Xid (PCI:0000:01:00): 79, GPU has fallen off the bus.",
        &[EventTag::GpuReset],
    );
    r.kernel(end - 26 * SEC, Severity::Warning, "eth0: Link is Down", &[EventTag::NetLinkDown]);
    r.abandon();
    let q = Query::new(&e.store, Scope::All);
    let rep = build_incident(&q, &IncidentRequest::new(sid(1))).unwrap();
    let mut seen: Vec<TestKind> = Vec::new();
    for t in &rep.suggested_tests {
        match t.kind {
            TestKind::GpuStress => {
                let cfg: hypsicare_gpu::bench::BenchConfig = serde_json::from_value(t.spec.params.clone()).unwrap();
                cfg.validate().unwrap();
                let tr = cfg.stress.and_then(|s| s.transitions).expect("load transitions");
                assert!(tr.load_seconds > 0.0 && tr.idle_seconds > 0.0);
                assert!(!cfg.integrity_pass);
            }
            TestKind::NetGuided => {
                let cfg: hypsicare_net::guided::GuidedConfig = keys_survive(&t.spec.params);
                assert!(cfg.duration_secs >= 2.0 && cfg.destination.is_none(), "no external traffic by default");
                let spec = hypsicare_core::TestSpec { params: t.spec.params.clone(), ..t.spec.clone() };
                hypsicare_net::guided::NetGuidedTest::from_spec(&spec).unwrap();
            }
            TestKind::Vram => {
                let p: hypsicare_gpu::vram::VramParams = keys_survive(&t.spec.params);
                assert!(p.passes >= 1);
            }
            TestKind::GpuCompute => {
                let _: hypsicare_gpu::compute::ComputeParams = keys_survive(&t.spec.params);
            }
            _ => {}
        }
        seen.push(t.kind);
    }
    for k in [TestKind::GpuStress, TestKind::NetGuided, TestKind::Vram, TestKind::GpuCompute] {
        assert!(seen.contains(&k), "{k:?} not suggested: {seen:?}");
    }
}
