//! What the Stability view needs from the machine, behind a trait: facts about the host, the GPUs and the
//! storage target. The real implementation reads `/proc`, `/sys` and (only when a GPU test is ticked) the
//! Vulkan adapter list; the demo implementation is deterministic and synthetic. Every method may block, so
//! the view only calls them from jobs.

// The module is private to the view; its items are documented but not exported.
#![allow(unreachable_pub)]

use crate::services::testctl::hwmon_cpu_temperature;
use hypsicare_core::{Missing, Reading, SysRoot, TestMismatch, TestResult, TestRunId, TestSpec, Timestamp, Verdict};
use hypsicare_engines::HostFacts;
use std::path::{Path, PathBuf};

/// What the machine is, as far as the plan needs to know.
#[derive(Debug, Clone, PartialEq)]
pub struct HostInfo {
    /// Logical CPUs and memory.
    pub facts: HostFacts,
    /// The CPU temperature sensor the temperature limit would watch.
    pub temperature: Reading<f64>,
    /// A directory on a real disk to offer for the write test.
    pub default_write_dir: PathBuf,
}

/// One graphics adapter.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuInfo {
    /// Adapter name.
    pub name: String,
    /// `DiscreteGpu`, `IntegratedGpu`, `Cpu`, ...
    pub device_type: String,
    /// Driver name and version.
    pub driver: Reading<String>,
}

impl GpuInfo {
    /// A software renderer: the GPU tests refuse to run on it.
    #[must_use]
    pub fn is_software(&self) -> bool {
        self.device_type.eq_ignore_ascii_case("cpu")
    }
}

/// What a storage target turned out to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetKind {
    /// A regular file of this size.
    File(u64),
    /// A block device.
    Device,
    /// A directory.
    Directory,
}

/// The facts the view needs from the machine.
pub trait StabilityProvider: Send + Sync {
    /// Probes the host.
    ///
    /// # Errors
    /// The facts could not be read at all.
    fn host(&self) -> Result<HostInfo, Missing>;

    /// The graphics adapters (touches the Vulkan driver: only asked for when a GPU test is ticked).
    fn gpus(&self) -> Reading<Vec<GpuInfo>>;

    /// What `path` is, or why it cannot be used (`NotPresent`, `PermissionDenied`, `Error`).
    fn check_target(&self, path: &str) -> Reading<TargetKind>;

    /// Results that were "already finished" when the view opened (demo only; the real view starts empty).
    fn seed_results(&self, now_ms: i64) -> Vec<TestResult>;
}

/// The real machine.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealProvider;

impl StabilityProvider for RealProvider {
    fn host(&self) -> Result<HostInfo, Missing> {
        let facts = HostFacts::probe(&SysRoot::real());
        let var_tmp = Path::new("/var/tmp");
        Ok(HostInfo {
            facts,
            temperature: hwmon_cpu_temperature(Path::new("/sys/class/hwmon")),
            default_write_dir: if var_tmp.is_dir() { var_tmp.to_path_buf() } else { std::env::temp_dir() },
        })
    }

    fn gpus(&self) -> Reading<Vec<GpuInfo>> {
        let adapters = hypsicare_gpu::device::enumerate_adapters();
        if adapters.is_empty() {
            return Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no Vulkan adapter was found");
        }
        Reading::new(
            adapters
                .into_iter()
                .map(|a| GpuInfo {
                    driver: if a.driver.is_empty() {
                        Reading::missing_with(hypsicare_core::Unavailable::Unsupported, "the driver reports no name")
                    } else {
                        Reading::new(format!("{} {}", a.driver, a.driver_info).trim().to_string())
                    },
                    device_type: a.device_type,
                    name: a.name,
                })
                .collect(),
        )
    }

    fn check_target(&self, path: &str) -> Reading<TargetKind> {
        use std::os::unix::fs::FileTypeExt;
        let p = Path::new(path.trim());
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => Reading::new(TargetKind::Directory),
            Ok(m) if m.file_type().is_block_device() => match std::fs::File::open(p) {
                Ok(_) => Reading::new(TargetKind::Device),
                Err(e) => Reading::Unavailable(Missing::from_io(&e, "the device")),
            },
            Ok(m) if m.is_file() => match std::fs::File::open(p) {
                Ok(_) => Reading::new(TargetKind::File(m.len())),
                Err(e) => Reading::Unavailable(Missing::from_io(&e, "the file")),
            },
            Ok(_) => Reading::missing_with(hypsicare_core::Unavailable::Unsupported, "not a file, directory or device"),
            Err(e) => Reading::Unavailable(Missing::from_io(&e, "the path")),
        }
    }

    fn seed_results(&self, _now_ms: i64) -> Vec<TestResult> {
        Vec::new()
    }
}

