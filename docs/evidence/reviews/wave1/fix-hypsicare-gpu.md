REPORT: hypsicare-gpu review fixes. All work is inside crates/hypsicare-gpu/.

FINAL STATUS
- `cargo fmt -p hypsicare-gpu --check` is clean.
- `cargo clippy -p hypsicare-gpu --all-targets -- -D warnings` is clean.
- `cargo test -p hypsicare-gpu` was run twice with LP_NUM_THREADS=2. Both runs were green, 89 tests in total each run:
  - lib 58
  - tests/bench.rs 10
  - tests/device_faults.rs 4
  - tests/moose_geometry.rs 8
  - tests/moose_render.rs 9
  - doc tests 0
- Not done: I did not run the optional hardware (NVIDIA) smoke render. I did not run Extreme density or the Monarch preset (see the spec-gap list below).

FINDINGS

1. VRAM reports CompletedNoErrors with full coverage after an early stop or with an empty pattern list: FIXED.
   - Verified bytes are now tracked per chunk. The pattern, copy, texture and round-trip phases each mark what they verified.
   - `covered_bytes` is the sum of verified bytes. The coverage note says "only X bytes were verified" when that is less than the allocation.
   - A stop condition is latched in `Run::stopped`. It now also skips the later phases, which the old code did not do.
   - A run that stops before every allocated byte is verified, with no mismatches, ends `Interrupted` with a reason that gives the verified/allocated bytes. A note is added as well.
   - An empty `patterns` list is rejected by the new `VramParams::validate()`, which also rejects `budget_bytes == 0`. The run ends Failed.
   - If an injector is configured and never fires, a run that would otherwise be CompletedNoErrors becomes `Failed` ("fault injection was requested but never fired").
   - I also added injection in the copy phase, so the copy path is testable.
   - Tests: `early_stop_is_not_a_pass_and_coverage_counts_verified_bytes`, `empty_pattern_list_is_rejected`, `injection_that_never_fires_is_a_failure`.

2. Malformed VRAM/compute params fall back to defaults: FIXED.
   - Both engines now fail with `invalid VRAM parameters: ...` and `invalid GPU compute parameters: ...`, as MooseBench does.
   - Tests: `malformed_params_fail_instead_of_defaulting_to_a_big_auto_budget` and compute `malformed_params_fail_instead_of_defaulting`.

3. Device loss or GPU error during the integrity pass still gives CompletedNoErrors: FIXED.
   - `GpuError::DeviceLost` from the integrity pass now maps to Failed.
   - A fresh fault snapshot is taken after the pass. Device loss gives Failed; new uncaptured errors give Failed.
   - Test: `device_loss_during_the_integrity_pass_fails_the_run`. A private FaultIndicators set is used so the shared device is not poisoned. The sink flags the loss when the "integrity pass" phase starts. Before the fix the verdict stayed CompletedNoErrors.

4. Compute CPU reference is unbounded and not cancellable: FIXED.
   - New `cpu_hash_while`, `cpu_modmul_while` and `cpu_matmul_while` poll a closure, about every 64K steps or once per matrix row. The old `cpu_*` functions delegate to them.
   - Expected buffers are built lazily, per job, with cancel polling. Burst jobs are dropped after use. Sustained jobs are kept.
   - Parameters are clamped, with a note each time:
     - `elements` 64..2^24
     - `rounds` 1..4096
     - `matrix_n` 2..1024
     - `burst_salts` 1..16
     - `elements * rounds` at most 2^28
   - The meshing path is now cancellable. `surface_nets_cancellable` polls per 8-voxel block row and per cell layer. There are also `build_moose_meshes_cancellable` and `MooseAssets::build_cancellable`, and MooseBench uses them.
   - Coat roots are generated in 64 Ki slices with a cancel poll between slices.
   - Tests:
     - `reference_generation_is_cancellable_and_params_are_clamped`: pre-cancelled with matrix_n=100000, returns in under 500 ms.
     - `cancel_during_a_huge_cpu_reference_returns_promptly`: matrix_n=1024, cancelled after 150 ms, returns in under 2 s.

5. Sustained compute never poisons its output buffer: FIXED.
   - Each dispatch now begins with `clear_buffer` over the job's output words.
   - New test hook `ComputeParams::simulate_dropped_dispatch_after`, which skips the dispatch from execution N on.
   - Test: `dropped_writes_on_a_later_sustained_iteration_are_detected`. Without the clear, the stale buffer would pass.

