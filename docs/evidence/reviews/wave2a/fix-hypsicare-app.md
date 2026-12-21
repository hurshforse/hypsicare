hypsicare-app review fixes: all 10 findings and 6 spec gaps addressed. All five spec-gap items below are fixed except the recent-events/recorder-adapter/stub-views gap, which stays deferred. The pre-existing 3 s `gap_ms` floor makes the 24 h preset slightly different from the finding's example (see below).

Final status (only `crates/hypsicare-app` touched):
- `cargo fmt -p hypsicare-app --check` is clean.
- `cargo clippy -p hypsicare-app --all-targets -- -D warnings` is clean.
- `cargo test -p hypsicare-app` passed twice in a row. Each run was 106 lib + 2 cli + 1 glyphs + 12 review + 3 screenshot + 11 shell + 1 doctest (1 doctest ignored). That is 136 tests, 0 failed.
- Previous state was 98 lib + 11 shell + 3 screenshot + 1 glyphs + 1 hostile.
- I temporarily reverted the blocker fix and confirmed `the_sampler_token_outlives_the_start_job_and_dies_on_shutdown` fails without it. I did not do that for the other tests.

## Findings

**1. BLOCKER, sampler cancelled after start: fixed.**
- `Services` now owns `sampler_cancel` (a `CancelToken`). The start job uses it instead of the job's own token, and `shutdown()` cancels it.
- Test `services::tests::the_sampler_token_outlives_the_start_job_and_dies_on_shutdown` uses a `ProbeSource` that records the token it was started with, like the real sampler. It asserts the token is not cancelled after the start job is polled, and is cancelled by `shutdown()`.

**2. MAJOR, no staleness: fixed.**
- `Histories::set_clock(now, interval)` is called every pump. `Histories::latest()` now returns `NotSampled` ("waiting") when the newest sample is older than `max(3 x interval, 3 s)`. The detail text says "no new sample for N s; the sampler may have stalled".
- `TimeGraph` and `readout_text_until` draw and read a trailing `NoData` gap up to `x_range.1`, using the new `graph::segment_until`.
- `Services::sampler_stalled_ms()` plus a new red banner (`frame::stalled_banner`) show when no sample has arrived for more than twice the staleness limit.
- Tests:
  - `history::a_sample_older_than_three_intervals_is_not_shown_as_current`
  - `graph::the_stretch_after_the_newest_sample_is_a_trailing_gap`
  - `services::tests::a_stalled_sampler_is_reported_and_its_last_value_is_not_current`

**3. MAJOR, view contract: fixed.**
- `all_views()` now builds every view with a generic `boxed::<V: View + Default>()`, which calls `Box::<V>::default()`. The view-author doc is updated.
- Test `a_view_with_fields_is_constructed_through_default` registers a view with fields (including an `Async`). It does not fail on the old code, because the old failure was a compile error in `mod.rs` when a stub gained a field.

**4. MAJOR, long ranges drawn as all-gap: fixed.**
- New `Histories::window_info()` returns `Window { points, coarse }`. `Window::gap_ms()` raises the gap threshold to at least 1.5 minute-buckets when the points are one-minute buckets. The Overview sparklines and the detail graph use it.
- The false "read from the recording" text is replaced with an accurate one: beyond the newest ~50 min at 1 s, graphs show one-minute averages, and 24 h is kept in memory.
- Test `history::minute_buckets_are_continuous_not_isolated_dots` shows 1 run and 0 gaps with the new threshold. The old raw threshold gives more than 100 gaps.

**5. MAJOR, config overwritten with defaults: fixed.**
- `Settings::load` is lenient per key. An unreadable value falls back to the default for that key only, with a warning, and the key goes into `invalid_keys`.
- A file with a TOML syntax error, or one that cannot be read, sets `file_protected`. It is never overwritten, and `save` returns an error.
- `Settings::save` now merges into the current file contents. It writes only the 9 keys this crate owns (`KNOWN_KEYS`). A key whose value could not be read is not written back unless the user changed it. An option set back to `None` is removed. Unknown keys and sections (such as `[recorder]`), including ones another process wrote while the app runs, are kept.
- Tests:
  - state: `an_unreadable_value_falls_back_for_that_key_only_and_survives_a_save`, `a_file_that_is_not_toml_is_protected_and_refuses_to_save`, `saving_merges_keys_other_processes_wrote_since_the_load`
  - review: `starting_the_app_never_destroys_a_config_it_could_not_fully_read` (uses the P8 scenario: `high-contrast` theme, `welcome_dismissed`, `[recorder]` section; non-synthetic source) and `a_config_that_is_not_toml_is_never_overwritten`

