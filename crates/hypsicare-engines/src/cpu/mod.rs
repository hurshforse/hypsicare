//! CPU engines: verified-arithmetic kernels, the fixed-work benchmark and the stress test.

pub mod bench;
pub mod kernels;
pub mod stress;

pub use bench::{BenchMode, CpuBench, CpuBenchParams};
pub use kernels::{Kernel, KernelKind, KernelOutput};
pub use stress::{CpuStress, CpuStressParams, StressMode, WorkingSet};

#[cfg(test)]
mod tests {
    use super::bench::{DEFAULT_CHUNKS, EXPECTED_CHECKSUM_DEFAULT, reference_checksum};
    use super::*;
    use crate::common::{FaultGate, hex64};
    use hypsicare_core::{
        CancelToken, CollectingSink, DiagnosticTest, NullSink, ResourceBudget, TestKind, TestSpec, Verdict,
    };
    use serde_json::json;
    use std::time::{Duration, Instant};

    fn spec(kind: TestKind, params: serde_json::Value, dur: Option<Duration>) -> TestSpec {
        let mut s = TestSpec::new(kind, "t");
        s.params = params;
        s.duration_limit = dur;
        s.budget = ResourceBudget { workers: Some(2), memory_bytes: Some(64 << 20), disk_bytes: None, intensity: 1.0 };
        s
    }

    fn gate() -> FaultGate {
        FaultGate::harness(true)
    }

    fn closed() -> FaultGate {
        FaultGate::harness(false).with_env(None)
    }

    fn small_stress(extra: serde_json::Value, dur_ms: u64) -> TestSpec {
        let mut p = json!({
            "ws_bytes": {"small": 65536, "medium": 262144, "large": 1048576},
            "dwell_ms": 60, "progress_interval_ms": 50
        });
        for (k, v) in extra.as_object().expect("object") {
            p[k] = v.clone();
        }
        spec(TestKind::CpuStress, p, Some(Duration::from_millis(dur_ms)))
    }

    #[test]
    fn default_benchmark_checksum_is_pinned() {
        assert_eq!(reference_checksum(DEFAULT_CHUNKS).unwrap(), EXPECTED_CHECKSUM_DEFAULT);
        assert_eq!(reference_checksum(8).unwrap(), reference_checksum(8).unwrap());
        assert_ne!(reference_checksum(8).unwrap(), reference_checksum(9).unwrap());
    }

    #[test]
    fn benchmark_is_thread_count_independent_and_scored() {
        let want = reference_checksum(8).unwrap();
        for threads in [1usize, 2] {
            let s = spec(TestKind::CpuBench, json!({"chunks": 8, "repeats": 2, "threads": threads}), None);
            let r = CpuBench::new(s).run(&CancelToken::new(), &NullSink);
            assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
            assert!(r.notes.iter().any(|n| n.contains(&format!("{want:#018x}"))), "{:?}", r.notes);
            let names: Vec<_> = r.scores.iter().map(|s| s.name.as_str()).collect();
            assert!(names.contains(&"cpu_single_core_score") && names.contains(&"cpu_multi_core_score"), "{names:?}");
            assert!(r.scores.iter().all(|s| s.value.is_finite() && s.value > 0.0));
        }
    }

