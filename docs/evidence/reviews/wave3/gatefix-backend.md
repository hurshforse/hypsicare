All 12 findings are handled: 10 fixed, none rejected, and parts of 2 deferred as known limitations. fmt --check and clippy -D warnings (all targets) are clean for gpu, engines, net, store and mcp. `cargo check --workspace --all-targets` compiles, including the app's uncommitted changes. Tests for the five touched crates ran twice (613 passed, 0 failed); analyze, report and recorder also pass.

I did not run the new tests against the old code. For each I reasoned that it fails without the fix.

Commits: 9eb4f69 (gpu and engines), c442358 (net), 4eb4360 (store and mcp), fae80c6 (clippy follow-up). I did not touch hypsicare-app or the untracked reviewer scratch files.

**1. Blocker: Moose Bench Stress has no thermal stop and no time limit. Fixed.**
- `MooseBench::spec_for` now sets `stop.max_temp_c = DEFAULT_TEMP_LIMIT_C` (90 C) on every spec. Stress specs also get `stop.max_duration = DEFAULT_STRESS_MAX_DURATION` (1 h), which the existing stress deadline already honours.
- The run enforces the limit itself from its own GPU sensor (`gpu.temp_c`). The app already calls `enable_default_telemetry()`, so the guard holds on the prebuilt-test path (`start_test` -> `runner.start`) without any app change.
- On a trip the loop drains and the verdict is `Interrupted` with a "temperature limit exceeded" reason.
- A stress run with no readable GPU temperature gets a note saying the limit was not enforced.
- Tests (gpu `tests/bench.rs`): the spec carries the limit and the cap; a 97 C sensor stops a stress run with no duration limit; a cool sensor does not trip it; the no-sensor note appears.

**2. Major: VRAM reports a stopped run as a pass. Fixed.**
- `Run::complete` is set only when every pass, pattern, copy, texture and round-trip phase ran. A stop that fires after the first pattern is now `Interrupted`.
- The coverage note and a "stopped early" note say what did not run. `phases()` emits "stopped", not "done", in that case.
- The duration check between passes only runs when another pass follows.
- Test: `a_stop_after_the_first_pattern_is_interrupted_not_a_pass`, for both `duration_limit` and `max_duration`.

**3. Major: buffered double-read compares cache with cache. Fixed.**
- After `posix_fadvise(DONTNEED)` the engine checks residency without device I/O, using `preadv2` with `RWF_NOWAIT` on up to 16 sampled pages (`ReadOnlyTarget::residency`).
- A window whose pages are still cached, or whose residency cannot be checked, is not counted as covered.
- If nothing was device-verified the result is `Unsupported`. If only some windows were, it is `Interrupted` with an explicit reason. The coverage note now says "read twice from the device".
- Test: `buffered_double_read_of_cached_pages_is_not_a_device_verification`. I did not test the successful-eviction path on a real disk.

**4. Major: CPU stress blames the wrong core. Fixed.**
- Unpinned workers now print "core unknown (unpinned; last seen on cpu N, approximate)", and the result gets a note when that happened.
- Workers are pinned automatically when there is at least one per allowed CPU. The `pin` field keeps its type, so the app compiles unchanged.
- Test: `unpinned_workers_never_claim_an_exact_core_and_pinned_ones_do`.

**5. Major: the "independent" CPU reference is the same code on the supervisor core. Fixed, with a limit.**
- The reference now runs on three threads pinned to different cores: two that must agree, and a third that decides by majority.
- The dissenting core is named in the reported mismatch, and the cores used are recorded in the result notes.
- If more than half of the workers (at least 2) disagree with the reference, a note says the reference is suspect and names the cores it ran on.
- The docs in `stress.rs` and `kernels.rs` no longer claim the reference is independent. Only the Lucas-Lehmer, NTT and FFT kernels carry intrinsic checks.
- Tests: a faulty reference core is named and no healthy worker is blamed; a reference wrong on every core is called suspect. The first needs at least 3 allowed CPUs and the second at least 2; both return early on fewer.
- Deferred: SHA-256, CRC, IntMix and FpMatrix still have no compiled-in known answers. A fault shared by all reference cores yields the "reference is suspect" note rather than a naming of the faulty core. I did not add known answers because the KATs cover only fixed test sizes.

**6. Major: results saved without a recording are invisible to Export and MCP. Fixed in my crates; one app change requested (see below).**
- New `Store::with_saved_results(paths)` and `Store::with_overlay(dir)` in hypsicare-store. They list and read `<data>/results` like recorded sessions. New sessions are never created there, and a retention sweep never touches them.
- hypsicare-mcp now opens its store with `with_saved_results`, so MCP tools and baseline marks see saved results.
- Tests: store `an_overlay_of_saved_results_is_listed_and_read_but_never_swept`. MCP `tests/saved_results.rs` writes a result outside a recording and checks `list_test_results`, `list_sessions` and the report preview counts. It also confirms the recorded-only store is what hid the result.

