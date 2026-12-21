REPORT: hypsicare-engines review fixes. All 15 findings are fixed and all 9 spec gaps are closed. Nothing was rejected or deferred.

Final state: `cargo fmt -p hypsicare-engines --check` is clean. `cargo clippy -p hypsicare-engines --all-targets -- -D warnings` is clean. `cargo test -p hypsicare-engines` was run twice, green both times, with these counts:
- lib: 146 passed, 1 ignored (the real block-device test, now gated)
- tests/direct_io.rs: 3 passed (new)
- tests/source_guard.rs: 4 passed
- tests/hardware.rs: 5 ignored (HYPSICARE_HW_TESTS=1)

I wrote each regression test alongside its fix and did not run it against the old code first. I did spot-check three mutations afterwards:
- Removing intrinsic reporting from stress: the intrinsic test fails.
- Emitting Finished before publishing the result: the runner test fails.
- Removing the stop poll from the modulo complement loop: the first, timing-based test still passed. I replaced it with a deterministic one (`modulo_phases_poll_the_stop_condition_per_chunk`: pre-cancelled token, nothing may be written) and did not re-run that mutation.

Smoke example on the real machine: all engines behave as expected, and `/dev/sdb` is refused with permission denied and no escalation.

Process note: several of my early cargo builds ran without CARGO_TARGET_DIR and used the shared `target/debug`. Everything from the fmt/clippy/test runs onward used the isolated dir.

## Per finding

1. **blocker, duration_limit turns unfinished work into a pass: fixed.**
   - `RunCtx` no longer treats the planned duration as a completion. `complete()` and `planned_done` are removed.
   - Reaching the duration sets `duration_reached` and stops with reason "planned duration reached before the work finished". `finish(natural_end)` is now the engine's own statement that it completed.
   - Bench, verify, io and write complete only when the work is done. RAM with explicit passes completes only when every worker finished them.
   - Time-bounded RAM completes only if the duration was reached and every region finished at least one full pass. Tracked per worker, not summed.
   - CpuStress completes only if the duration was reached and every worker made at least one verified comparison. Starved workers or cores are named in a note.
   - The QuickCheck RAM member now uses `walking_steps = 8` (it was 64) so a full pass fits in 5 minutes. A pass that cannot finish is reported as Interrupted.
   - Tests: `planned_duration_is_not_a_completion` (common), `planned_duration_before_a_full_pass_is_interrupted_not_a_pass` and `time_bounded_run_needs_every_region_to_finish_a_pass` (RAM), `planned_duration_is_not_a_completion_for_fixed_work_or_for_work_never_done` (CPU), `planned_duration_never_turns_unfinished_storage_work_into_a_pass` (verify, io and write).

2. **bench trusts its first pass: fixed.**
   - Without a built-in or explicit expected checksum, the reference is computed before the timed passes. It is single-threaded and cancellable, with no injection. It is run twice and a third time by majority. If no two runs agree, one mismatch is reported and the passes are not run.
   - Intrinsic failures in the reference run are reported.
   - Mismatch location now reads "pass N" or "pass N (warm-up)".
   - Tests: `benchmark_injected_fault_is_detected_with_location_values_and_ttfe` runs warmup false and true. It asserts that expected equals `reference_checksum(6)`, actual differs, the location is right, ttfe is set, and exactly 1 error is counted. `benchmark_reference_is_independent_of_the_timed_passes`.

3. **stress references self-computed per worker, intrinsic checks untested: fixed.**
   - References for every distinct (kernel, class) are computed once before any worker starts, on the supervising thread, on the scalar path (`Kernel::run_scalar`, no AVX2/FMA dispatch).
   - Every worker is compared against that one reference.
   - Intrinsic failures with an intact digest now report the kernel's own expected and actual values.
   - A test-only hook (`Kernel::corrupt_internals`) damages state after the digest is taken, so only the intrinsic check can see it.
   - Tests: `stress_intrinsic_known_answer_failures_reach_the_verdict` (Lucas-Lehmer, NTT, FFT; asserts the "intrinsic check failed" detail and kernel name), `benchmark_intrinsic_known_answer_failure_reaches_the_verdict`, `scalar_reference_path_matches_the_fast_path_for_every_kernel`.

4. **a transient glitch during the reference becomes persistent mismatches: fixed.**
   - `decide_reference` takes two runs and a third on disagreement. Neither of two disagreeing digests is adopted without a matching third.
   - A slot with no majority is reported once and dropped.
   - Test: `reference_decision_never_adopts_a_digest_without_a_matching_run`.
   - A glitch during the reference is still reported as one verified error, because two identical runs disagreed.

