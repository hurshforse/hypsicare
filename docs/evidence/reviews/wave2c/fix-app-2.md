GUI review pass 2 is committed as 0183a39. It touches crates/hypsicare-app only; the other engineers' uncommitted files were left alone.

Checks: `cargo fmt -p hypsicare-app --check`, `cargo clippy -p hypsicare-app --all-targets -- -D warnings` and `cargo test -p hypsicare-app --no-fail-fast` are green. The test run counts 645 passed, 0 failed. The new regression tests are in the new tests/review_gui2.rs (13 integration tests) plus unit tests next to the code.

Screenshots are in <repo>/target/ui-shots/ as `r2-*`. Network, storage, moose-bench, devices, board, export and overview were rendered at 1100x700 in both themes, and overview also at 1280x720. I looked at the moose-bench (both themes), devices (dark), export (light) and earlier network, storage and board renders. The rest were rendered but not individually inspected.

The disk filled up during the work (the shared target volume reached 100%). I deleted only my own target dir and rebuilt it with `CARGO_PROFILE_DEV_DEBUG=0`.

## Findings

1. **Shared 3-worker pool starved by long jobs: fixed.**
   - `Services` now has a second pool, `slow_jobs` (4 workers, `SLOW_WORKERS`). The query pool `jobs` stays for quick view loads and recorder commands.
   - Moved to the slow pool:
     - storage unlock, self-test and self-test poll
     - the services action
     - the settings login change and login-state read
     - the AI dry run
     - the export write
     - every test start (Stability, OS stability, the Network runner)
   - The Network guided and throughput tests already ran on the shared test runner (pass 1), so they were never on the pool. That part of the finding was stale.
   - Tests: `work_that_blocks_for_minutes_cannot_starve_view_loads_and_recorder_commands` blocks every slow worker and checks a query-pool job still completes. `starting_tests_runs_on_the_slow_pool_not_the_query_pool` checks the slow pool's spawn counter rises on a test start.

2. **Stat calls on the UI thread in Export: fixed.**
   - `resolve_folders` runs in the export-folders job and drops Documents and Downloads if they don't exist. `Folders::base()` and `destination_card` no longer call `is_dir`.
   - Test: `only_folders_that_exist_survive_resolving_and_base_never_stats`.

3. **Export preview said "including ones recorded later": fixed.**
   - Added `export_scope_sentence`, which says "every recording stored now" and is used by the demo preview. Grants keep the old wording.
   - The real export's wording ("Everything retained: N session(s)") was already correct.
   - Tests: the unit test `an_export_is_a_snapshot_but_a_grant_covers_later_recordings` and the integration test `the_export_preview_never_promises_recordings_made_later`.

4. **Overview brush became the Export/AI range: fixed.**
   - Overview now writes `state.live_brush`, a new field that Export, AI access and `Collected::from_state` never read. `time_selection` is only set from stored recordings (Timeline, Previous run, Incident).
   - Tests: the unit test `a_live_brush_is_not_collected_as_a_range` and the integration test `a_brush_on_the_live_overview_graph_is_not_the_range_of_an_export`. The existing "Show on timeline" test now sets `live_brush`.

5. **"Add note…" posted the literal "Note": fixed.**
   - The pill opens a modal with a text field, length-limited to 280 characters. `clean_note` removes control and text-reordering characters, flattens line breaks, collapses whitespace, and refuses an empty note.
   - Tests: `add_note_asks_for_the_text_and_posts_exactly_that_text`, `cancelling_the_note_dialog_posts_nothing`, and the unit test `a_typed_note_is_cleaned_and_an_empty_one_is_refused`.

6. **Layout at 1100x700: fixed, with one fallback.**
   - Network: the number of interface-card columns now follows the width (`columns_for`, minimum card width 340).
   - Storage: the description column takes whatever width the fixed columns leave (`description_width`), and the table scrolls sideways as a fallback.
   - Moose Bench: it used a nested `egui::Panel::right`, which is placed against the whole window and ignores the parent's margins, so it covered the HUD strip. It now uses two explicit rects (`split_columns`). I also fixed three smaller things:
     - the result card now wraps;
     - the HUD sub-rows wrap;
     - the adapter line is split in two, because a non-wrapping state label at the end of a long line widened the whole page.
   - Devices: `VirtualTable` now scales its initial column widths to fit the available width (`width_scale`, floor 0.5). All eight columns are visible, with truncated text.
   - Board: no clipping was visible in my renders. The only overflow I found was the PCIe AER device-name column pushing its card about 11 px past the edge; it now truncates.
   - Rail: Settings is in its own bottom panel under a separator, so it stays visible at any height.
   - Tests: unit tests `cards_drop_to_fewer_columns_instead_of_overlapping`, `the_description_column_takes_what_the_fixed_columns_leave`, `columns_are_narrowed_to_fit_a_narrow_area_and_never_widened` and `the_scene_and_the_settings_column_never_overlap`. Integration tests `moose_bench_fits_its_column_at_the_minimum_window_size` and `settings_stays_on_screen_in_a_short_window_and_has_no_empty_heading`.
   - There is no automated check for the Network, Storage, Devices or Board layouts beyond the unit tests; those were checked on the screenshots only.

7. **Assertion-free test in view_previous_run.rs: removed.** It could not fail, and the adapter has its own unit tests.

8. **Stale storage target check on Start: fixed.**
   - `check_is_current` accepts a check only if its path and mode match the plan's current target. Otherwise Start re-checks and keeps waiting. A job error ends the wait instead of looping.
   - Test: `a_target_check_counts_only_for_the_path_and_mode_it_was_made_for`. It tests the predicate, not the full Start, navigate away, come back sequence.

