MOOSE BENCH DONE. Branch: worktree-wf_4332fe55-efc-5, commit 42f1ef1 ("app: moose bench views"). Worktree clean after commit.

VERIFICATION
- cargo clippy -p hypsicare-app --all-targets -- -D warnings: clean.
- cargo test -p hypsicare-app: all green (128 lib tests, incl. 22 moose_bench; glyphs, shell, review, screenshot, hostile; tests/view_moose_bench.rs 13 tests).
- Screenshots (1280x720, dark/light, offscreen): <repo>/target/ui-shots/moose-bench-dark.png and moose-bench-light.png. Extra state shots (from HYPSICARE_SHOT_DIR-gated test): moose-bench-confirm-{dark,light}.png, moose-bench-running-{dark,light}.png, moose-bench-result-{dark,light}.png. I looked at them and did two look-and-fix rounds: caption moved below the preview, preview height 0.55 of the available height, the result card scrolls into view when a run ends, and the preview got an accessible label. I also replaced the "²" in shadow names with " px", because it is not in the bundled-font glyph allow-list.

IMPLEMENTED (UI_DESIGN §5 / MOOSE_BENCH_CONCEPT §9)
- Large letterboxed preview on pure black, with a LIVE / PLACEHOLDER badge and a caption. The live preview is hypsicare-gpu's MoosePreview on eframe's wgpu device, registered as an egui native texture, capped at 20 fps. It is built in a job and freed on hide.
- During a run, the preview shows a copy of the benchmark's own frame (at most 10 Hz, via copy_texture_to_texture into an Rgba8Unorm twin).
- Headless / no window: an embedded 640x360 still rendered by hypsicare-gpu on lavapipe, labelled PLACEHOLDER.
- Settings column: presets (Calf / Yearling / Bull / Monarch / Custom), strand density, simulation, shadows, reflections, lighting quality, resolution, MSAA and frames. Mode switch Benchmark / Stress (optional load transitions with load and idle seconds) / Integrity pass. VRAM estimate card that warns when the estimate exceeds adapter VRAM and says "not known" when the total is unavailable. Run / Stop.
- Adapter + driver line (Vulkan API version shown as unsupported).
- HUD: FPS, 1% low (sampled; needs 100 samples, else "waiting"), frame-time graph, GPU %, temperature, clock (plus memory clock), power (plus fan), VRAM. Missing sensors are shown as states (asleep / not present / not running), never 0.
- Result card: average FPS, 1% and 0.1% lows, frames, duration, frame time, verdict chip, and fault chips (Device lost, GPU errors, Integrity pass identical or N pixels differ). Findings carry a confidence chip (integrity mismatch = Suspected). "Compare to…" navigates to Results. "Save as baseline" sends AppAction::Annotate with the "baseline:" marker and is disabled when the recorder is unreachable.
- Run goes through ctx.confirm (exact action line, no password prompt). A start job calls backend.prepare, then TestControl::start_test. Backend calls never run on the UI thread.
- Runs use the shared engines TestRunner, so the top-bar chip, Stop all, the finished list and the recorder test-record stream all see them.
- Provider trait MooseBackend: GpuBackend (real), DemoBackend (deterministic), NoGpuBackend (blocked, reason shown). The demo covers a clean benchmark, an integrity mismatch, stress interrupted by Stop, a device-lost case and a doesn't-fit failure.

REAL vs DEMO / SIMULATED
- Demo mode: backend is the deterministic DemoBench and the preview is the placeholder still; the result card is labelled "synthetic demo data".
- Live GPU path (GpuBackend, LivePreview, benchmark-frame copy) compiles and is unit-tested only for facts mapping, settings and so on. It could not be exercised end to end without a real window, so it is unverified. There is an ignored software-adapter test slot only (none was added).
- No Vulkan API version is shown (wgpu safe API does not expose it).
- Device loss on eframe's device relies on the bench's error scopes only (FaultIndicators::attach is not called there).
- The preview scene is reduced-cost. The HUD 1% low is computed from sampled frame times, while the result card uses the engine's exact lows.

SHELL CHANGES (additive; may conflict with other engineers' edits)
- services/testctl.rs: TestControl::start_test(Box<dyn DiagnosticTest>) default (unsupported). EngineTests::with_record_sink and a start_test override. DemoTests gained a real TestRunner (lazily created) plus with_record_sink and a start_test override, with stop / stop_all / drain / shutdown also forwarded. TestsClient::control() returns Arc<dyn TestControl>.
- services/recorder.rs: RecorderLink::test_record(Record) (default: service absent); record_sink_for(Arc<dyn RecorderLink>) -> RecordSink; FakeRecorder logs "test-record: ..." calls.
- services/mod.rs: ServiceParts::live / ::demo wire the record sink to the recorder. Services.render_state: Option<egui_wgpu::RenderState>.
- app.rs: AppInit.render_state passed to Services. main.rs: requests adapter limits and TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES through window_wgpu_options(), and fills render_state from cc.wgpu_render_state.
- Note for test authors: common::init_with_recorder replaces parts.recorder after ServiceParts::demo has bound the sink to its own fake. Tests that want test-record calls must build DemoTests::with_record_sink(record_sink_for(rec)) themselves (as tests/view_moose_bench.rs does).

REQUESTS TO SHELL OWNERS
- An EvidenceTarget for a test run, so Compare can open Results on a specific run. Today it only navigates to Results.
- The live recorder adapter is not wired (UnreachableRecorder), so test records are dropped when the recorder is unreachable. test_record must be implemented by the real adapter.

TESTS ADDED
- tests/view_moose_bench.rs (13): idle screen vocabulary; presets and combo changes; confirm dialog and cancel; benchmark run via the shared runner with test-record calls; stress + Stop (Interrupted); load transitions device-lost; integrity Suspected; Monarch fails with a video-memory reason; blocked Run without a graphics window; Compare opens Results; Save as baseline annotates once; non-blank render in both themes; screenshot test gated by HYPSICARE_SHOT_DIR.
- In-file unit tests: 1% low, missing score gap, device loss, vram_card states, view defaults, plus the model / tap / demo / real / preview module tests.