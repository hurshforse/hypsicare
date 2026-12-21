STATUS: hypsicare-app (shell + Overview) is implemented, builds, and passes. Only crates/hypsicare-app/ was touched. Nothing committed. A real window was never opened (headless only); the eframe window path (`run_window` in main.rs) compiles but is UNTESTED on a display.

CHECKS (env: CARGO_TARGET_DIR=.../target/agents/hypsicare-app, DISPLAY and WAYLAND_DISPLAY unset, LP_NUM_THREADS=2)
- cargo fmt -p hypsicare-app --check: clean
- cargo clippy -p hypsicare-app --all-targets -- -D warnings: clean (no diagnostics from this crate)
- cargo test -p hypsicare-app: green twice, identical both runs. 109 tests: 91 lib unit, 2 glyphs, 1 hostile, 3 screenshot, 11 shell, 1 doctest (1 further doctest is `ignore`, the View contract example).
- Per-test time is about 1.5 s; the screenshot tests take about 2.3 s together.
- Software adapter: llvmpipe, requiring DeviceType::Cpu. The GPU is never selected.

PNGs (real `--screenshot overview ... 1280x720` path, demo data, no display)
- <repo>/target/ui-shots/overview-dark.png
- <repo>/target/ui-shots/overview-light.png
- <repo>/target/ui-shots/overview-welcome-dark.png (first-run capability panel visible)
- <repo>/target/ui-shots/overview-welcome-light.png
I inspected the light and dark shots. Layout defects found and fixed:
- 8 px margin around the whole frame in the harness.
- Cards in one row had unequal heights.
- The stats line wrapped on the Network card.
- The welcome panel pushed the cards below the fold.
- The rail was too tall.

PUBLIC API (crate hypsicare_app; every public item has rustdoc)
- `theme`: ThemeKind, Tokens (14 UI_DESIGN §2 tokens, tested against the doc tables), SeriesKind/SeriesColors, Theme (dark/light/of/apply/alpha/series_color/current), type-scale and spacing constants, MIN_WINDOW.
- `units`: UnitPrefs and formatters for values, bytes, durations and UTC clock/date.
- `nav`: ViewId (19 views), RailGroup (8 groups, exact order), Badge, EvidenceTarget, ShortcutAction.
- `widgets`:
  - Data states: reading_label, reading_value, reading_text, state_label, describe_missing, DataState, StateHints.
  - Chips and text: verdict_chip, confidence_chip, severity_dot, stat_line, evidence_link, chip, sanitize_inline, page_title, section_heading, caption.
  - Components: TimeGraph (gap-aware, brush, synchronised x axes, readout), MetricCard, VirtualTable, ConfirmState and confirm_dialog, Toasts, Glyph painters.
- `repaint`: RepaintPolicy (30 / 10 / 4 Hz), RepaintInputs, FpsMeter.
- `state`: Settings (config.toml, unknown keys preserved), AppState, RangeSel, AppAction, ExportSelection, PreviousRunBanner, shortcut_action, group_target.
- `services`:
  - Services (pump, window, recorder and test control, tools probe).
  - Jobs and Async<T>; Histories (ring buffers plus 1-minute buckets).
  - Traits DataSource, SamplerLink, EventSource, RecorderLink, TestControl.
  - Implementations LiveSource, DemoSource, UnreachableRecorder, FakeRecorder, RecorderClient, EngineTests, DemoTests, ManualClock.
- `views`: View trait (id, title, ui, on_show, on_hide), ViewCtx, all_views(), OverviewView, 18 documented stub views.
- `frame`: top_bar, rail, previous_run_banner, status_bar, recorder_pill (pure), status_text (pure), StatusFacts.
- `app`: HypsicareApp (show; implements eframe::App), AppInit, LOGO_PNG.
- `cli`: Cli::parse, Mode, CliError, help_text. Handles --version, --help, --home, --session, --view, --demo, --theme, --screenshot. Bad input exits 2 with a message.
- `headless`: Shell, harness, settle, render_view, write_screenshot, software_setup.
- Binary `hypsicare`: app id org.hypsicare.Hypsicare, window icon from hypsicare-256.png, min window 1100x700, wgpu renderer.

FULLY IMPLEMENTED
- Shell:
  - Top bar: logo, recorder pill with menu, running-tests chip with per-test Stop and Stop all, search, range selector.
  - Left rail with groups, order and badges; previous-run banner; status bar (sampling, UI fps, dropped, recorder overhead, no root, demo marker); runtime theme toggle.
  - Shortcuts: Ctrl+1..8 (cycles inside a group), Ctrl+R, Ctrl+F, Ctrl+., Esc.
  - Repaint policy applied every frame; settings saved off-thread and flushed on exit.