**6. MAJOR, `--screenshot` panics on undrawable glyphs: fixed.**
- New `headless::harness_lenient` uses `allow_missing_glyphs()` (Tofu). `render_view` (the CLI path) uses it. `harness()` stays strict for the glyph tests.
- Test `screenshot_survives_process_names_no_bundled_font_can_draw` uses a top process named with CJK, emoji and a private-use character.

**7. MINOR, `--theme` persisted: fixed.**
- The override now lives only in `state.theme`. A new `AppInit.persist_settings` (set to false by `render_view`) means a screenshot never writes config. `set_theme` always updates `state.theme`.
- Tests: `the_theme_override_is_not_persisted` and `a_screenshot_run_leaves_the_users_config_byte_for_byte_alone`.

**8. MINOR, recorder refresh no-op: fixed.**
- `RecorderClient::refresher()` returns a `Refresher`. The refresh now runs inside the command job, after the command, so the cache is updated before the result is collected. The orphaned "recorder-refresh" job is gone.
- Test `a_recorder_command_refreshes_the_cache_so_toggling_alternates` gives calls == `["start","stop"]`, where the old code gave `["start","start"]`.

**9. MINOR, non-UTF-8 argv panic: fixed.**
- New `Cli::parse_os`. `main` uses `args_os`. `--home` and the screenshot output path may hold any bytes. Other values and flags that are not UTF-8 give the new `CliError::NotUnicode` or `UnknownFlag`.
- Test `cli::tests::non_utf8_arguments_are_errors_or_paths_never_panics`.