/// Synthetic data for `--demo` and the tests. Everything here is made up and labelled as such.
#[derive(Debug, Clone, Copy, Default)]
pub struct DemoProvider;

/// Installed memory of the synthetic machine (matches the demo histories).
pub const DEMO_MEM_TOTAL: u64 = 32 << 30;

impl StabilityProvider for DemoProvider {
    fn host(&self) -> Result<HostInfo, Missing> {
        Ok(HostInfo {
            facts: HostFacts { logical_cpus: 16, mem_total: Some(DEMO_MEM_TOTAL), mem_available: Some(20 << 30) },
            temperature: Reading::new(54.0),
            default_write_dir: PathBuf::from("/var/tmp"),
        })
    }

    fn gpus(&self) -> Reading<Vec<GpuInfo>> {
        Reading::new(vec![
            GpuInfo {
                name: "Demo GPU 12 GB (synthetic)".into(),
                device_type: "DiscreteGpu".into(),
                driver: Reading::new("demo 1.0".into()),
            },
            GpuInfo {
                name: "llvmpipe (software, synthetic)".into(),
                device_type: "Cpu".into(),
                driver: Reading::missing_with(
                    hypsicare_core::Unavailable::Unsupported,
                    "a software renderer has no driver version",
                ),
            },
        ])
    }

    fn check_target(&self, path: &str) -> Reading<TargetKind> {
        let p = path.trim();
        if p.starts_with("/dev/sd") || p.starts_with("/dev/nvme") {
            Reading::Unavailable(Missing::permission_denied("raw devices are readable only by root"))
        } else if p.ends_with('/') || p == "/var/tmp" {
            Reading::new(TargetKind::Directory)
        } else if p.contains("missing") {
            Reading::Unavailable(Missing::not_present("no such file"))
        } else if p.contains("broken") {
            Reading::Unavailable(Missing::error("input/output error while opening the file"))
        } else {
            Reading::new(TargetKind::File(2 << 30))
        }
    }

    fn seed_results(&self, now_ms: i64) -> Vec<TestResult> {
        demo_results(now_ms)
    }
}

fn spec(kind: hypsicare_core::TestKind, name: &str, minutes: u64) -> TestSpec {
    let mut s = TestSpec::new(kind, name);
    s.duration_limit = Some(std::time::Duration::from_secs(minutes * 60));
    s
}

