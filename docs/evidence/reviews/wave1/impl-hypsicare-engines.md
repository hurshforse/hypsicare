STATE ON RESUME: the WIP checkpoint was already complete and sound. It compiled, and all 113 lib tests plus 3 source-guard tests passed. I made no source edits; I only audited and verified. The one hiccup was a corrupted incremental-cache dep-graph in my own target dir, which `cargo clean -p hypsicare-engines` fixed. Nothing was committed. Only files under crates/hypsicare-engines/ are touched, and none were modified.

FINAL CHECKS (CARGO_TARGET_DIR=target/agents/hypsicare-engines):
- `cargo fmt -p hypsicare-engines --check`: clean.
- `cargo clippy -p hypsicare-engines --all-targets -- -D warnings`: clean, no warnings after the clean rebuild.
- `cargo test -p hypsicare-engines`, run twice, both green:
  - 113 unit tests passed (about 8 s).
  - 3 passed in tests/source_guard.rs.
  - 5 ignored in tests/hardware.rs, gated by HYPSICARE_HW_TESTS=1 as the brief requires.
- Release smoke example (`examples/smoke.rs`) against real files and the real /dev/sdb:
  - Storage verify, IO and temp-file write all returned CompletedNoErrors with exact coverage.
  - /dev/sdb gave `Unsupported{"cannot open ... read-only: permission denied ... never escalates"}`.
- The guard test in tests/source_guard.rs scans the production source for write/RDWR/CREATE/TRUNC/APPEND needles.
- No todo!/unimplemented!/TODO markers.

PUBLIC API (crate root re-exports):
- `build_test(spec, FaultGate) -> Result<Box<dyn DiagnosticTest>, BuildError>`: builds the engine for a TestSpec. `SUPPORTED_KINDS` lists CpuBench, CpuStress, Ram, StorageRead, StorageIo, StorageWrite. Other kinds return `BuildError::UnsupportedKind`.
- `FaultGate`: gate for fault injection. It opens with env HYPSICARE_ALLOW_FAULT_INJECTION=1 or `FaultGate::harness(true)`. Params key `inject_fault` is refused when the gate is closed. Results from injected runs carry the note "FAULT INJECTION ACTIVE". `MISMATCH_CAP` caps stored mismatches.
- `cpu::CpuBench`:
  - Fixed-work single-core and multi-core benchmarks with deterministic checksums, independent of thread count. The default checksum is pinned by a test.
  - Score is work/time.
- `cpu::CpuStress`:
  - Kernels (`cpu::kernels::KernelKind`): Mersenne Lucas-Lehmer and modular squaring, Goldilocks NTT multiply and round-trip, FMA matmul, FP FFT round-trip, SHA-256, CRC32 and CRC32C, and an integer mix.
  - Working sets: small, medium, large and blend.
  - Modes: sustained, burst, and per-core cycling.
  - Pinning via sched_setaffinity (`common::pin_current_thread`, `allowed_cpus`).
  - A mismatch becomes a TestMismatch carrying worker, core, kernel, iteration and expected/actual digest.
- `ram::RamTest` (`RamParams`, `plan_memory`, `MemoryPlan`, `OFFLINE_TESTING_GUIDANCE`):
  - Anonymous mmap with optional mlock, and a safety margin from MemAvailable unless explicitly overridden.
  - Patterns: solid 0/1, checkerboard, walking ones and zeros, address-in-address, inverse address, seeded random with regeneration, block moves, modulo-N stride, bit fade.
  - Repeated passes, multi-threaded by region.
  - Coverage reports requested, covered, and inaccessible = MemTotal - covered with a note.
  - On mismatch: virtual address, best-effort physical frame from pagemap (PermissionDenied normally), expected/actual, flipped-bit mask.
- `storage::StorageVerify`: read-only double-read verification of a file or device. O_RDONLY is enforced. A hook lets tests corrupt data between the reads.
- `storage::StorageIo`: sequential and random read throughput, IOPS and latency percentiles (p50, p95, p99, p99.9, max). Uses O_DIRECT with a noted fallback.
- `storage::StorageWriteTest`: bounded temp-file write, fsync, read-back verify and delete. Capped by ResourceBudget.disk_bytes and a free-space reserve. Refuses low space. RAII cleanup on cancel and panic.
- `TestRunner::new(RunnerConfig) -> (TestRunner, RunnerEvents)`:
  - Entry points: `start_spec`, `start`, `start_combined` (returns a `CombinedHandle`), `stop`, `stop_all`, `active_runs`, `wait_idle`, `shutdown`.
  - `RunHandle` offers `id`, `stop`, `wait`, `try_result` and `wait_timeout`.
  - `RunnerEvents` offers `try_recv`, `recv_timeout` and `drain`, plus `dropped_progress()` and `lagged_sends()` counters.
  - The progress queue is bounded and drops the oldest progress; mismatches and results are never dropped.
  - A worker panic ends that run as Failed while the others continue.
  - The `RecordSink` callback receives `Record` values (TestStarted, TestProgress, TestMismatch, TestFinished).
  - `MetricProbe` is a temperature-limit closure.
- `presets`: `Preset` (quick 5 min, sustained 1 h, alternating load/idle, custom), `preset_specs`, `PresetOptions`, `CustomOptions`, `HostFacts::probe(&SysRoot)`, `estimate_resources` and `estimate_all`. A `ResourceEstimate` gives threads, RAM and disk writes.
- Helper modules: `rng` (PCG, xorshift, splitmix), `hash` (SHA-256 and CRC), `common`.

GAPS / PARTIAL (honest list):
- Heavy full-size variants live only in tests/hardware.rs (5 tests), ignored and gated by HYPSICARE_HW_TESTS=1. I did not run them.
- Physical-address lookup is best-effort. It needs root or CAP_SYS_ADMIN, so it normally gives PermissionDenied.
- The FMA matmul kernel uses an AVX2/FMA path only when runtime-detected. I did not verify its speed against a hand-tuned stress tool.
- mlock is best-effort: when it is refused, a note says pages may be swapped.
- Block-device reads need privileges. They are surfaced as Unsupported or PermissionDenied and never escalated, so a real device read was not exercised here.
- The GUI-side integration and the recorder wiring of `RecordSink` are not in this crate.

REQUESTS FOR hypsicare-core CHANGES: none.

DEPENDENCIES (own Cargo.toml):
- Workspace entries: hypsicare-core, serde, serde_json, thiserror, tracing, parking_lot, crossbeam-channel, crc32c, rustix (features mm, thread, fs, process, param), plus dev-dependencies tempfile and proptest.
- Pinned in this crate's Cargo.toml: dev-dependency num-bigint 0.4.6 (MIT OR Apache-2.0), used as an independent reference in the Lucas-Lehmer known-answer tests.
- All are MIT or Apache-2.0 (crc32c is Apache-2.0/MIT), so GPL-3 compatible.

PATHS: <repo>/crates/hypsicare-engines (src/{cpu,ram,storage,runner.rs,presets.rs,factory.rs,common.rs,hash.rs,rng.rs}, tests/{source_guard,hardware}.rs, examples/smoke.rs).