5. **verify: one read error corrupts the double-read comparison: fixed.**
   - Reads are now judged per block. Only blocks both reads returned are compared. Each unreadable block is counted once at its real length.
   - Covered is the compared bytes. Inaccessible is only the unreadable bytes. The untested remainder is in the note.
   - The third read uses a 4096-byte aligned buffer, and its failure is written into the detail.
   - Both reads ending at the same short offset now give Interrupted ("target shrank") instead of a pass.
   - New hook: `StorageVerify::with_read_error_hook`.
   - Tests: `verify_one_read_error_in_the_middle_is_reported_once_and_neighbours_still_compared`, `verify_same_block_failing_in_both_reads_is_one_unreadable_block_and_not_a_shrunk_target` (covers the partial tail and a transient second-read error), `verify_a_target_that_shrinks_is_interrupted_not_a_pass`.

6. **runner withholds the result while the event queue is full: fixed.**
   - The result is stored and waiters notified before the back-pressured `Finished` event. The combined thread does the same.
   - `Started` events are sent with `try_send`, falling back to a short-lived helper thread, so `start()` and `start_combined()` never block the caller.
   - A chatty engine blocked by back-pressure is still blocked by design (rule 5). `stop()` releases it and the result is published.
   - `Finished` is still sent with the runner's root token, so it is delivered or dropped only at runner shutdown.
   - Tests: `a_finished_result_does_not_wait_for_the_event_queue_to_drain`, `starting_runs_never_blocks_the_caller_even_when_the_event_queue_is_full`.

7. **FIFO blocks the open, character devices opened before refusal: fixed.**
   - `ReadOnlyTarget::open` now calls `stat` first and refuses anything that is not a regular file or block device.
   - It then opens with `O_NONBLOCK|O_NOCTTY` and re-checks dev/ino/type with `fstat`.
   - `source_guard` now asserts stat-before-open and NONBLOCK.
   - Tests: `fifos_and_devices_are_refused_by_type_before_any_open`, `verify_refuses_a_fifo_without_blocking_and_cancellation_is_not_needed`. Both run in a thread with a timeout so a regression fails fast.

8. **ResourceBudget overridden by parameters: fixed.**
   - New helpers: `worker_plan` and `stress_worker_plan` in `common`. Workers become min(param, budget), with a note when reduced.
   - Per-core mode is capped too.
   - `plan_memory` caps the size at the budget and adds a note.
   - CpuStress reduces its worker count instead of exceeding the memory cap. The forced `.max(1<<20)` per worker is gone.
   - `presets::estimate_resources` uses the same helpers.
   - Tests: `worker_count_scales` (flipped), `budget_is_an_upper_bound_for_workers_and_memory`, `memory_budget_is_an_upper_bound`, `worker_parameter_cannot_exceed_the_budget`.

