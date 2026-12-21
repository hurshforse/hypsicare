//! A refused or malformed fault-injection request must not be labelled as an active injection: nothing is
//! injected, so the result must not carry `FAULT INJECTION ACTIVE`. Software adapter, like the other tests.

use hypsicare_core::testing::{FAULT_INJECTION_ENV, FAULT_INJECTION_NOTE, FAULT_INJECTION_PARAM};
use hypsicare_core::{CancelToken, CollectingSink, DiagnosticTest, TestSpec, Verdict};
use hypsicare_gpu::bench::{BenchConfig, MooseBench};
use hypsicare_gpu::compute::{ComputeMode, GpuComputeTest};
use hypsicare_gpu::device::GpuHandle;
use hypsicare_gpu::testutil::software_gpu;
use hypsicare_gpu::vram::VramTest;
use serde_json::{Value, json};

fn with_injection(mut spec: TestSpec, v: Value) -> TestSpec {
    if let Some(o) = spec.params.as_object_mut() {
        o.insert(FAULT_INJECTION_PARAM.into(), v);
    }
    spec
}

fn gate_in_env() -> bool {
    std::env::var(FAULT_INJECTION_ENV).as_deref() == Ok("1")
}

fn assert_refused_and_unlabelled(r: &hypsicare_core::TestResult, what: &str) {
    assert!(matches!(r.verdict, Verdict::Failed { .. } | Verdict::Unsupported { .. }), "{what}: {:?}", r.verdict);
    assert!(r.mismatches.is_empty(), "{what}: nothing may be injected");
    assert!(
        !r.notes.iter().any(|n| n == FAULT_INJECTION_NOTE),
        "{what}: a refused injection request is labelled active: {:?}",
        r.notes
    );
}

#[test]
fn a_refused_injection_is_not_labelled_active_in_any_gpu_engine() {
    if gate_in_env() {
        return;
    }
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let fault = json!({"after_ops": 0, "kind": "BitFlip"});

    let spec = with_injection(GpuComputeTest::default_spec(ComputeMode::Burst), fault.clone());
    let r = GpuComputeTest::new(gpu.clone(), spec, false).run(&CancelToken::new(), &CollectingSink::new());
    assert_refused_and_unlabelled(&r, "gpu_compute");

    let spec = with_injection(VramTest::default_spec(None), fault.clone());
    let r = VramTest::new(gpu.clone(), spec, false).run(&CancelToken::new(), &CollectingSink::new());
    assert_refused_and_unlabelled(&r, "gpu_vram");

    let spec = with_injection(MooseBench::spec_for(&BenchConfig::tiny_test(), "gate".into()), fault);
    let r = MooseBench::new(gpu.clone(), spec, false).run(&CancelToken::new(), &CollectingSink::new());
    assert_refused_and_unlabelled(&r, "moose bench");

    // A malformed request (gate open) is refused as well and not labelled active either.
    let spec = with_injection(VramTest::default_spec(None), json!({"kind": "NoSuchFault"}));
    let r = VramTest::new(gpu, spec, true).run(&CancelToken::new(), &CollectingSink::new());
    assert_refused_and_unlabelled(&r, "gpu_vram malformed");
}
