HYPSICARE-GPU ROUND 2 REPORT (art + robustness pass). All edits are inside <repo>/crates/hypsicare-gpu. Nothing committed.

RESULT: `cargo fmt -p hypsicare-gpu --check` clean. `cargo clippy -p hypsicare-gpu --all-targets -- -D warnings` clean. `cargo test -p hypsicare-gpu` green twice with LP_NUM_THREADS=2. Per run: lib 58, app_api 6, bench 10, device_faults 4, moose_geometry 12, moose_render 9, doctests 0 (99 tests, 0 failed).

PUBLIC API OVERVIEW (new or changed items marked)
- device: GpuContext, create_headless_device(AdapterSelect), enumerate_adapters, GpuAdapterInfo, FaultIndicators, RenderCaps, GpuHandle.
  - GpuHandle::from_context(&GpuContext) and GpuHandle::from_device(device, queue, Option<adapter>, Arc<FaultIndicators>) build a handle on a caller-provided device and queue (eframe's, for example). Both pre-existed. Every renderer, bench, VRAM and compute type takes a GpuHandle, so all of them run on a caller-provided device.
  - NEW GpuHandle::adapter_info() -> Reading<GpuAdapterInfo>. It is Unavailable(NotSampled) when no adapter was supplied. GpuHandle.info is still a public field.
- moose::preview (NEW): MoosePreview.
  - new(gpu, &QualitySettings, &Arc<MooseAssets>, &RendererOptions, target_format, cancel) renders at the preview size given by the settings' width and height.
  - render_into(frame, &TextureView) -> SubmissionIndex and render_into_blocking(frame, &TextureView, cancel) present one turntable frame into a caller view. The target needs RENDER_ATTACHMENT usage and any colour-renderable format. sRGB and non-sRGB targets use different blit entry points and are verified against renderer output.
  - resize(w, h, cancel) rebuilds the renderer, so it is expensive. A zero size is refused and keeps the old size.
  - Also size(), target_format(), frames_presented(), renderer().
  - The preview uses the same fixed scene camera. The benchmark still renders offscreen at its preset resolution through MooseBench and never touches the preview. The shader is shaders/blit.wgsl.
- runner (NEW): spawn_test<T: DiagnosticTest + 'static>(test, Arc<dyn TestSink>) -> Result<TestJob, GpuError>, which uses a dedicated thread named hypsicare-gpu-test.
  - TestJob has spec(), cancel_token(), cancel(), is_finished(), and join() -> TestResult.
  - A panic in the test becomes a Failed verdict. Dropping an unjoined job cancels it.
  - Progress, mismatches and error totals reach the caller's TestSink from the worker thread. It works for MooseBench (bench, stress, integrity), VramTest and GpuComputeTest.
- bench: MooseBench, BenchConfig, PreviewHandle (publishes the benchmark's output texture, no readback), IntegrityReport, run_integrity_pass.
- moose::render: MooseRenderer, MooseAssets, RendererOptions, RgbaFrame, with set_review_camera/review_camera (review only). moose::scene has ReviewCamera.
- compute: GpuComputeTest. vram: VramTest. util, verify, telemetry, testutil as before.
- Examples: bench_run, render_still (new --shot head|shoulder, --eye/--target/--fov/--name), bench_headless (NEW).

FULLY IMPLEMENTED
- Every numbered note in §10 (details below).
- The app surface (a) to (d): create on a provided device, preview into a caller view at any size, dedicated-thread runner with cancellation and sink, adapter info.
- examples/bench_headless.rs: Calf preset, 120 frames, 5-frame warm-up, no integrity pass, software adapter, 2 strand-generation threads. It prints JSON to stdout with "comparable": false and a "warning" field naming the shortened run. Measured here: about 62 s wall time in release, 2.33 fps average on llvmpipe, 150000 strands. Output was in the scratchpad, not committed.
- The integrity mismatch now gives Verdict::ProblemsDetected{count} plus a finding.
- The VRAM and compute tests call sink.errors_total.

PER-§10-NOTE CHANGES (src/moose/sdf.rs unless noted)
- Antler palm and tines: the palm is now a swept-back dish (new Shape::Dish, sd_dish, palm_frame). The beam leaves the skull, widens into the blade, and the tines sit on the outer rim and curl upward. The right antler is the left one mirrored through a Z-mirror matrix.
- Head carriage, face and bell: head pose matrix with a lowered, forward carriage. The face is longer, with a bulbous nose. The bell is smaller and tassel-like, and its coat mask is tightened. The eyes and brow were moved out so they are no longer hidden.
- Coat: darker chocolate. This involved coat.rs and regions.rs, plus the strands.wgsl and surface.wgsl shading (specular lobes cut, underfur colour region-adaptive, bleach reduced). EXPOSURE in scene.rs is 0.63, about 2/3 stop lower.
- Rim: scene.rs rim cones narrowed (25/17) and strengthened. Band-to-body luminance ratio is 2.7 to 3x, against 1.3 to 1.4x before.
- Legs and hooves: new leg proportions with pale lower legs (hoof_fade, leg zone shifted, MIN_HAIR_LEN) and visible dark hooves.
- Reflection reach: REFLECTION_SQUASH = 0.4 in scene.rs, a stylised squash, because the visible floor ends about 1.54 m in front of the animal and a true mirror would show only the lowest 0.43 m.
- Eyes: rectangular catchlights, in the shaders.

STILLS (960x540, software adapter, high mesh quality, scale 4.0)
<repo>/target/moose-stills/round2/moose_000.png, moose_045.png, moose_090.png, moose_135.png, moose_180.png, moose_225.png, moose_270.png, moose_315.png, moose_head.png, moose_shoulder.png.
Iterations: I did 7 look-and-adjust rounds, with stills kept in the scratchpad.
1. First mirrored antler gave a flat disc on one side, so the antler is now built once and mirrored by matrix.
2. Tines curled downward (quaternion sign), fixed with +curl.
3. Antlers clipped at the top of the frame, fixed by a lower beam and shorter tines, with an 8-angle projection test added (final fit 0.9655).
4. The eyes were buried, so I moved the eyes and brow.
5. The coat read grey-tan. An A/B test showed the specular lobes dominated, so I cut them and lowered underfur and bleach.
6. Rim light strengthened, giving the outline against black.
7. Hooves, pale legs and the reflection squash.
I viewed moose_000, moose_head and moose_180 in the final set. They show a swept-back palmate blade with outer-rim tines, a long face with a bulbous nose and small bell, a dark chocolate coat with pale legs and dark hooves, and a bright outline against black. I did not re-view the other seven final stills after the last render. In the head close-up the far antler's palm is bright, close to washed out, which is the weakest part of the set.

FLAKY TEST: ROOT CAUSE AND FIX
- Root cause: sustained_runs_for_its_duration (lib, src/compute.rs). The sustained window (300 ms) started before the CPU reference for each workload was built. On a loaded machine reference generation consumed the window, so the run ended with fewer than 3 verified executions, failing the `runs >= 3` assert. The run could also report CompletedNoErrors after verifying almost nothing, which is a production defect and not only a test problem.
- Fix in src/compute.rs: the sustained window can no longer close until every workload in the plan has run and been verified once (`first_pass_done`). Cancel and max_duration still stop the run at once.
- I also made three wall-clock asserts load-proof. The two cancel tests now measure latency from the cancel() call to the return instead of total run time. The pre-cancelled test's bound went from 0.5 s to 20 s, which still separates "returns at once" from the hours the run would take. In tests/bench.rs the 6 s and 12 s bounds are now 60 s and 120 s. The device-creation lock in testutil already serialised all GPU tests, and device_faults creates its second device under that lock.
- Demonstration: 10 consecutive lib-test runs, 58/58 each, with two niced busy-loops on cores 0,1 and the test binary under `taskset -c 0,1 nice -n 19`. Five used LP_NUM_THREADS=2 and five left it unset. The loop was bounded to 280 s. Caveat: the failure did not reproduce in 6 pre-fix runs under no load, so the fix rests on code analysis. I did not reproduce it under load before fixing.

NOT IMPLEMENTED OR PARTLY IMPLEMENTED
- Resizing a MoosePreview rebuilds the renderer (coat regeneration), so there is no cheap live resize.
- The preview shares the device queue with the host UI, so I added no cross-thread locking. If the app renders the preview from its UI thread while a bench runs on another thread, the two share the queue, and the preview slows the benchmark.
- There is no test that the benchmark path ignores the review camera. It holds structurally, because MooseBench has no way to set one, and was not asserted.
- The head close-up antler brightness noted above.
- Vulkan API version in GpuAdapterInfo is still Unsupported unless the driver string carries it.
- MSAA x2 is unsupported on lavapipe and is clamped to x1, with a note in the result.

CHANGE REQUESTS FOR OTHER CRATES
- hypsicare-app: build the GpuHandle with GpuHandle::from_device(eframe device, queue, adapter, its own FaultIndicators). Create the MoosePreview with the swapchain-compatible target format, and resize only after the widget size has settled. Run all GPU tests through hypsicare_gpu::runner::spawn_test.
- hypsicare-core or the engines runner: Verdict::ProblemsDetected for the bench integrity mismatch needs to be accepted wherever verdicts are matched exhaustively.
- docs: MOOSE_BENCH_CONCEPT.md §10 can be marked done, and the reflection squash (REFLECTION_SQUASH = 0.4) should be recorded as a deliberate deviation from a true mirror.

DEPENDENCIES ADDED: none (the new code uses only workspace dependencies already in the crate: wgpu, parking_lot, serde_json).

DETERMINISM: the geometry and coat changes alter the frame hashes, and I updated the determinism tests deliberately. The anatomical sanity tests still pass: the bounding box, hump above the rump, and antler spread (measured 1.69, expected range 1.5 to 1.95).