9. **modulo_stride ignores cancel: fixed.**
   - The pattern is split into `stride_write` and `complement_fill`, both polling per chunk.
   - I also fixed the `since_check == CHUNK_WORDS` counter, which was never reset (the stride loop checked only once).
   - Tests: the deterministic `modulo_phases_poll_the_stop_condition_per_chunk`, plus a timing test (48 MiB, under 100 ms). Cancel-latency asserts for CPU, RAM and the runner are now under 100 ms (the runner's stop-through-the-runner test was 150).

10. **write throughput measures the page cache: fixed.**
    - `storage_write_throughput` is now written / (write time + fsync time).
    - The old figure is kept as `storage_write_cached_throughput`.
    - Test: `write_throughput_includes_fsync_and_coverage_is_what_was_read_back`.

11. **coverage reports allocated bytes: fixed.**
    - RAM covered is the bytes of regions that completed at least one full pattern sweep. The note says so plainly: "no memory was covered", or "no region finished a pass of all patterns".
    - Write covered is the bytes read back and compared.
    - Tests: `interrupted_before_any_sweep_covers_nothing_and_says_so`, the cancelled-before-read-back case in the write test, and a rewritten `ram_test_cancels_within_100ms_and_coverage_counts_only_swept_regions`.

12. **third read unaligned: fixed.** See finding 5. Covered by the new `direct_io` integration test.

13. **io labels untested bytes "inaccessible": fixed.**
    - `requested` is now the planned sample (sequential plus random).
    - Random reads count as covered.
    - `inaccessible` counts only failed reads. The note explains the sample.
    - Test: `io_coverage_describes_the_sample_not_the_device`. There is no read-error test for io (the engine has no EIO hook), so the accounting for failed reads is untested.

14. **global max_errors undercounts, aggregate hides failures: fixed.**
    - `RunnerSink` folds the engine's own count from `TestProgress.errors` and from the final `VerifiedErrors{count}` into the global budget.
    - `aggregate` copies Failed, Interrupted and Unsupported reasons into notes for every verdict.
    - A partially unsupported combined run is now `Unsupported{"N of M member tests could not run (...)"}`, not a pass.
    - Tests: `global_error_budget_counts_errors_past_the_itemisation_cap`, `combined_aggregation_keeps_every_members_problem_visible`.
    - Residual limit: the global budget past the cap is only as fresh as the engine's progress interval, because `TestSink` has no per-error counter (see core request below).

15. **burst period overflow: fixed.**
    - Burst phases and the per-core dwell are validated (nonzero, at most 24 h). The sum cannot overflow, so the modulo-by-zero panic is gone and the run ends Failed with a clean reason.
    - Test: `burst_period_overflow_is_a_clean_failure_not_a_panic`.

16. **no deny_unknown_fields: fixed.**
    - Added to all params structs, including `WorkingSetBytes` and `StressMode`. `parse_params` strips `inject_fault` before the strict parse, so no public field was added.
    - Tests: `unknown_parameter_keys_are_rejected_but_inject_fault_passes`, plus `misspelt_*_parameters_are_rejected` for RAM, CPU and storage.
    - Presets' own estimate helper falls back to the default estimate on a bad parameter set (it did already; the test run then ends Failed).

17. **source guard bypassable: fixed.**
    - Stripping is now per `#[cfg(test)]` item (brace- and semicolon-matched), not a cut at the first one.
    - Added needles: `openat`, `io::write`, `custom_flags`, `File::options`, `mknod`, `OpenOptionsExt`.
    - Self-test: `production_stripping_removes_only_test_items`.

18. **routine test opens real /dev; the write "hardware" test used tmpfs: fixed.**
    - The device test is `#[ignore]` plus an env gate.
    - `hw_storage_write_512mib_in_temp_dir` takes its directory from `HYPSICARE_HW_DISK_DIR` (default `CARGO_TARGET_TMPDIR`) and refuses tmpfs and ramfs by statfs magic.

## Spec gaps
- Scalar FP reference computed once: closed by finding 3, with the scalar path run once on the supervising thread. Every worker compares against it, which also gives the cross-worker check.
- Budget as a cap: closed by finding 8.
- Bench location and ttfe test: closed by finding 2.
- Intrinsic known-answer test: closed by finding 3.
- Cancel latency: closed by finding 9 (all latency asserts are under 100 ms).
- Coverage when interrupted: closed by finding 11.
- O_DIRECT path on a real filesystem: new `tests/direct_io.rs`. It uses `CARGO_TARGET_TMPDIR`, which is on the repo's disk, with an unaligned 3 MiB + 1234 byte file. It covers verify (clean, and corruption inside the tail block exercising the third read), io, and the write-test read-back. It asserts `O_DIRECT` is actually used on btrfs, ext4 and xfs.
- Duration-limited presets: closed by finding 1.
- EIO in verify: closed by finding 5.

## API changes
- `plan_memory`: same signature. The explicit size is now min(param, budget).
- `MemoryPlan` gains `pub requested: u64`. Anyone building the struct literally needs to add it.
- Worker counts: `params.threads` can no longer raise a count above `budget.workers`. The per-core mode count is also capped.
- `Coverage` semantics:
  - RAM and write covered_bytes now mean verified bytes.
  - Verify and write inaccessible_bytes is only unreadable bytes.
  - Io requested_bytes is the planned sample.
- Verdicts: planned duration reached on fixed work, or before any verified work, is now `Interrupted` (it used to be `CompletedNoErrors`). A combined run with some unsupported members is now `Unsupported`.
- Param structs reject unknown keys.
- New score `storage_write_cached_throughput`. `storage_write_throughput` now includes fsync.
- New public items: `StorageVerify::with_read_error_hook` (`ReadErrorHook`), `Kernel::run_scalar`.
- New `pub(crate)` items: `common::worker_plan`, `stress_worker_plan`, `RunCtx::should_stop_setup`, `start_planned_clock`, `duration_reached`.
- Planned clock: the stress reference phase is set-up work and does not count against the planned duration, but `max_duration` and ttfe do count it.
- Other behaviour changes: QuickCheck RAM uses 8 walking steps. A verify target that shrinks mid-run is Interrupted with a note. The stress mismatch "iter" numbering shifts, so the old iter 5 is now iter 4.

## Current public API overview
- `hypsicare_engines::{FaultGate, MISMATCH_CAP, BuildError, SUPPORTED_KINDS, build_test, CustomOptions, HostFacts, Preset, PresetOptions, ResourceEstimate, estimate_all, estimate_resources, preset_specs, CombinedHandle, CombinedResult, MetricProbe, RecordSink, RunHandle, RunnerConfig, RunnerEvent, RunnerEvents, StartError, TestRunner}`
- `common`: `FaultGate` (harness flag or HYPSICARE_ALLOW_FAULT_INJECTION gate), `panic_message`, `allowed_cpus`, `allowed_cpu_count`, `pin_current_thread`, `current_cpu`.
- `cpu::CpuBench` and `CpuBenchParams` (mode, threads, chunks, repeats, warmup, pin, expected_checksum). `bench::reference_checksum`, `DEFAULT_CHUNKS` and `EXPECTED_CHECKSUM_DEFAULT`.
- `cpu::CpuStress` and `CpuStressParams` (kernels, working_set, ws_bytes, mode, threads, pin, dwell_ms, progress_interval_ms). `StressMode` is Sustained, Burst{load_ms, idle_ms} or PerCore{dwell_ms}. `WorkingSet` is Small, Medium, Large or Blend.
- `cpu::kernels`: `Kernel` (`new`, `run`, `run_scalar`), `KernelKind`, `KernelOutput`, plus the Mersenne, NTT and matmul primitives.
- `ram::RamTest` and `RamParams`. `ram::plan_memory` and `MemoryPlan{requested, bytes, notes}`. `PatternKind`, `Region`, `pagemap_frame`, `physical_address`. Constants `OFFLINE_TESTING_GUIDANCE` and `INACCESSIBLE_EXPLANATION`.
- `storage::StorageVerify` (hooks: between-reads and read-error), `StorageIo`, `StorageWriteTest` (hooks: after-write, free-space override, simulated ENOSPC). Their param structs. `storage::target::{ReadOnlyTarget, AlignedBuf, OpenError, percentile}`. `storage::write::{free_space, DEFAULT_CAP_BYTES}`.
- `runner::TestRunner`: `new(cfg)` returns `(runner, RunnerEvents)`. Methods: `start_spec`, `start`, `start_combined`, `stop`, `stop_all`, `wait_idle`, `shutdown`, `active_runs`. `RunHandle`: `stop`, `wait`, `wait_timeout`, `try_result`, `is_finished`. `RunnerConfig`: progress and event capacities, record sink, temperature probe, global_stop, max_total_workers, harness flag, host facts.
- `presets`: `preset_specs(Preset, &PresetOptions)` and `estimate_resources(&TestSpec, &HostFacts)`.
- `factory::build_test(spec, gate)`.

## Remaining known limitations
- A chatty engine blocks on a full event queue until the consumer drains or the run is stopped (rule 5 back-pressure). Only the result publication was decoupled.
- Per-core mode with a worker count below the core count cycles only the first N allowed cores (noted in the result).
- FFT digests depend on libm `sin`/`cos` and are comparable only on the same machine.
- Two identical reads in the verify test prove consistency, not correctness. The result already says so.
- In the QuickCheck preset on very large RAM, a full pass may still not fit in 5 minutes. That is now reported as Interrupted, not as a pass.
- Reading a block device needs privileges. It is surfaced as Unsupported and never escalated.

## Requests for hypsicare-core changes
1. Add a per-error counter hook to `TestSink`, for example `fn errors_total(&self, n: u64)`, so the runner can enforce a global `max_errors` immediately instead of at the next progress update.
2. Optional: a "partially unsupported" or "completed with gaps" verdict for combined runs, instead of `Unsupported`.

Files are all under <repo>/crates/hypsicare-engines/. New file: tests/direct_io.rs. Heavily changed: src/common.rs, src/cpu/{stress,bench,kernels,mod}.rs, src/ram/{mod,patterns}.rs, src/storage/{verify,target,io,write,mod}.rs, src/runner.rs, src/presets.rs, tests/{source_guard,hardware}.rs.