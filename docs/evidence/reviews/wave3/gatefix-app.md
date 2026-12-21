All five findings fixed in hypsicare-app and committed as 2177acf. Nothing rejected or deferred. fmt --check and clippy -D warnings are clean. `cargo test -p hypsicare-app` passed twice (408 unit tests, all integration tests), with one exception noted below.

**1. Stop all (major) — fixed.**
- Root cause: Stop all only touched runs already in `running`. Start jobs still in flight handed their tests to the runner afterwards.
- Fix, in `services/testctl.rs`: `TestsClient` keeps a stop-all epoch and a count of in-flight start jobs. A new `StartGuard`, from `TestsClient::start_guard()`, snapshots the epoch and holds the in-flight count until it is dropped.
- `start_all` and `start_prebuilt` check the guard before each `ctrl.start` and `start_test`. If Stop all came later, the spec is skipped, or the run id that came back is stopped at once.
- `views/moose_bench.rs`: the "moose-start" job holds a guard. It checks before `prepare`, before `start_test`, and after `start_test`.
- `starting()` is now true while any guard is alive. `frame.rs` `tests_chip` shows "starting tests…" with the Stop all entry while a start is pending, and Stop all still works.
- Tests: `stop_all_cancels_tests_whose_start_is_pending`, `a_start_after_stop_all_is_not_cancelled`, `a_start_guard_keeps_starting_true_until_dropped_and_sees_stop_all`.
- One user-visible effect: a start cancelled by Stop all reports "stopped before the test started" through the normal start-error toast, so a "could not start" toast follows the user's own Stop all.
- Not tested: the top-bar chip rendering and the Moose "moose-start" job paths. They rely on `starting()` and the guard, which the tests above cover.

**2. Confirm dialog leaves out RAM/VRAM amounts (major) — fixed.**
- New `model::memory_lines(spec, env)`, called from `open_confirm`. Each RAM spec gets a line like "locks up to X (P % of the Y available; Z kept free)". It says "fills" instead of "locks" when mlock is off. A VRAM spec gets "takes up to N of video memory".
- If the host did not report available memory, the line says it is unknown instead of guessing.
- Test: `the_confirmation_names_the_memory_a_test_will_take`.

**3. Idle text contradicted Results (minor) — fixed.** The text now reads "…kept in Results; with a recording running, the sensor readings around them are kept too." I added no separate test for this wording.

**4. Quick check oversubscribed the CPU (minor) — fixed.**
- New `cpu_workers` and `ram_workers` in `model.rs`. When no thread count is pinned (neither the plan nor the settings) and RAM runs too, CPU stress gets the logical CPUs minus the RAM workers, with a minimum of 1. The default plan is now 8+8 on 16 CPUs, so the estimate reads "16 of 16 threads". A thread count the user or the settings chose is kept as is.
- Test: `cpu_and_ram_together_never_ask_for_more_threads_than_the_machine_has`.
- Existing assertions I updated, because they encoded the old oversubscription:
  - `the_estimate_line_has_the_design_wording…` now expects "16 of 16 threads".
  - `tests/view_stability.rs` now expects "16 of 16 threads, 5.5 GiB RAM". The RAM figure drops from 6.0 because CPU stress now has fewer threads.
  - `the_quick_check_matches_the_engine_preset` now treats CPU stress workers as a deliberate difference (the engine preset gives it all logical CPUs). All other kinds still compare equal.

**5. Headless Moose Bench "not present" (minor) — fixed.** `NoGpuBackend::adapter` in `views/moose_bench/real.rs` now returns `Missing::unsupported`, matching the Run panel. The test `without_a_device_every_run_is_refused_with_the_reason` now asserts the kind is `Unsupported`.

**Cross-tree change request (not blocking):** the engine preset `Preset::QuickCheck` in `hypsicare-engines` gives CPU stress all logical CPUs on top of the RAM workers, which is the same oversubscription I fixed in the app. `RunnerConfig.max_total_workers` is `None` by default, so the runner also never caps the total. Consider fixing the preset there, or defaulting `max_total_workers` to `logical_cpus`.

**Test note:** in my first full run, `tests/review_gui2.rs::the_export_has_a_folder_chooser` failed once. It passed in every later run, alone and in the full suite. The failure was in the export view's folder chooser, which I did not touch, so I treat it as a flake. I did not investigate its cause.