- Overview: six live cards in a 3x2 grid with sparkline, min/avg/max and secondary readings. GPU driver line. Click-to-expand detail graph with metric-set tabs and per-core / per-device toggles, sync group "overview", selection brush. Sampling and range controls. Top 5 processes. Recent 5 events. First-run capability summary with "Got it".
- Missing data always shows a state label (needs permission, unsupported, not present, asleep, ...), never 0. A test scans every label for bare zeros.
- Hostile input: sanitize_inline now also strips bidi overrides and zero-width characters (found by the hostile test). A source-scanning test (`tests/glyphs.rs`) forbids characters the bundled fonts lack: egui 0.38's harness panics on a missing glyph (a real window shows a box). Missing from the fonts: ● ▶ ▲ ▼ → ↑ ↓. I replaced them with painted glyphs or words (sort headers now read "(asc)" / "(desc)"; a range reads "X to Y").
- The theme is applied inside the first frame and given to the root ui, so the first frame is not unstyled.

NOT IMPLEMENTED / PARTIAL (honest list)
- The real window path (eframe run_native) is untested here; no display. Only the headless path is proven.
- The recorder is not wired. Live mode uses UnreachableRecorder, so the pill reads "Recorder not running". Menu commands (start, stop, note) work against FakeRecorder and are tested only that way. "Add note..." sends the fixed text "Note", with no text-entry dialog yet.
- Live Overview events use NoEventSource, which reports Unsupported, so the events card says so. Demo shows real rows.
- Test results are not forwarded to the recorder.
- Ranges longer than the live history (above about 51 min raw, plus 24 h of 1-minute buckets) do not read from the recording; the UI notes this in the range menu.
- RangeSel::Fixed has no selector UI. The brush sets AppState::time_selection, but no other view consumes it yet.
- Settings and the other 18 views are documented stubs showing "not implemented yet". The Settings stub does not expose theme, units, repaint cap or the recorder.
- "Show on timeline" in the detail graph always targets metric cpu.total.util, not the selected series.
- The rail scrolls at 700-720 px height with the banner showing; Settings may sit below the fold. Settings is not pinned.
- ServiceParts::live probes HostFacts once on the main thread before the first frame.
- Top-bar range and Overview range are two separate controls bound to the same state.
- The status bar's UI fps in screenshots (about 4) reflects the harness step rate, not the real window.

CHANGE REQUESTS FOR OTHER CRATES / DOCS
1. core `Verdict::headline()` wording conflicts with UI_DESIGN. The app uses UI_DESIGN ("Errors verified — N", "No errors detected", "Could not run — reason", "Problems detected — N"). Please align core (or the docs) and update ARCHITECTURE §3 and UI_DESIGN for Verdict::ProblemsDetected and Unavailable::Asleep. I added the wording "asleep" and "unavailable" (unknown reason) to the data-state vocabulary.
2. recorder: needs a `RecorderLink` adapter (status, overhead, start, stop, annotate). The trait is in `hypsicare_app::services::recorder`. The recorder or ipc crate should provide an implementation, or I will write it once its client API exists.
3. collect or analyze: a real `EventSource` (newest N warnings and above) for the Overview.
4. eframe: with default_fonts, egui 0.38 panics on missing glyphs in Panic-policy contexts. The real app uses Tofu by default. Sibling views must stay in the allowed character set (tests/glyphs.rs enforces it) and must sanitize untrusted text.
5. docs: the `--theme` and `--screenshot` flags and the `ViewId::slug` names (the `--view` values) should be in UI_DESIGN or the user docs.

DEPENDENCIES (crate-level)
- Workspace crates: hypsicare-core, store, collect, inventory, sysmgmt, health, engines, gpu, net, analyze, report. Not all are used yet by stub views.
- External, all permissive and compatible with GPL-3:
  - serde (MIT/Apache-2.0), serde_json (MIT/Apache-2.0), thiserror (MIT/Apache-2.0), tracing (MIT), toml (MIT/Apache-2.0).
  - crossbeam-channel (MIT/Apache-2.0), parking_lot (MIT/Apache-2.0).
  - eframe, egui, egui_extras, egui_kittest with feature "wgpu" (all MIT/Apache-2.0).
  - image with png only (MIT/Apache-2.0).
- Dev only: tempfile (MIT/Apache-2.0), proptest (MIT/Apache-2.0).
- The wgpu renderer is reached through eframe's re-export. egui_plot is not used.
- `proptest` is declared but not used by any test yet.

KEY FILES (all under <repo>/crates/hypsicare-app/)
- Cargo.toml
- src/{lib,main,app,frame,cli,headless,theme,units,nav,state,repaint}.rs
- src/widgets/, src/services/, src/views/ (overview.rs is the real one)
- tests/{common/mod.rs, shell.rs, screenshot.rs, glyphs.rs, hostile.rs}