## Spec gaps

- **Rail separator and empty Settings heading: done.** Covered by the rail test above.
- **Rail badges only after a visit: done.**
  - New `View::background_tick` and a `BadgeProbe` helper. Services refreshes every 60 s; Devices and OS stability every 300 s. The probes run on the slow pool, and a failed read leaves the badge as it was.
  - The screenshots now show the badges (Devices 7, Services 2, OS stability dot) while another view is open.
  - Test: `rail_badges_of_hidden_views_fill_in_without_visiting_them`.
- **Add note with text entry: done** (finding 5).
- **Global search wired only to Processes: rejected.** The other searchable views (Services, Devices, Events, Hardware) have their own filter fields, and Ctrl+F focuses them. Pass 1 also hides the top-bar box where it would do nothing.
- **Unreachable pill with no action: done.** The menu now has "Try again" and "Start recording". Test: `an_unreachable_recorder_offers_try_again_and_start_recording`.
- **Overview longer ranges read from the recording: deferred.** Ranges are limited to in-memory histories (24 h, 1-minute averages beyond about 50 min).
- **Second range selector on Overview: done.** Removed. Overview now only says the range is set in the top bar.
- **Per-process network on Processes: deferred.** It needs eBPF or root.
- **Hardware Unlock not wired in real mode: already fixed in pass 1.** It runs the packaged helper through pkexec when the helper and pkexec are installed, and otherwise shows the exact command to run in a terminal. The GPU driver block's "package and available update" and "last driver reset" stay as labelled unsupported states.
- **Stability temperature limit and the elapsed clock:**
  - The CPU-only, off-by-default limit was already fixed (default 90 °C, applied to CPU, RAM, GPU and VRAM tests, unit-tested in model.rs).
  - The lane clock now starts at the run's `Started` event instead of the first progress event. Test: `a_lane_counts_from_the_run_start_not_from_its_first_progress_event`.
- **"Start recording too" race: fixed.**
  - Tests now wait up to 10 s for the recorder to report Recording before they start. If the recorder is unreachable or times out, they start anyway and a toast says they are not on the timeline.
  - Tests: `tests_start_only_once_the_recorder_records_so_test_started_is_not_lost` and `an_unreachable_recorder_does_not_hold_the_tests_back_and_the_user_is_told`.
- **Moose Bench headless and screenshot paths and live-render verification in CI: deferred.** They still show the labelled still. There is no GPU or window in CI.
- **Storage polling every 10 s only while visible: kept by design.**
- **Devices "Apply" always disabled in real mode: deferred.** The helper has no verb for it.
- **Network guided and throughput tests not in the tests chip or Stop all: already fixed.** They run as prebuilt tests on the shared runner, so the chip and Stop all cover them. Per-process bandwidth stays a state label.
- **Timeline evidence links:** an evidence link without a recording now selects a recording that covers the range, and a warning says when no recording covers it. There is still no live in-memory timeline without a recording. Test: `an_evidence_range_no_recording_covers_is_said_so`.
- **Previous run "Unfinished tests" depending on lost `TestStarted` records: fixed through the recorder-first start above.** A user who does not tick "Start recording too" still gets no records, by design.
- **AI access:**
  - "Current view" still means the export selection, not the screen.
  - Single events cannot be granted; they widen to the range and filter.
  - The remote token and tunnel flow stays print-only and untested.
- **Export folder chooser: done.** The app has no native dialog, so I added an in-app "Choose folder…" modal that lists sub-folders through a job, with Up and "Use this folder". Tests: `the_export_has_a_folder_chooser` and the unit test `the_chooser_lists_visible_sub_folders_and_falls_back_to_the_nearest_existing_parent`. The preview wording is fixed (finding 3).
- **Settings notices file name: already fixed in pass 1.** The code, packaging and Cargo metadata all use `THIRD-PARTY-NOTICES.md`, and a unit test asserts it.
- **First-run capability summary listing "waiting": rejected.** "Waiting" is shown only until the first sample arrives, about one sampling interval. After that each entry reads detected or unavailable with its reason. I did not add a static pre-sample probe.

## Remaining known limitations of the GUI (for the release report)

- Overview ranges beyond about 50 min are 1-minute averages from memory, at most 24 h; nothing is read from recordings.
- There is no live timeline without a recording.
- Per-process network is unsupported; the Network view shows per-process bandwidth only as a state label.
- Devices "Apply" is disabled on a real machine because the helper has no verb for it; the demo only simulates it.
- GPU driver package, available update and last driver reset are not available.
- Moose Bench shows a labelled still in headless and screenshot runs, and CI has no live GPU render check.
- The global top-bar search works only on Processes; the other views have their own filters.
- AI access:
  - "Current view" means the export selection.
  - Single events cannot be granted.
  - The remote token and tunnel flow is print-only and untested.
- Export has no native folder dialog, only the in-app chooser.
- Hardware Unlock needs the packaged helper and pkexec.
- Rail badges for Devices and OS stability refresh at most every 5 minutes, and Services every minute, and only when not visited; nothing runs while the app is closed.
- The note dialog posts to the recorder only. With the recorder unreachable the note fails with a toast.
- Moose Bench at the minimum window size fits but is dense. The Devices table truncates text at that size.
- There is no automated layout check for Network, Storage, Devices and Board at 1100x700 beyond the unit tests; they were verified on the screenshots only.
- Storage self-test progress polls every 10 s, only while the view is visible.
- Many test binaries are large (about 700 MB each with debug info). The shared volume reached 100% during this work, so use `CARGO_PROFILE_DEV_DEBUG=0` for routine runs.