6. Huge `idle_seconds` panics: FIXED.
   - `BenchConfig::validate()` requires `load_seconds` and `idle_seconds` to be finite and in (0, 86400]. The run ends Failed otherwise.
   - The idle slice also uses `Duration::try_from_secs_f64`.
   - Test: `absurd_or_zero_parameters_fail_cleanly_instead_of_panicking_or_passing_vacuously`. It covers 1e20 (Failed) and 86400 (runs to the duration limit).

7. Copy-phase mismatches name the source chunk; "moving inversions" overstated; touched = 5: FIXED.
   - `record()` takes a destination chunk. The location text is now "GPU copy c->d: destination chunk d byte offset ... (source chunk c)".
   - The pattern is documented and displayed as a parallel inversion test. The display name is "parallel-inversions". The enum variant and serde name `moving_inversions` are unchanged. SHADERS.md and the shader comments are updated.
   - `touched` is now 6.
   - Test: `copy_phase_mismatch_names_the_destination_chunk`.

8. Zero-sized target not refused; the integrity pass is vacuous: FIXED.
   - `MooseRenderer::new` rejects width, height or shadow size of 0, and MSAA outside {1, 2, 4, 8}, with `GpuError::Unsupported`.
   - `BenchConfig::validate()` rejects zero sizes in both the main and the integrity settings.
   - Tests: the `moose_render.rs` refusal test now covers 0 width, 0 height, 0 shadow size, MSAA 0 and MSAA 3. The bench test covers a zero-width integrity pass and a zero-height main frame.

9. p99 equals the worst frame for n <= 100; stress drain frames are untimed: FIXED.
   - p99 is now a nearest-rank percentile on ascending order. For 99 frames at 10 ms plus one at 100 ms it gives 10 ms.
   - The "99th percentile frame time" score is only emitted for 100 or more frames. For fewer frames the percentile equals the maximum, and that is documented.
   - Frames drained when entering idle are now timed.
   - Tests: `frame_stats_known_answers` is updated. The stress test now asserts that "Frames rendered" equals `last_frame_times().len()`.

10. Routine tests exceed the 2-worker budget: PARTLY DEFERRED.
   - The crate has `#![forbid(unsafe_code)]`, so it cannot call `std::env::set_var` itself, and lavapipe reads LP_NUM_THREADS from the process environment. `testutil` still prints a loud warning when it is unset or above 2.
   - Measured with LP_NUM_THREADS=2, in debug:
     - bench tests: about 7-12 s per test when run alone, 30 s for the 10-test file. About 7 s of that is the one-time meshing of the shared assets per test binary. The per-test marginal cost is about 2-3 s, most of it lavapipe pipeline compilation for each renderer.
     - render tests: 17 s for 9 tests.
     - geometry tests: 10 s for 8 tests.
   - I did not reduce this further.
   - Needs a coordinator action: add `[env] LP_NUM_THREADS = "2"` to the workspace `.cargo/config.toml`.

SPEC GAPS

1. VRAM coverage: DONE (see finding 1).

2. Stress mode does not record sensors itself: DONE.
   - New module `telemetry`, with `SysfsGpuTelemetry` and `NvidiaSmiTelemetry`.
     - `SysfsGpuTelemetry` is built on `SysRoot` and reads sysfs (AMD, Intel, nouveau). It is matched by PCI bus id, or by vendor and device id.
     - `NvidiaSmiTelemetry` is built on `CommandRunner` and is throttled to one query per second.
   - `autodetect(info, root, runner)` picks a source. `MooseBench::enable_default_telemetry()` uses it.
   - A sensor the driver does not expose is omitted, never reported as 0.
   - The bench log is aggregated into avg and max Scores per metric ("GPU utilisation (avg)", "GPU temperature (max)", and so on). The raw series is available from `MooseBench::last_telemetry()`.
   - With no source configured, a stress run adds a note saying so.
   - Tests (7 in `telemetry.rs` and 1 in `tests/bench.rs`): fixture trees, scripted `nvidia-smi` output, the throttle, an absent `nvidia-smi`, and a stress run with a fake source.
   - Driver resets are not readable without privileges (kernel log). Only a wgpu device loss is reported, through `faults.device_lost`.

3. Vulkan API version: REJECTED. The assignment says "if exposed". wgpu-types 30.0.2 `AdapterInfo` has no such field. Reading it through `as_hal` needs unsafe, which the crate forbids. The field stays `Reading::Unavailable(Unsupported)` with that reason.