**10. MINOR, wording vs UI_DESIGN §4: fixed in code, tests changed to match.**
- Pill: `Not recording` plus an inline [Start recording] button; `Recording 01:23:45 · 12.4 MB · saved 3 s ago`; `Recorder unreachable`. Glyphs are ring, dot and half-dot per state. The unreachable menu and tooltip no longer claim "not running" and show the reason. Banner button is "Review previous run". Range shows `range: Live · 5 min`.
- The range combo got an accessible name (kittest's accessibility check demanded one).
- The demo fake recorder now reports "saved 3 s ago".
- Tests: `frame::tests::pill_wording_for_each_status` and `review::recorder_pill_uses_the_design_wording` (updated, not new); `banner_and_range_selector_use_the_design_wording` is new.

**11. MINOR, Stability badge: fixed.**
- The badge is now red while a running test has errors. After a finish it stays red for `VerifiedErrors` or amber for `ProblemsDetected` until the user opens Stability. `finished_badge()` merges runs: red beats amber, and a clean run leaves the badge alone.
- It is only written when the value changes, so a badge another view sets is no longer overwritten every frame.
- Test `app::tests::a_finished_run_with_findings_leaves_a_badge_that_a_clean_run_keeps` covers the merge function only. There is no harness test for the open-Stability-clears or no-clobber behaviour.

**12. MINOR, unknown metric reported "not present": fixed.**
- `SourceInfo` gains `collectors: usize` (7 for the live source, 1 for demo). `Histories::expect_collectors` is set from it. An unseen metric is `NotSampled` ("waiting") until every collector has delivered a batch. Only after that is it `NotPresent`. If the collector count is unknown (0), `NotPresent` is never claimed.
- Tests: `an_unseen_metric_is_waiting_until_every_collector_reported` and an updated `latest_keeps_the_reason_and_its_detail`.
- The metric ids hard-coded in the Overview match the collect crate names. RAPL ids are domain-dependent, so a machine whose package domain is not named `package-0` will show "waiting" or "not present" for CPU power. I did not change that.

## Spec gaps
- **Stub-view screenshot at 1280x720 in both themes: fixed.** Test `a_stub_view_renders_offscreen_in_both_themes_at_1280x720` (Processes; non-blank, accent colour present, background present).
- **Esc and Ctrl+. harness tests: fixed.** `escape_closes_a_confirmation_dialog_and_answers_no` and `ctrl_period_stops_every_running_test`.
- **Every data state through AccessKit: fixed.** `every_data_state_is_spelled_out_in_the_accessibility_tree` renders not present, unsupported, needs permission, `smartctl not available`, waiting, gap, asleep, read failed, plus a value. It asserts exactly one node per wording.
- **Navigation test: fixed.** `clicking_every_rail_item_shows_that_view_with_its_title` clicks all 19 items and checks `current_view` and a non-button node carrying the title. The rail scrolls at 720 px, so the test scrolls each item into view first.
- **Repaint cap: fixed.** New `repaint::RepaintGate`. Job completions and the recorder poller call `wake()`, which requests a repaint after the policy interval (33 ms / 100 ms / 250 ms) instead of `request_repaint()`. The shell sets the interval every frame through `Services::set_repaint_interval`.
  - Tests: `repaint::background_wakeups_respect_the_policy_interval_instead_of_repainting_at_once` and `jobs::a_finished_job_wakes_the_ui_through_the_rate_limited_gate`.
  - Input events still repaint immediately, and navigation still calls `request_repaint()`.
- **Recent-events source, recorder adapter, 18 stub views: deferred.** These are by design. `NoEventSource` still reports "unsupported" with the reason, and the recorder is still `UnreachableRecorder` in live mode.

## API changes
- `Jobs::set_repaint` now takes a `RepaintGate` (was `egui::Context`).
- `RecorderClient::new` now takes `Option<RepaintGate>` (was `Option<egui::Context>`).
- `SourceInfo` has a new field `collectors`, so struct-literal construction needs `..Default::default()`.
- `Settings` has two new `#[serde(skip)]` fields, `invalid_keys` and `file_protected`. `Settings::load` and `Settings::save` behave as described above.
- `Settings::theme` no longer receives the `--theme` override.
- New items:
  - `AppInit::persist_settings`, `AppState::persist_settings`
  - `Cli::parse_os`, `CliError::NotUnicode`
  - `Histories::{expect_collectors, set_clock, age_ms, max_age_ms, window_info}`, `history::Window`
  - `Services::{sampler_stalled_ms, set_repaint_interval}`
  - `RecorderClient::refresher`, `recorder::Refresher`
  - `graph::{segment_until, readout_text_until}`
  - `headless::harness_lenient`
  - `frame::{stalled_banner, stalled_text}`, `PillKind::glyph`
  - `app::finished_badge`
  - `state::KNOWN_KEYS`
- `Histories::latest` now applies staleness and the collector rule.

## Current public API overview
- `app`: `HypsicareApp` (shell, per-frame `show`), `AppInit`, `finished_badge`, `LOGO_PNG`.
- `cli`: `Cli` (`parse`, `parse_os`), `Mode`, `CliError`, `help_text`.
- `headless`: software-adapter harness (`harness`, `harness_lenient`, `settle`, `Shell`), `render_view`, `write_screenshot`, `software_setup`.
- `nav`: `ViewId` (19 views, `ALL`), `RailGroup`, `Badge`, `EvidenceTarget`, `ShortcutAction`.
- `state`: `AppState`, `Settings` (merge-safe load and save), `RangeSel`, `AppAction`, `ExportSelection`, `shortcut_action`, presets.
- `theme`: `Theme`, `Tokens` (UI_DESIGN tokens), `ThemeKind`, type scale and spacing.
- `repaint`: `RepaintPolicy`, `RepaintGate`, `FpsMeter`.
- `units`: formatters (`format_value`, `format_bytes`, `format_clock`, `format_age_ms`, ...) and `UnitPrefs`.
- `frame`: top bar, rail, previous-run banner, stalled banner, status bar, `recorder_pill`, `status_text`.
- `services`: `Services`, `ServiceParts`, `jobs` (`Jobs`, `Job`, `Async`), `source` (`DataSource`, `SamplerLink`, `LiveSource`), `demo` (`DemoSource`, `ManualClock`), `history` (`Histories`, `Window`), `recorder` (`RecorderLink`, `RecorderClient`, `FakeRecorder`, `UnreachableRecorder`), `testctl`.
- `widgets`: reading/state vocabulary, verdict and confidence chips, `TimeGraph`, `MetricCard`, `VirtualTable`, `confirm_dialog`, `Toasts`, glyphs.
- `views`: `View` trait, `ViewCtx`, `all_views`, `placeholder`, `OverviewView`, 18 stub views.

## Remaining limitations
- Staleness uses one rule for every metric: `max(3 x interval, 3 s)`. A collector that legitimately samples more slowly than the interval would show "waiting".
- `Settings`: a key the user changes through code that bypasses the `set_*` helpers is treated as unchanged if it equals the default, so the file's unreadable value stays.
- The rail scrolls at 720 px height (the 19 items plus group headings do not all fit).
- The screenshots show a boxed placeholder for glyphs no bundled font has. They do not render CJK.

## Screenshots
- `<repo>/target/ui-shots/overview-dark.png`
- `<repo>/target/ui-shots/overview-light.png`
- Both were generated with the real `--screenshot` CLI with DISPLAY and WAYLAND_DISPLAY unset, at 1280x720. I viewed both and saw no overlap, clipping or contrast problems.

## Change requests for other crates
None. `hypsicare-collect` already exposes the collector name on `Batch`, which the staleness fix relies on.