## hypsicare-gpu final report

Everything in the assignment is implemented except the gaps listed below. The crate is `fmt` clean, `clippy -D warnings` clean (all targets), and 68 tests pass in two consecutive runs. I worked only inside `crates/hypsicare-gpu/`. I deleted the old `examples/probe_mesh.rs` debug example.

### Stills (software adapter, 960x540, 600k strands, 4 angles)
- `<repo>/target/moose-stills/moose_000.png`
- `<repo>/target/moose-stills/moose_090.png`
- `<repo>/target/moose-stills/moose_180.png`
- `<repo>/target/moose-stills/moose_270.png`

These read as a bull moose. The hump is higher than the rump, the legs are long with pale stockings, the face is long with a bulbous nose, the bell hangs, and fur is visible. All four corners are pure black in every still (checked). Silhouette-band luminance is 1.2 to 1.4 times the body mean.

Known look issues:
- **Antlers from the side.** At 0° and 180° the palm reads as a spiky disc or hat, not a clean paddle. The concept's palm primitive is nearly round (0.32 x 0.36 m) and its tines fan around the rim.
- **Rim light.** It is present but subtle. It is not a strong glowing outline.
- **Eye catchlights.** They are not clearly visible at 1080p. The true reflection of a 1.4 m softbox in a 2.8 cm sphere at 6.6 m is about half a pixel. I added a x14 clear-coat gain, documented in the shader and SHADERS.md, and it still shows at best as a 1 to 2 px glint.

