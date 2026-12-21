//! Builds the right engine for a [`TestSpec`].

use crate::common::FaultGate;
use crate::cpu::{CpuBench, CpuStress};
use crate::ram::RamTest;
use crate::storage::{StorageIo, StorageVerify, StorageWriteTest};
use hypsicare_core::{DiagnosticTest, TestKind, TestSpec};

/// Why no engine could be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// This crate does not implement the kind (GPU, network, ... live in other crates).
    #[error("test kind `{}` is not provided by hypsicare-engines", .0.name())]
    UnsupportedKind(TestKind),
}

/// Kinds this crate can build.
pub const SUPPORTED_KINDS: [TestKind; 6] = [
    TestKind::CpuBench,
    TestKind::CpuStress,
    TestKind::Ram,
    TestKind::StorageRead,
    TestKind::StorageIo,
    TestKind::StorageWrite,
];

/// Creates the engine for `spec.kind`. Parameters are validated when the test runs (an invalid
/// parameter set ends as `Verdict::Failed`, never as a panic).
///
/// # Errors
/// [`BuildError::UnsupportedKind`] for kinds implemented elsewhere.
pub fn build_test(spec: TestSpec, gate: FaultGate) -> Result<Box<dyn DiagnosticTest>, BuildError> {
    Ok(match spec.kind {
        TestKind::CpuBench => Box::new(CpuBench::new(spec).with_fault_gate(gate)),
        TestKind::CpuStress => Box::new(CpuStress::new(spec).with_fault_gate(gate)),
        TestKind::Ram => Box::new(RamTest::new(spec).with_fault_gate(gate)),
        TestKind::StorageRead => Box::new(StorageVerify::new(spec).with_fault_gate(gate)),
        TestKind::StorageIo => Box::new(StorageIo::new(spec).with_fault_gate(gate)),
        TestKind::StorageWrite => Box::new(StorageWriteTest::new(spec).with_fault_gate(gate)),
        other => return Err(BuildError::UnsupportedKind(other)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_supported_and_rejects_others() {
        for k in SUPPORTED_KINDS {
            let t = build_test(TestSpec::new(k, "x"), FaultGate::default()).unwrap();
            assert_eq!(t.spec().kind, k);
        }
        for k in [TestKind::GpuStress, TestKind::Combined, TestKind::NetGuided, TestKind::Vram] {
            assert_eq!(
                build_test(TestSpec::new(k, "x"), FaultGate::default()).err(),
                Some(BuildError::UnsupportedKind(k))
            );
        }
    }
}