/// Demo results covering every verdict of the vocabulary and the RAM coverage states.
#[must_use]
pub fn demo_results(now_ms: i64) -> Vec<TestResult> {
    use hypsicare_core::{Coverage, Score, TestKind};
    let ts = |ago_s: i64| Timestamp::new(now_ms - ago_s * 1000, 0);
    let gib = |g: f64| (g * f64::from(1u32 << 30)) as u64;
    let mut out = Vec::new();

    let mut cpu = TestResult::with_verdict(
        TestRunId("demo-finished-1".into()),
        spec(TestKind::CpuStress, "CPU stress \u{b7} Quick check", 5),
        ts(3_900),
        ts(3_600),
        Verdict::CompletedNoErrors,
    );
    cpu.scores.push(Score {
        name: "iterations_per_s".into(),
        value: 1840.0,
        unit: "it/s".into(),
        higher_is_better: true,
    });
    out.push(cpu);

    let mut ram = TestResult::with_verdict(
        TestRunId("demo-finished-2".into()),
        spec(TestKind::Ram, "RAM test \u{b7} Quick check", 5),
        ts(3_900),
        ts(3_600),
        Verdict::CompletedNoErrors,
    );
    ram.coverage = Some(Coverage {
        requested_bytes: gib(8.0),
        covered_bytes: gib(7.9),
        inaccessible_bytes: Reading::new(DEMO_MEM_TOTAL - gib(7.9)),
        note: "synthetic demo coverage".into(),
    });
    out.push(ram);

    let mut bad = TestResult::with_verdict(
        TestRunId("demo-finished-3".into()),
        spec(TestKind::Ram, "RAM test \u{b7} Custom", 30),
        ts(2_400),
        ts(600),
        Verdict::VerifiedErrors { count: 3 },
    );
    bad.time_to_first_error = Some(std::time::Duration::from_secs(94));
    bad.coverage = Some(Coverage {
        requested_bytes: gib(16.0),
        covered_bytes: gib(15.8),
        inaccessible_bytes: Reading::missing_with(hypsicare_core::Unavailable::Error, "MemTotal could not be read"),
        note: "synthetic demo coverage".into(),
    });
    for (i, loc) in ["region 2, word 0x1f4a20", "region 2, word 0x1f4a28", "region 5, word 0x00c110"].iter().enumerate()
    {
        bad.mismatches.push(TestMismatch {
            ts: ts(2_300 - i as i64),
            worker: 2,
            location: (*loc).to_string(),
            expected: "0xaaaaaaaaaaaaaaaa".into(),
            actual: "0xaaaaaaaaaaaaaaae".into(),
            detail: "walking ones, pass 2 (synthetic)".into(),
        });
    }
    out.push(bad);

    out.push(TestResult::with_verdict(
        TestRunId("demo-finished-4".into()),
        spec(TestKind::StorageWrite, "Storage write \u{b7} Custom", 0),
        ts(1_800),
        ts(1_770),
        Verdict::Interrupted { reason: "stopped by user".into() },
    ));
    out.push(TestResult::with_verdict(
        TestRunId("demo-finished-5".into()),
        spec(TestKind::GpuCompute, "GPU compute \u{b7} Custom", 0),
        ts(1_500),
        ts(1_499),
        Verdict::Failed { reason: "no usable GPU: the demo has none to launch".into() },
    ));
    out.push(TestResult::with_verdict(
        TestRunId("demo-finished-6".into()),
        spec(TestKind::StorageRead, "Storage read \u{b7} Custom", 0),
        ts(900),
        ts(899),
        Verdict::Unsupported { reason: "the raw device needs the privileged helper".into() },
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_provider_covers_the_target_states() {
        let p = DemoProvider;
        assert!(matches!(p.check_target("/data/disk.img").into_value(), Some(TargetKind::File(_))));
        assert_eq!(
            p.check_target("/dev/sdb").missing_reason().map(|m| m.kind),
            Some(hypsicare_core::Unavailable::PermissionDenied)
        );
        assert_eq!(
            p.check_target("/x/missing").missing_reason().map(|m| m.kind),
            Some(hypsicare_core::Unavailable::NotPresent)
        );
        assert_eq!(
            p.check_target("/x/broken").missing_reason().map(|m| m.kind),
            Some(hypsicare_core::Unavailable::Error)
        );
        assert_eq!(p.check_target("/var/tmp").into_value(), Some(TargetKind::Directory));
    }

    #[test]
    fn the_demo_results_show_every_verdict() {
        let r = demo_results(1_700_000_000_000);
        let mut kinds: Vec<&str> = r
            .iter()
            .map(|r| match r.verdict {
                Verdict::CompletedNoErrors => "ok",
                Verdict::VerifiedErrors { .. } => "errors",
                Verdict::Interrupted { .. } => "interrupted",
                Verdict::Failed { .. } => "failed",
                Verdict::Unsupported { .. } => "unsupported",
                _ => "other",
            })
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds, ["errors", "failed", "interrupted", "ok", "unsupported"]);
    }

    #[test]
    fn the_real_provider_classifies_targets_without_inventing_sizes() {
        let d = tempfile::tempdir().expect("tempdir");
        let f = d.path().join("f.bin");
        std::fs::write(&f, [0u8; 10]).expect("write");
        let p = RealProvider;
        assert_eq!(p.check_target(&f.display().to_string()).into_value(), Some(TargetKind::File(10)));
        assert_eq!(p.check_target(&d.path().display().to_string()).into_value(), Some(TargetKind::Directory));
        let gone = d.path().join("nope");
        assert_eq!(
            p.check_target(&gone.display().to_string()).missing_reason().map(|m| m.kind),
            Some(hypsicare_core::Unavailable::NotPresent)
        );
        assert!(p.seed_results(0).is_empty());
    }
}