### Public API
**`device`**
- `enumerate_adapters() -> Vec<GpuAdapterInfo>`: name, vendor, device type, backend, driver, driver_info, PCI bus id, subgroup sizes, limits.
- `create_headless_device(AdapterSelect::{Software|Hardware|ByName})` returns `GpuContext`. It uses a Vulkan-only instance and never creates a surface.
- `FaultIndicators`: callbacks for uncaptured errors and device loss. `snapshot() -> FaultSnapshot`.
- `GpuHandle`: wraps device, queue, faults and adapter. `from_context` and `from_device` (for eframe's device). `render_caps()` gives MSAA counts and limits.

**`moose::*`**
- `sdf::MooseModel`, `mesh::build_moose_meshes`, `coat::CoatGenerator` and `Root`.
- `settings`: `QualitySettings`, `BenchPreset::{Calf, Yearling, Bull, Monarch}`, `DensityPreset`, `memory_budget`.
- `scene`: camera, five lights, `GlobalsU`, turntable angle.
- `render::MooseAssets::build(quality, threads)`.
- `render::MooseRenderer::new(&GpuHandle, &QualitySettings, &Arc<MooseAssets>, &RendererOptions, Option<&CancelToken>)`.
  - Frame methods: `render_frame(frame) -> SubmissionIndex`, `render_frame_blocking`, `simulate(range)`, `reset()`.
  - Output: `output_texture()` and `output_view()` give an `Rgba8UnormSrgb` texture with `TEXTURE_BINDING`, so the app can preview without readback.
  - Readback: `read_output() -> RgbaFrame`, with `save_png`, `hash` and `differing_pixels`.
  - Info: `info() -> RendererInfo`, `gpu_bytes()`.

**`bench`**
- `MooseBench::new(gpu, spec, harness_flag)` implements `DiagnosticTest`.
- Spec constructors: `preset_spec(preset)` for kind `GpuMooseBench`, `stress_spec(preset, Option<LoadTransitions>)` for kind `GpuStress`, `spec_for(&BenchConfig, name)`. Params are a serialised `BenchConfig`.
- Setters: `set_assets`, `set_telemetry(Arc<dyn GpuTelemetry>)`, `set_progress_interval`.
- Preview: `preview() -> PreviewHandle`, with `texture()`, `view()`, `generation()` and `size()`.
- After a run: `last_frame_times()`, `last_renderer_info()`, `last_integrity()`.
- `FrameStats::from_times`, `run_integrity_pass`, `IntegrityReport::{note, to_finding}`.

**`vram::VramTest`** and **`compute::GpuComputeTest`** both implement `DiagnosticTest` and take `GpuHandle`, `TestSpec`, `harness_flag`. Both were already complete and passing; I only fixed lint.

**`testutil`**: `software_gpu()` and `shared_assets()`.

### What is implemented
- **Moose model, coat and renderer, as listed in the concept (§3–§8).**
  - **Meshes and coat:** deterministic SDF meshing with separate antler, hoof, eye and lid meshes. Strand generation uses PCG32 with region masks, clumping and underfur, and strand roots are generated and uploaded in chunks of at most 1M.
  - **Rendering:** strand ribbons expanded in the vertex shader, dual-lobe hair shading, shadow maps with depth-based transmittance, MSAA with alpha-to-coverage, five lights with rectangular highlights, glossy floor with planar reflection, ACES tonemap, black background, fixed camera, 1 rpm turntable.
  - **Simulation:** Verlet, global and local shape and length constraints, capsule collision, and curl-noise studio air. It steps once per frame at 1/60 s.
- **Presets:** the four presets match the concept table.
- **Bench runner:**
  - Offscreen run with at most 2 frames in flight, timing real GPU completion (`completion(N) - completion(N-1)`).
  - Average FPS, 1% and 0.1% lows, p99 and worst frame time, plus `TestProgress` updates.
  - Stress mode runs until cancelled or the duration limit, with optional load/idle alternation.
  - The integrity pass renders the same frame twice on fresh resources and bit-compares. A mismatch gives a note plus a `Finding` with `Confidence::Suspected` and never `VerifiedErrors`.
  - Fault injection is honoured through the core gate.
  - Hardware smoke: one run on the NVIDIA RTX 3080 Ti (driver 615.78.08) at 640x360, Low density, MSAA x2. It rendered 300 timed frames in 0.24 s, about 1247 FPS average, 833 FPS 1% low. Total GPU work was about 318 frames, because it also did 10 warm-up frames and 8 integrity-pass frames at 480x270. The integrity pass was bit-identical on the NVIDIA GPU.
- **VRAM and compute tests:** they have the patterns, fault injection and coverage the assignment lists.
- **SHADERS.md** is written (see Requests below for its location).
- **Examples:** `render_still` and `bench_run` (headless, no window).
- **Tests:**
  - Unit tests: 41.
  - `moose_geometry`: 7 (mesh hash across thread counts, proportions, antler spread, watertightness, strand determinism, counts and region colours).
  - `moose_render`: 9 (render determinism, black corners at all four corners, rim-band luminance, floor reflection, simulation, PNG round trip, over-size refusal, memory estimate).
  - `bench`: 7 (progress, integrity mismatch, injection gate, bad params, cancellation, stress with transitions, user stop).
  - `device_faults`: 4 (uncaptured validation error, device destroy sets device-lost, wait after loss returns `DeviceLost`).
  - Without a software adapter the tests panic with a clear message unless `HYPSICARE_ALLOW_NO_GPU_TESTS=1`.

### Gaps and deviations (honest list)
1. **Antler spread.** The concept's primitives give about 2.6 m tip to tip but its summary says about 1.75 m. I scale each antler about its burr by 0.68 in Y and Z, which keeps beam and palm angles. It measures about 1.75 m and a test checks 1.55 to 1.95 m. Tine lengths and palm size shrink by the same factor, so they are no longer the concept's 0.16–0.30 m.
2. **Bare patch around each eye.** I added a bare-skin disc around the eyes in `bare_skin` so they are not buried in fur. This is not in the concept.
3. **GPU sensors.** There is no utilisation, temperature, clock, power or VRAM-use reading inside this crate. Stress progress carries fault indicators and the metrics from `GpuTelemetry`, a trait the app or collect crate implements.
4. **Vulkan API version** is always `Unavailable::Unsupported`. wgpu 30's `AdapterInfo` has no such field, and `as_hal` needs `unsafe`, which the crate forbids.
5. **Preview texture** is `Rgba8UnormSrgb` and is cleared when the run ends.
6. **Test speed.** The bench tests take about 3 s each on lavapipe, over the "about 2 s" guideline. This is mostly renderer and pipeline creation. The suite runs in about 55 s in total.
7. **MSAA on eframe's device.** `RenderCaps` claims only x1 and x4 unless the device has `TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES`. The app must request that feature in its wgpu setup. Otherwise Calf (x2) runs at x1 and Monarch (x8) at x4, and scores will not match headless runs. The renderer notes any clamping in `RendererInfo.notes`.
8. **Unrun configurations.** Extreme (16M strands) and Monarch were never run. The 16M-strand budget is checked analytically, about 2.4 GB at Monarch settings with Extreme density (unit test, plus SHADERS.md). The only real renders were llvmpipe stills and the small NVIDIA smoke run.
9. **Fur fading.** The floor's direct-light term fades to pure black between 1.2 and 2.2 m from the turntable centre, which gives black corners. The floor reflection fades with it.

### Requests
- **hypsicare-core:** none.
- **Workspace:** add `[env] LP_NUM_THREADS = "2"` to `.cargo/config.toml`. Plain `cargo test -p hypsicare-gpu` otherwise lets lavapipe use every core; I ran everything with `LP_NUM_THREADS=2`, and the crate cannot set it (`set_var` is unsafe and the crate forbids unsafe).
- **Docs:** ARCHITECTURE §1 says shaders are documented in `docs/SHADERS.md`, but the assignment put it at `crates/hypsicare-gpu/SHADERS.md`. Move it or fix the sentence.

### Dependencies
No new ones. The crate uses the workspace's `wgpu` 30.0.2 (MIT/Apache-2.0), `glam`, `bytemuck`, `pollster`, `image` (png), `parking_lot`, `serde`, `serde_json`, `thiserror` and `tracing`, plus `tempfile` and `proptest` as dev-dependencies. All are GPL-3 compatible. `Cargo.lock` shows as modified in git, from other crates' work.

### Final checks (`LP_NUM_THREADS=2`)
- `cargo fmt -p hypsicare-gpu --check`: clean.
- `cargo clippy -p hypsicare-gpu --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-gpu`, run twice: 41 unit + 7 bench + 4 device_faults + 7 moose_geometry + 9 moose_render = 68 tests, all passing both times, no flakes.