4. Antlers deviate from the concept: FIXED, with a concept inconsistency to flag.
   - The 0.68 scaling is removed. Antlers are built exactly from the §3 primitives (palm 0.32x0.04x0.36 at z=0.80, tines 0.16-0.30, brow palm with 3 tines).
   - Those primitives give about 2.6 m tip to tip. §3's own summary line says "about 1.75 m". The two cannot both hold, because the palm alone is 0.72 m wide per side.
   - I kept the primitives. The meshing box is widened to (0.6,1.7,-1.75)..(2.1,3.0,1.75).
   - The geometry test now asserts a 2.2-2.9 m spread and that the meshing box does not clip.
   - From the front (moose_270) and behind (moose_090) the palmate antlers read clearly. In profile (moose_000 and moose_180) the near palm is seen from below. It therefore looks dark and disc-like with radiating tines, because the concept's palm geometry puts the two palms on top of each other from the side. I did not change that.
   - At 270° the antler tip comes within a few pixels of the top edge of the frame at 960x540.
   - Stills were re-rendered in release on lavapipe (4 angles, about 14 s each, Medium meshes, 600k strands):
     - <repo>/target/moose-stills/moose_000.png
     - <repo>/target/moose-stills/moose_090.png
     - <repo>/target/moose-stills/moose_180.png
     - <repo>/target/moose-stills/moose_270.png
   - I viewed moose_000, moose_090 and moose_270. I did not view moose_180.

5. Bare-skin disc around the eyes: FIXED. `bare_skin` is now the nose patch only. Test: `only_the_nose_is_bare_skin_not_the_eyes`.

6. SHADERS.md location: NOT CHANGED. The file is `crates/hypsicare-gpu/SHADERS.md`, and ARCHITECTURE §1.1 says `docs/SHADERS.md`. I may not edit docs/. Either amend §1.1 or move the file (see requests below). SHADERS.md was updated for the inversion kernel wording.

7. Extreme density and Monarch never run: DEFERRED.
   - Running them would break the safety envelope (about 1 GiB of roots, and up to 3 GiB of host or VRAM).
   - New test `extreme_density_tail_indices_generate_valid_deterministic_roots` generates real Extreme roots at the very last guard and underfur indices of the 16M range. It checks that they are deterministic across thread counts, finite, differ from the head of the range, and that the per-chunk upload is at most 64 MiB.
   - The existing analytic checks stay: Monarch+Extreme budget under 3 GiB, and root bytes of 1.024 GB.
   - The limitation is that no real 16M-strand or Monarch frame has been rendered.

8. 2-thread lavapipe limit and the roughly 2 s guideline: see finding 10.

9. Cancellation every 100 ms during CPU setup: DONE, see finding 4. The longest uncancellable stretch is now 64 Ki roots, one 8-voxel block row, or one matrix row.

API CHANGES (all additive)
- `vram::VramParams::validate()`. A run with empty `patterns` or `budget_bytes == 0` now ends Failed, where it used to run.
- `compute::ComputeParams.simulate_dropped_dispatch_after: Option<u64>` (serde default). Consequence: `ComputeParams` literals need the new field.
- `compute::{cpu_hash_while, cpu_modmul_while, cpu_matmul_while}` and the constants `MAX_ELEMENTS`, `MAX_ROUNDS`, `MAX_MATRIX_N`, `MAX_BURST_SALTS`, `MAX_HASH_WORK`.
- `moose::mesh::{surface_nets_cancellable, build_moose_meshes_cancellable}`. `MooseMeshes` now derives `Default`.
- `MooseAssets::build_cancellable(quality, threads, &CancelToken)`.
- `bench::BenchConfig::validate()`, `bench::MAX_PHASE_SECONDS`, `MooseBench::{enable_default_telemetry, last_telemetry}`.
- New module `telemetry`.
- `VramPattern::MovingInversions` now displays as "parallel-inversions" (the serde name is unchanged). Antler and eye-region geometry changed (see above), which changes mesh and coat hashes.

CURRENT PUBLIC API OVERVIEW
- `device`
  - `GpuAdapterInfo` (name, vendor, device type, backend, driver, driver_info, pci_bus_id, Vulkan version as a Reading that is Unavailable, subgroup sizes, limits, is_software).
  - `enumerate_adapters()`, `headless_instance()`.
  - `AdapterSelect::{Software, Hardware, ByName}`.
  - `create_headless_device(&AdapterSelect) -> GpuContext`.
  - `FaultIndicators` (uncaptured-error and device-lost callbacks, `snapshot()`, `record_error`, `record_device_lost`).
  - `GpuHandle::{from_context, from_device}` (device, queue, faults, adapter, info) and `render_caps()`.
  - `RenderCaps`.