    #[test]
    fn benchmark_detects_wrong_expected_checksum() {
        let s = spec(
            TestKind::CpuBench,
            json!({"chunks": 4, "repeats": 1, "mode": "single", "expected_checksum": "0x1234"}),
            None,
        );
        let r = CpuBench::new(s).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::VerifiedErrors { .. }), "{:?}", r.verdict);
        let s = spec(TestKind::CpuBench, json!({"chunks": 4, "expected_checksum": "zz"}), None);
        assert!(matches!(CpuBench::new(s).run(&CancelToken::new(), &NullSink).verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn benchmark_injected_fault_is_detected_with_location_values_and_ttfe() {
        let chunks = 6u32;
        let reference = hex64(reference_checksum(chunks).unwrap());
        for warmup in [false, true] {
            let s = spec(
                TestKind::CpuBench,
                json!({"chunks": chunks, "repeats": 1, "mode": "single", "warmup": warmup,
                       "inject_fault": {"after_ops": 0, "kind": "BitFlip"}}),
                None,
            );
            let sink = CollectingSink::new();
            let r = CpuBench::new(s.clone()).with_fault_gate(gate()).run(&CancelToken::new(), &sink);
            // Exactly one pass is corrupted (the first one); the clean pass must NOT be the one reported.
            assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "warmup={warmup}: {:?}", r.verdict);
            let m = &r.mismatches[0];
            assert_eq!(m.expected, reference, "warmup={warmup}: expected is the true checksum");
            assert_ne!(m.actual, reference, "warmup={warmup}");
            assert!(m.location.contains("pass 1"), "warmup={warmup}: {}", m.location);
            assert_eq!(m.location.contains("warm-up"), warmup, "{}", m.location);
            assert!(m.location.contains("mode single"), "{}", m.location);
            let ttfe = r.time_to_first_error.expect("ttfe");
            let total = r.ended.boot_delta_ns(&r.started).map_or(Duration::MAX, Duration::from_nanos);
            assert!(ttfe <= total + Duration::from_millis(50), "{ttfe:?} vs {total:?}");
            assert!(r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE"));
            assert_eq!(sink.mismatches().len(), 1);
            // Gate closed: refused, nothing runs.
            let r = CpuBench::new(s).with_fault_gate(closed()).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::Unsupported { .. }), "{:?}", r.verdict);
        }
    }

    #[test]
    fn benchmark_intrinsic_known_answer_failure_reaches_the_verdict() {
        for kind in [KernelKind::MersenneLl, KernelKind::NttMul] {
            let s =
                spec(TestKind::CpuBench, json!({"chunks": 3, "repeats": 1, "mode": "single", "warmup": false}), None);
            let r = CpuBench::new(s).with_internal_corruption(kind).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::VerifiedErrors { count } if count >= 1), "{kind:?}: {:?}", r.verdict);
            let m = &r.mismatches[0];
            assert!(m.location.contains(&format!("kernel {}", kind.name())), "{}", m.location);
            assert!(r.time_to_first_error.is_some());
        }
    }

    #[test]
    fn benchmark_reference_is_independent_of_the_timed_passes() {
        // chunks != 64 has no built-in answer; the reference must still come from a clean run.
        let s = spec(
            TestKind::CpuBench,
            json!({"chunks": 4, "repeats": 1, "mode": "single", "warmup": false,
                   "inject_fault": {"after_ops": 0, "kind": "WrongResult"}}),
            None,
        );
        let r = CpuBench::new(s).with_fault_gate(gate()).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::VerifiedErrors { count: 1 }), "{:?}", r.verdict);
    }

    #[test]
    fn scalar_reference_path_matches_the_fast_path_for_every_kernel() {
        for kind in KernelKind::ALL {
            for ws in [64 * 1024, 1 << 20] {
                let mut k = Kernel::new(kind, ws).unwrap();
                let fast = k.run(11, &|| false).unwrap();
                let scalar = k.run_scalar(11, &|| false).unwrap();
                assert_eq!(fast.digest, scalar.digest, "{kind:?} ws {ws}");
            }
        }
    }

    #[test]
    fn planned_duration_is_not_a_completion_for_fixed_work_or_for_work_never_done() {
        // Regression: duration_limit = 0 used to give CompletedNoErrors with zero scores/iterations.
        let bench = spec(TestKind::CpuBench, json!({"chunks": 8}), Some(Duration::ZERO));
        let r = CpuBench::new(bench).run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Interrupted { ref reason } if reason.contains("planned duration")),
            "{:?}",
            r.verdict
        );
        let stress = small_stress(json!({"working_set": "small"}), 0);
        let r = CpuStress::new(stress).run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Interrupted { ref reason } if reason.contains("planned duration")),
            "{:?}",
            r.verdict
        );
        // Stress that did run verified work and then reached its planned duration is a completion.
        let r = CpuStress::new(small_stress(json!({"working_set": "small"}), 300)).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
        assert!(r.scores.iter().any(|s| s.name == "stress_iterations" && s.value >= 2.0));
    }

    #[test]
    fn stress_setup_does_not_eat_the_planned_duration() {
        // The references (several scalar runs) are computed before the planned clock starts, so even a
        // short plan gets verified iterations on every worker.
        let s = small_stress(json!({"working_set": "blend"}), 200);
        let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
    }

    #[test]
    fn stress_intrinsic_known_answer_failures_reach_the_verdict() {
        // Only the intrinsic check can see this damage (the digest is taken before it).
        for kind in [KernelKind::MersenneLl, KernelKind::NttMul, KernelKind::FpFft] {
            let mut s = small_stress(json!({"kernels": [kind], "working_set": "small"}), 3000);
            s.budget.workers = Some(1);
            s.stop.on_first_error = true;
            let r = CpuStress::new(s).with_internal_corruption(kind).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::VerifiedErrors { count: 1 }), "{kind:?}: {:?}", r.verdict);
            let m = &r.mismatches[0];
            assert!(m.detail.contains("intrinsic check failed"), "{kind:?}: {}", m.detail);
            assert!(m.location.contains(&format!("kernel {}", kind.name())), "{}", m.location);
            assert_ne!(m.expected, m.actual);
        }
    }

    #[test]
    fn budget_is_an_upper_bound_for_workers_and_memory() {
        // Workers: params.threads = 4 but budget.workers = 1.
        let mut s = small_stress(json!({"working_set": "small", "threads": 4}), 300);
        s.budget.workers = Some(1);
        let sink = CollectingSink::new();
        let r = CpuStress::new(s).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
        let max_workers = sink
            .progress_events()
            .iter()
            .flat_map(|p| p.metrics.iter().filter(|(k, _)| k == "workers").map(|(_, v)| *v))
            .fold(0.0, f64::max);
        assert_eq!(max_workers, 1.0);
        assert!(r.notes.iter().any(|n| n.contains("reduced to the resource budget")), "{:?}", r.notes);
        // Memory: 3 MiB for 3 requested workers leaves 1 MiB each: allowed; 2 MiB for 3 workers does not.
        let mut s = small_stress(json!({"working_set": "small", "threads": 3}), 200);
        s.budget.workers = None;
        s.budget.memory_bytes = Some(2 << 20);
        let sink = CollectingSink::new();
        let r = CpuStress::new(s).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
        assert!(r.notes.iter().any(|n| n.contains("3 workers reduced to 2")), "{:?}", r.notes);
        // Bench threads are capped too.
        let mut s = spec(TestKind::CpuBench, json!({"chunks": 4, "repeats": 1, "mode": "multi", "threads": 4}), None);
        s.budget.workers = Some(1);
        let sink = CollectingSink::new();
        let r = CpuBench::new(s).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        assert!(sink.progress_events().iter().all(|p| p.metrics.iter().all(|(k, v)| k != "threads" || *v == 1.0)));
    }

    #[test]
    fn burst_period_overflow_is_a_clean_failure_not_a_panic() {
        for (l, i) in [(u64::MAX, 1), (1, u64::MAX), (u64::MAX / 2 + 1, u64::MAX / 2 + 1)] {
            let s = small_stress(json!({"mode": {"burst": {"load_ms": l, "idle_ms": i}}}), 100);
            let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
            match r.verdict {
                Verdict::Failed { reason } => {
                    assert!(!reason.contains("panicked") && reason.contains("burst"), "{reason}")
                }
                v => panic!("{v:?}"),
            }
        }
        let s = small_stress(json!({"mode": {"per_core": {"dwell_ms": u64::MAX}}}), 100);
        assert!(matches!(CpuStress::new(s).run(&CancelToken::new(), &NullSink).verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn misspelt_cpu_parameters_are_rejected() {
        for (k, p) in [
            (TestKind::CpuStress, json!({"working_sets": "small"})),
            (TestKind::CpuStress, json!({"ws_bytes": {"smal": 1}})),
            (TestKind::CpuBench, json!({"chunk": 3})),
        ] {
            let s = spec(k, p, None);
            let r = if k == TestKind::CpuBench {
                CpuBench::new(s).run(&CancelToken::new(), &NullSink)
            } else {
                CpuStress::new(s).run(&CancelToken::new(), &NullSink)
            };
            assert!(
                matches!(r.verdict, Verdict::Failed { ref reason } if reason.contains("unknown field")),
                "{:?}",
                r.verdict
            );
        }
    }

    #[test]
    fn stress_runs_clean_in_every_working_set() {
        for ws in ["small", "medium", "large", "blend"] {
            let s = small_stress(json!({"working_set": ws}), 450);
            let sink = CollectingSink::new();
            let r = CpuStress::new(s).run(&CancelToken::new(), &sink);
            assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{ws}: {:?} {:?}", r.verdict, r.mismatches);
            assert!(r.time_to_first_error.is_none());
            assert!(!sink.progress_events().is_empty(), "{ws}: no progress");
            assert!(r.scores.iter().any(|s| s.name == "stress_iterations" && s.value >= 1.0));
        }
    }

    #[test]
    fn stress_each_kernel_alone() {
        for k in KernelKind::ALL {
            let s = small_stress(json!({"kernels": [k], "working_set": "small"}), 500);
            let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
            assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{k:?}: {:?}", r.mismatches);
        }
    }

    #[test]
    fn stress_injected_fault_reports_location_and_ttfe() {
        let mut s = small_stress(
            json!({"kernels": ["sha256"], "working_set": "small", "inject_fault": {"after_ops": 3, "kind": "WrongResult"}}),
            3000,
        );
        s.budget.workers = Some(1);
        s.stop.on_first_error = true;
        let sink = CollectingSink::new();
        let start = Instant::now();
        let r = CpuStress::new(s.clone()).with_fault_gate(gate()).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?}", r.verdict);
        assert!(start.elapsed() < Duration::from_secs(2), "on_first_error must stop the run early");
        let m = &r.mismatches[0];
        assert_eq!(m.worker, 0);
        assert!(
            m.location.contains("kernel sha256") && m.location.contains("worker 0") && m.location.contains("core "),
            "{}",
            m.location
        );
        // Every iteration is one verification; ops 0..2 are clean, the 4th (after_ops = 3) is corrupted.
        assert!(m.location.contains("iter 4"), "{}", m.location);
        assert_ne!(m.expected, m.actual);
        assert!(m.detail.contains("transient"), "{}", m.detail);
        assert!(
            r.time_to_first_error.expect("ttfe")
                <= r.ended.boot_delta_ns(&r.started).map_or(Duration::MAX, Duration::from_nanos)
                    + Duration::from_millis(50)
        );
        assert!(r.notes.iter().any(|n| n == "FAULT INJECTION ACTIVE"));
        assert_eq!(sink.mismatches().len(), 1);
        // Closed gate refuses.
        let r = CpuStress::new(s).with_fault_gate(closed()).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::Unsupported { .. }));
    }

    #[test]
    fn unpinned_workers_never_claim_an_exact_core_and_pinned_ones_do() {
        let n = crate::common::allowed_cpus().len();
        let run = |pin: bool| {
            let mut s = small_stress(
                json!({"kernels": ["sha256"], "working_set": "small", "pin": pin,
                       "inject_fault": {"after_ops": 1, "kind": "WrongResult"}}),
                3000,
            );
            s.budget.workers = Some(1);
            s.stop.on_first_error = true;
            CpuStress::new(s).with_fault_gate(gate()).run(&CancelToken::new(), &NullSink)
        };
        if n > 1 {
            let r = run(false);
            let m = &r.mismatches[0];
            assert!(m.location.contains("core unknown (unpinned"), "{}", m.location);
            assert!(r.notes.iter().any(|n| n.contains("unpinned workers")), "{:?}", r.notes);
        }
        let r = run(true);
        let m = &r.mismatches[0];
        let digits: String =
            m.location.split("core ").nth(1).unwrap_or("").chars().take_while(char::is_ascii_digit).collect();
        assert!(!digits.is_empty() && !m.location.contains("unpinned"), "{}", m.location);
    }

    #[test]
    fn an_explicit_pin_false_that_is_overridden_by_one_worker_per_cpu_is_noted() {
        let n = crate::common::allowed_cpus().len();
        let run = |workers: usize| {
            let mut s = small_stress(json!({"kernels": ["sha256"], "working_set": "small", "pin": false}), 400);
            s.budget.workers = Some(workers);
            CpuStress::new(s).run(&CancelToken::new(), &NullSink)
        };
        if n > 1 {
            let r = run(1);
            assert!(!r.notes.iter().any(|x| x.contains("pin was off")), "{:?}", r.notes);
        }
        let r = run(n);
        assert!(r.notes.iter().any(|x| x.contains("pin was off in the parameters")), "{:?}", r.notes);
    }

    #[test]
    fn a_faulty_reference_core_is_named_and_does_not_blame_healthy_workers() {
        let cpus = crate::common::allowed_cpus();
        if cpus.len() < 3 {
            return;
        }
        let bad = cpus[0];
        let mut s = small_stress(json!({"kernels": ["sha256"], "working_set": "small"}), 1500);
        s.budget.workers = Some(2);
        let r = CpuStress::new(s)
            .with_reference_hook(Box::new(move |cpu, o| {
                if cpu == Some(bad) {
                    o.digest ^= 1;
                }
            }))
            .run(&CancelToken::new(), &NullSink);
        // The one verified error is the reference disagreement, naming the dissenting core; no worker is blamed.
        assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{:?} {:?}", r.verdict, r.mismatches);
        let m = &r.mismatches[0];
        assert!(m.location.starts_with("reference computation"), "{}", m.location);
        assert!(m.detail.contains(&format!("The dissenting core is cpu {bad}")), "{}", m.detail);
    }

    #[test]
    fn a_reference_that_most_workers_disagree_with_is_called_suspect() {
        let cpus = crate::common::allowed_cpus();
        if cpus.len() < 2 {
            return;
        }
        let mut s = small_stress(json!({"kernels": ["sha256"], "working_set": "small"}), 1500);
        s.budget.workers = Some(2);
        // Every reference core computes the same wrong digest (a fault shared by all of them).
        let r =
            CpuStress::new(s).with_reference_hook(Box::new(|_, o| o.digest ^= 1)).run(&CancelToken::new(), &NullSink);
        assert!(matches!(r.verdict, Verdict::VerifiedErrors { .. }), "{:?}", r.verdict);
        assert!(
            r.notes.iter().any(|n| n.contains("workers disagree with the reference") && n.contains("suspect")),
            "{:?}",
            r.notes
        );
    }

    #[test]
    fn stress_bitflip_injection_in_every_kernel() {
        for k in KernelKind::ALL {
            let mut s = small_stress(
                json!({"kernels": [k], "working_set": "small", "inject_fault": {"after_ops": 0, "kind": "BitFlip"}}),
                2000,
            );
            s.budget.workers = Some(1);
            s.stop.on_first_error = true;
            let r = CpuStress::new(s).with_fault_gate(gate()).run(&CancelToken::new(), &NullSink);
            assert!(matches!(r.verdict, Verdict::VerifiedErrors { count: 1 }), "{k:?}: {:?}", r.verdict);
        }
    }

    #[test]
    fn stress_cancellation_latency_under_100ms() {
        let s = small_stress(json!({"working_set": "blend"}), 60_000);
        let mut s2 = s;
        s2.duration_limit = None;
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            let t = Instant::now();
            c2.cancel();
            t
        });
        let r = CpuStress::new(s2).run(&cancel, &NullSink);
        let cancelled_at = handle.join().unwrap();
        let latency = cancelled_at.elapsed();
        assert!(latency < Duration::from_millis(100), "stop took {latency:?}");
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
    }

    #[test]
    fn stress_burst_and_per_core_modes() {
        let s = small_stress(json!({"mode": {"burst": {"load_ms": 80, "idle_ms": 80}}, "working_set": "small"}), 500);
        let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.mismatches);
        let s =
            small_stress(json!({"mode": {"per_core": {"dwell_ms": 100}}, "threads": 2, "working_set": "small"}), 500);
        let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.mismatches);
        assert!(r.notes.iter().any(|n| n.contains("pinned") || n.contains("pinning")), "{:?}", r.notes);
        let s = small_stress(json!({"mode": {"burst": {"load_ms": 0, "idle_ms": 80}}}), 100);
        assert!(matches!(CpuStress::new(s).run(&CancelToken::new(), &NullSink).verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn stress_max_duration_is_an_interruption_not_a_completion() {
        let mut s = small_stress(json!({"working_set": "small"}), 60_000);
        s.duration_limit = None;
        s.stop.max_duration = Some(Duration::from_millis(250));
        let r = CpuStress::new(s).run(&CancelToken::new(), &NullSink);
        assert!(
            matches!(r.verdict, Verdict::Interrupted { ref reason } if reason.contains("max_duration")),
            "{:?}",
            r.verdict
        );
    }

    #[test]
    fn invalid_parameters_fail_cleanly() {
        let s = spec(TestKind::CpuStress, json!({"working_set": "huge"}), None);
        assert!(matches!(CpuStress::new(s).run(&CancelToken::new(), &NullSink).verdict, Verdict::Failed { .. }));
        let s = spec(TestKind::CpuStress, json!({"kernels": []}), None);
        assert!(matches!(CpuStress::new(s).run(&CancelToken::new(), &NullSink).verdict, Verdict::Failed { .. }));
    }
}