**7. Minor: StorageIo with zero work completes as a pass. Fixed.** A run that read nothing and had no read errors now ends `Interrupted`. Test: `io_with_no_time_to_read_anything_is_not_a_completed_run`.

**8. Minor: failed reads counted in throughput, IOPS and latency. Fixed.** Only successful reads count; if every read fails there are no scores. I added `StorageIo::with_read_error_hook` for the test. Test: `io_failed_reads_are_not_measurements`.

**9. Minor: injection that never fires passes. Fixed everywhere.**
- `RunCtx::finish` now returns `Failed` when injection was configured but never fired. That covers the RAM, CPU and storage engines. GPU compute got the same rule.
- Tests: `injection_that_never_fires_fails_the_run_in_every_engine` (verify as representative) and compute `injection_that_never_fires_is_a_failure`.

**10. Minor: GPU params accept misspelt keys and ungated simulation hooks. Fixed for VramParams and ComputeParams.**
- Both now use `deny_unknown_fields`, with `inject_fault` stripped before parsing (a shared strict parser in `util.rs`).
- `simulate_alloc_failure_after_chunks` and `simulate_dropped_dispatch_after` now need the fault-injection gate and mark the result with the FAULT INJECTION note.
- Deferred: `BenchConfig` is not made strict. The finding did not name it, and the app serialises it.
- Tests: misspelt key refused, ungated hook refused, gated hook marked. One in vram, one in compute.

**11. Minor: local send errors counted as network loss. Fixed.**
- A probe that failed to send (`ProbeResult::Error`) is now neither sent nor lost. It is left out of the samples and counted in the new `SeriesOutcome.unsent`; error texts carry counts such as "(x40)".
- `Unreachable` probes stay in the samples as lost, because they can be an ICMP unreachable from the network. The conclusion now words them separately.
- `conclude` states local errors in the summary. When local errors explain every lost probe, the summary blames this machine's routing, VPN or firewall rather than the ISP, and confidence drops to `Uncertain`.
- A series that sent nothing now produces a `net.guided.probe_local_errors` finding instead of "no fault observed".
- Tests are in probe.rs and conclude.rs.

**12. Minor: 80 probes and a real 5% loss link. Fixed.**
- Loss conclusions now state the resolution: one lost probe is 100/n percent. They also give the chance that a link truly losing 5% still looks below the threshold at this sample size. For 80 probes that is 43%, checked against a binomial computed in log space.
- Lost probes are never worded as "everything answered". Loss between 0 and 1%, or exactly 1%, says "Nearly everything probed answered, but not all (N of M lost)".
- The minor-loss notice is also emitted as a separate finding when a latency or jitter finding is the primary one.

**Cross-tree change requests (hypsicare-app)**
1. `crates/hypsicare-app/src/views/scope.rs:321` (`StoreShare::store`) and `:718` should use `Store::with_saved_results(&self.paths)` instead of `Store::new(&self.paths)`. That makes Export "Everything retained" include saved results. Optional but consistent: the same one-word change in `incident.rs:58`, `timeline.rs:93`, `previous_run.rs:176` and `services/long_range.rs`, wherever the view should show saved results. The Results provider already merges them itself.
2. Optional UI polish: the Moose settings and confirm text could show the new default temperature limit (`hypsicare_gpu::bench::DEFAULT_TEMP_LIMIT_C`) and time cap, and `moose_bench.rs:220` still says "Runs until you press Stop". The run now ends at the cap (1 h) or at the temperature limit.
3. Behaviour note for the app's Moose Bench specs: the runner also applies `stop.max_temp_c` against the CPU hwmon probe. For a GPU test that is an extra, conservative stop, not a substitute for the GPU guard.

**Other behaviour changes and notes**
- Stress workers are now pinned by default when one worker per allowed CPU runs. A worker pinned to a core that is busy elsewhere can starve for a short planned duration, and that is reported as "core not tested". I raised `stress_each_kernel_alone` from 150 ms to 500 ms. It had failed once under the colleague's parallel build, and I could not reproduce it afterwards.
- Engine tests that rely on a default `direct=true` read of a freshly written file would now yield `Unsupported` on a filesystem that refuses O_DIRECT. This machine's tmpfs accepts it, so all pass here.
- The untracked `crates/hypsicare-analyze/tests/zz_gate_scratch.rs` and the `docs/evidence/reviews/wave3/` files are reviewer artefacts, left alone.