- `error`: `GpuError`.
- `util`: `with_error_scope`, `wait_submission`, `read_buffer`, `map_read`, `bytes_to_words`, `align_up`, `shader_module`.
- `verify`: `Verifier` (GPU-side buffer compare with mismatch samples) and `dispatch_2d`.
- `vram`
  - `VramTest::new(gpu, spec, harness_flag)`, `default_spec(budget)`, implements `DiagnosticTest` (TestKind::Vram).
  - `VramParams`, `VramPattern`.
- `compute`
  - `GpuComputeTest::new`, `default_spec(mode)`, implements `DiagnosticTest` (TestKind::GpuCompute).
  - `ComputeParams`, `ComputeMode`, `ComputeWorkload`.
  - CPU references `mix32`, `cpu_hash`, `cpu_modmul`, `cpu_matmul`, plus the `*_while` variants.
- `bench`
  - `MooseBench::new(gpu, spec, harness)` implements `DiagnosticTest` (GpuMooseBench, or GpuStress when `config.stress` is set).
  - Spec builders: `preset_spec`, `stress_spec`, `spec_for`.
  - Setters: `set_assets`, `set_telemetry`, `enable_default_telemetry`, `set_progress_interval`.
  - Accessors: `preview()`, `config()`, `last_frame_times()`, `last_renderer_info()`, `last_integrity()`, `last_telemetry()`.
  - `BenchConfig` (`preset`, `tiny_test`, `validate`), `StressConfig`, `LoadTransitions`, `FrameStats`.
  - `GpuTelemetry` trait. `PreviewHandle` (texture, view, generation, size), no readback needed.
  - `IntegrityReport` (note, to_finding, giving a Suspected finding). `run_integrity_pass`, `integrity_settings`.
- `telemetry`: `SysfsGpuTelemetry`, `NvidiaSmiTelemetry`, `autodetect`, `parse_nvidia_smi`, `nvidia_bus_id`, `Readings`.
- `moose`
  - `sdf::MooseModel` (SDF anatomy).
  - `mesh` (deterministic surface-nets meshing, cancellable variants, `MeshQuality`, `MooseMeshes`).
  - `coat::{CoatGenerator, CoatSpec, DensityPreset, Root}` (PCG32 strands).
  - `settings::{QualitySettings, BenchPreset, SimMode, ReflectionMode, ShadowSettings, LightingQuality, memory_budget}`.
  - `render::{MooseAssets, MooseRenderer, RendererOptions, RendererInfo, RgbaFrame}`. Renderer methods: `render_frame` and `render_frame_blocking`, `read_output`, `output_texture`, `simulate`, `save_png`.
- `testutil`: `software_gpu()` (serialised shared lavapipe context; panics loudly when none unless HYPSICARE_ALLOW_NO_GPU_TESTS=1) and `shared_assets()`.
- Examples: `render_still` and `bench_run`.

REMAINING KNOWN LIMITATIONS
- Vulkan API version unavailable (wgpu limitation).
- The LP_NUM_THREADS limit is not enforced inside the crate. Debug test runs take roughly 30 s per bench-test file.
- No real Extreme or Monarch frame has been rendered. I did not run the hardware smoke render.
- Vendor-specific driver-reset events are not visible. Only wgpu device loss is reported.
- Sensor sources are tested against fixtures only; they have not been run on real AMD or Intel trees, and the `nvidia-smi` source has not been run here.
- Antler profile view: the near palm is seen from below, and the two palms overlap into a disc-with-spikes (see spec gap 4).

REQUESTS FOR OTHERS
- hypsicare-core: none.
- Coordinator:
  1. Add `[env] LP_NUM_THREADS = "2"` to the workspace `.cargo/config.toml`.
  2. Resolve the SHADERS.md location. ARCHITECTURE §1.1 says docs/SHADERS.md, but the file is crates/hypsicare-gpu/SHADERS.md. Either amend §1.1 or move the file.
  3. Decide the antler spread. docs/MOOSE_BENCH_CONCEPT.md §3 says "total spread ≈ 1.75 m", but its own primitive list gives about 2.6 m. I implemented the primitives as written. If 1.75 m is wanted, the primitives need rewriting.