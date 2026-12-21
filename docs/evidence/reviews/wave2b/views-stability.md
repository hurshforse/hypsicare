BRANCH: worktree-wf_4332fe55-efc-4   COMMIT: d10b37f ("app: stability, results views")

CHECKS: `cargo clippy -p hypsicare-app --all-targets -- -D warnings` is clean. `cargo test -p hypsicare-app` is green: 145 lib tests, glyphs 2, hostile 1, review 12, screenshot 3, shell 11, view_stability 17, view_results 12 (plus 1 ignored `shots` helper that writes PNGs). Everything ran headless (DISPLAY/WAYLAND_DISPLAY unset) with at most 2 test threads, against fakes and temp dirs. No pkexec, systemctl, self-test, real-size stress test or network probe was run.

STABILITY (src/views/stability.rs + stability/{model,provider,lanes}.rs; tests/view_stability.rs; services/testctl.rs additive)
Implemented against UI_DESIGN §5:
- Presets row: Quick check · 5 min, Sustained · 1 h, Alternating load/idle, Custom.
- Component checklist (CPU, RAM, Storage, GPU compute, VRAM), each with its own options:
  - CPU: kernels, working set, mode, threads.
  - RAM: amount, patterns, stop-after, mlock.
  - Storage: read target or bounded write dir, with a read check done in a job. An unreadable device such as /dev/sdb reports "needs permission" and nothing starts.
  - GPU and VRAM: adapter list from a job.
- Global controls: duration, stop on first error, temperature limit (shows the sensor reading), max errors.
- Persistent estimate line ("Will use N of M threads, X GiB RAM, Y disk writes…").
- "Start recording too" offer. It is hidden while recording, replaced by "Recording: the tests will appear on the timeline."
- Start goes through `ctx.confirm`, listing every spec and kind and saying "No password prompt follows."
- Live panel: one lane per running test with phase, progress, errors, time to first error, rates and per-lane Stop, plus Stop all.
- RAM lanes show the exact coverage sentence ("covered X of Y installed; Z not accessible while Linux is running", or "unknown (...)" with state words) and the offline-memory-test guidance link/panel.
- 2x2 graphs for temperature, power, clocks and throttling, synced. Missing data is shown as state labels (needs permission, asleep, unsupported), never 0.
- Finished lanes are verdict rows using the exact vocabulary, with Details (mismatches, TTFE).
- Start and finish are forwarded to the recorder as annotations while recording.
- testctl.rs (additive): GPU test routing, the CPU hwmon temperature probe (so the temperature limit is actually enforced), richer lane fields and Mismatch/Progress handling. 7 testctl tests pass.
Missing or simulated:
- GPU/VRAM tests run only on a real Vulkan adapter. Demo and tests use fakes.
- The temperature limit is enforced only when a hwmon CPU sensor is found; otherwise the runner notes that it was not enforced.
- Forwarding to the recorder is annotations only (see change requests).
- The default Quick check oversubscribes (24 of 16 threads: CPU stress plus 8 RAM workers). This matches the engine preset and is shown as a caption.
- "Custom" is simply a preset with edited options.

RESULTS (src/views/results.rs + results/{model,provider,demo}.rs; tests/view_results.rs)
Implemented:
- Table of every stored test run across all recordings, loaded in a cancellable job via hypsicare-analyze (Query/Scope::All/list_sessions/tests). Columns: Pick, Date, Test, Preset, Verdict chip, Score, Duration, Session plus baseline tag. Sortable, virtualised.
- Filters: text, verdict class (verdict vocabulary) and test kind, with Clear filters.
- Click a row to pick the baseline, click another for the candidate. A third pick drops the older one, a picked row can be unpicked, and Swap/Clear are offered. The comparison starts automatically via `hypsicare_analyze::compare` in a job.
- Comparison panel:
  - both sides' summaries, with the baseline tag ("stock settings restored by the user") and the newest stock-baseline recording
  - not-like-for-like and could-not-compare warnings
  - score deltas with better/worse/unchanged in words
  - errors and time to first error
  - settings diff
  - driver/kernel/BIOS changes (notable first; other differences collapsed)
  - side-by-side graphs on a shared value axis
  - sensor level deltas
  - failure-indicator summary and caveats
- Mark as baseline: sends the annotation "baseline: <label>" to the recording running now. Disabled with an explanation when not recording. Goes through `ctx.confirm`, showing the exact note and no password prompt.
- States: loading, empty home, unreadable sessions dir with "Try again", damaged or unreadable recordings named in warnings while the others still show, unfinished runs shown as Interrupted with an open duration, running runs shown as "still running, not final".
- Demo provider: writes a synthetic 4-recording store into a private temp dir (all verdicts, scores, a stock baseline mark, metrics, inventory changes, a one-sided sensor, an unterminated recording) and runs the same real query/compare code. It is labeled "Demo data" and removed on drop.
Real backend: everything the Results view does works against the real store (tests write real stores through SessionWriter). Demo-only: the synthetic data itself.
Missing or simulated:
- "Mark as baseline" can only mark the recording running now. There is no API to annotate a past recording.
- Only the first score appears in the table (all scores are in the hover and in the comparison).
- Tests that run without the recorder are not stored anywhere. `Paths::results_dir()` (`<data>/results`) is unused.

WHAT WORKS AGAINST THE REAL BACKEND VS DEMO ONLY
- Real: the Results store query and comparison; the Stability host probe (/proc, /sys), storage target check, adapter enumeration, the temperature probe, and the runner/GPU routing code paths (unit-tested with fakes).
- Demo or fake only: all test execution in tests and `--demo`. No real stress run was executed.

CHANGE REQUESTS (not done; files I do not own)
1. Recorder link: add a record-forwarding API (TestStarted/Progress/Finished into the live session). Today results reach a recording only if the recorder itself persists them; the view sends AppAction::Annotate notes while recording.
2. Recorder or app action: annotate or baseline-mark a past session, so Results can mark any listed recording.
3. Persist test results made without a recorder (use `Paths::results_dir`), or say so in the shell.
4. Global (shell/widgets): set `selectable_labels = false` for table rows in `widgets::VirtualTable::show`. Selectable label text swallows row clicks (Results works around it locally; any other view using row-click selection is affected).
5. TimeGraph: an x-axis label mode for run-relative time (currently RelativeToNow, so the right edge reads "now" in Results).
6. views/mod.rs needs no change; both views keep their names and ids.

SCREENSHOTS (<repo>/target/ui-shots/)
stability-dark.png, stability-light.png, stability-dark-tall.png, stability-light-tall.png
results-dark.png, results-light.png
results-compare-dark.png, results-compare-light.png, results-compare-dark-tall.png, results-compare-light-tall.png (comparison open, from the ignored `shots` test)
Both views went through at least two look-and-fix rounds (stability: wrapped presets, buried graphs, chip overlap, progress, graph sizes; results: column widths, compact selection bar, panel sizing, graph bucket/gap tuning, row click fix).