REPORT: hypsicare-analyze review fixes. Only crates/hypsicare-analyze was touched. No other crate uses hypsicare_analyze yet, so the API changes below break no caller in the tree.

FINAL STATE (CARGO_TARGET_DIR=target/agents/hypsicare-analyze, -p hypsicare-analyze only)
- `cargo fmt --check` clean.
- `cargo clippy --all-targets -- -D warnings` clean.
- `cargo test` green on two consecutive runs: 102 tests (26 lib unit, 1 bucketing, 10 compare, 22 incident, 2 params, 18 previous_run, 8 query, 8 scope, 2 structure, 5 timeline).
- I did not check that the new regression tests fail without their fixes (no revert-and-rerun).

FINDINGS

1. BLOCKER, untrusted log text promoted to Verified: fixed.
   - New `trust.rs` has `kernel_attributed(e)`, true only for `EventSource::Kernel` and `EventSource::Hardware`.
   - `incident/rules.rs`: text-only matches (Xid, panic, oops, I/O error) are accepted only from kernel-attributed events. Any other source keeps a classifier tag as a hint, forced to Uncertain.
   - `previous_run/classify.rs::crash_evidence` has the same source rule.
   - compare reuses `classify_event`, so it is covered too.
   - Tests: `rules::user_controlled_text_is_never_verified`, `classify::user_controlled_sources_never_count_as_crash_evidence`, `previous_run::user_program_text_is_not_a_kernel_panic`, `incident::user_controlled_log_text_is_never_a_verified_finding`. They cover Journal, File, Recorder (annotations), Test and Network sources.

2. MAJOR, non-fatal warnings became Verified crash: fixed.
   - Crash evidence now accepts only:
     - kernel panic or oops;
     - hard lockup, soft lockup or RCU stall (hung-task text is excluded);
     - softdog / iTCO / "reboot in" style watchdog resets (unit watchdogs and clocksource watchdogs are excluded);
     - a fatal MCE by message text;
     - a pstore record with reason Panic, Oops or Emergency whose time is not before the analysed boot start (new `pstore_crash_evidence(e, boot_start_ms)`).
   - Same-boot proof outranks the crash branch. `classify_ending` computes `linux_kept_running` first; if true, crash kinds are cleared and the reason is stated.
   - Tests: the unit tests in classify.rs, `non_fatal_warnings_are_not_crash_evidence` (unit watchdog, hung task, clocksource, corrected MCE with the exact source and severity sysmgmt emits), `pstore_records_count_only_for_panic_reasons`, `the_same_boot_continuing_outranks_a_logged_lockup`.
   - Stale pstore: only the time check in the unit test covers it. The integration tests cannot reach a record older than the next-boot window.

3. MAJOR, corrected MCE as FatalMachineCheck: fixed.
   - Fatality now comes from message text ("fatal", "processor context corrupt"), never from severity.
   - The incident rule is stricter than before. A non-fatal MCE stays Suspected; "uncorrect" in the text also counts as Verified.
   - Tests: the File/Critical corrected-line case in the classify and previous_run tests, and `rules::machine_check_fatality_comes_from_the_message_not_the_severity`.

4. MAJOR, CurrentView leaks: fixed.
   - Tests under a view are shown only if the whole run lies inside it. Others are counted in the new `TestsResult::withheld`.
   - `boot_spans` clips start and end to the view and carries a new `end_visible` flag.
   - `list_boots` omits boots outside the view and uses the new `BootEnd::NotVisible`.
   - `SessionSummary.boot_ids` is filtered by visible span.
   - `state`, `recovery` and `provenance.at` are withheld (`None`) unless the last record lies inside the view.
   - `last_record_ms` is `None` rather than a synthetic time. The span end is clipped.
   - Gap times are clipped to the view.
   - Tests in `tests/scope.rs`: `a_view_does_not_leak_a_test_that_straddles_its_edge`, `a_view_does_not_leak_boots_or_timestamps_outside_its_range`, `gaps_crossing_the_edge_are_clipped_and_the_timeline_shows_no_outside_test`. They use a two-boot session with a test straddling the edge.

5. MAJOR, compare treats a user stop as instability and shows missing counts as 0: fixed.
   - Only VerifiedErrors and ProblemsDetected rank as worse verdicts. An Interrupted, Failed, Unsupported or unknown side goes to `not_like_for_like` and the verdict becomes NotComparable.
   - `ErrorComparison` counts are `Option<u64>`. A session side sums the mismatches of its tests (`*_tests` gives the number of test runs summed). A session with no tests gives `None` plus a `missing` entry.
   - Tests: `a_user_stop_or_a_broken_test_is_not_an_instability_signal`, `session_error_counts_sum_recorded_tests_and_are_missing_not_zero`.

6. MAJOR, dependency on hypsicare-inventory: fixed.
   - New data-only `inventory` module: `check_snapshot`, `diff`, `Change`, `ChangeKind`, `ChangeClass`, `VOLATILE_FIELDS`. It is a JSON port of the inventory diff logic with identical semantics.
   - `hypsicare-inventory` is now a dev-dependency only, for test fixtures.
   - `cargo tree -e normal` shows zero inventory.
   - Tests: 4 unit tests in `inventory.rs`, plus `tests/structure.rs`. The structure test asserts the manifest links only core and store among workspace crates, and that the sources never name std::process, Command::, RealCommandRunner or SysRoot.

7. MINOR, StoreJournal counted as the system journal: fixed.
   - `JournalSource::is_system_journal()` is a new trait method with default `true`. `StoreJournal` returns `false`, and only a system journal counts as journal availability.
   - Test: `the_recorders_own_events_do_not_count_as_a_journal` (confidence stays Uncertain and equals the no-journal case).

8. MINOR, incident edge cases: fixed.
   - `incident_ms` outside the boot range now returns `InvalidRequest`. Test: `an_incident_time_outside_the_recorded_boot_is_rejected`, with i64::MIN, i64::MAX and a time 1 h before the boot.
   - Only `test-verified-errors` and `test-problems` map to the "fault reproduced by a test" hypothesis. Test: `unfinished_and_broken_tests_are_not_a_fault_reproduced_by_a_test`.
   - A live session gets no default incident point, no interruption caveats and no "why it ended" headline. It has a "still running" headline and a `missing` note. Test: `a_live_session_is_not_called_interrupted`.

SPEC GAPS

- Voltage sag, memory and VRAM exhaustion: implemented.
  - Voltage sag is a ≥5% dip against the baseline. It is Uncertain, and core/DVFS rails (vcore, core, vid, vddgfx, gpu) are excluded and listed under `excluded`.
  - RAM ≥95%, swap ≥90% and VRAM ≥97% are Suspected and mention a rising trend.
  - Test: `voltage_sag_exhaustion_and_network_dropouts_are_findings_with_next_tests`.
- Metrics against earlier sessions: implemented as `earlier_boot_shifts`.
  - It compares against per-boot medians of the last 2 h of up to 4 earlier boots, and needs 3 or more boots with the metric. Fewer are reported under `missing`.
  - `MetricShift.basis` is `ShiftBasis::{BaselineWindow, EarlierBoots{boots}}`.
  - Test: `metric_levels_are_compared_with_earlier_boots`.
- Network, LinkDown, PCIe, process crash, unit failure, Moose Bench stress with transitions, offline memtest: implemented in `suggest.rs`. New suggestion ids:
  - `net_guided.probe` (NetGuided, no destination so no external traffic) for LinkDown and for carrier-loss metrics (`network-dropout.<if>`).
  - `gpu_stress.transitions` (GpuStress, Moose Bench with load/idle transitions) for Xid, GPU reset and PCIe errors.
  - `ram.coverage` (RAM test at 80% of available for 4 passes) for memory errors.
  - `os_responsiveness.probe` for failed units.
  - `ram.pattern` and `cpu_stress.per_core` for process crashes.
  - New `OfflineGuidance` list on the report (`memtest.offline`), added for machine-check, memory, panic, lockup, watchdog and RAM-test-error findings.
  - Weak kinds (link down, process crash, unit failed, corrected PCIe) still get their follow-up unless the finding is routine.
  - Tests: `suggestions_cover_pcie_links_crashes_memory_and_offline_testing`, `gpu_and_network_suggestions_decode_into_the_engines_own_types`.
- Service changes: unit-failed transitions become `unit-failed.<unit>` findings. Other changes become one Uncertain `service-changes` finding with evidence origins. Names are sanitised for ids. Test: `service_changes_become_findings_and_hostile_unit_names_are_sanitised`.
- Vram and GpuCompute params not checked: fixed.
  - `hypsicare-gpu` and `hypsicare-net` are dev-dependencies. BenchConfig is decoded and `validate()`d, GuidedConfig goes through `NetGuidedTest::from_spec`, and VramParams and ComputeParams must round-trip every key, because those types do not reject unknown keys.
  - `OsResponsiveness` has no engine in the tree, so its `{}` params are not checked.
- previous_run real journal adapter: NOT done. A real adapter has to run commands or read system paths, and MCP links this crate. It belongs in another crate (see change requests). Limitation: without an injected system `JournalSource`, previous-boot logs are "not queried" and confidence is capped at Uncertain.
- compare baseline and inventory alignment: implemented.
  - Baseline marks are annotations starting `baseline:`. `baseline:stock` marks user-restored stock settings.
  - New API: `baseline_marks(q, session)`, `find_stock_baseline(q, candidate)` and `CompareReport.baseline_mark`. The statement notes a marked baseline.
  - Tests of a test run use `SnapshotPick::AtOrBefore{ms}`, the snapshot in force at the test start, instead of first-vs-last of the session.
  - Tests: `stock_baseline_marks_are_found_and_reported`, `tests_in_one_session_are_compared_with_the_inventory_in_force_when_each_started`.
- Realistic scenario tests: added the real sysmgmt source/severity/tag combinations (corrected MCE as File/Critical, hung task, unit watchdog, clocksource watchdog, pstore Reboot). Multi-boot and straddling-test scope tests were added as listed under finding 4.

PUBLIC API (current overview)
- `query`:
  - `Query`: `list_sessions`, `list_boots`, `session`, `inventory_diff`, and earlier/later sessions.
  - `SessionQuery`: `summary`, `boot_spans`, `catalogue`, `series`, `events`, `collect_events`, `tests`, `gaps`, `service_changes`, `inventory`, `state`.
  - Types: `SessionSummary`, `BootSummary`, `BootEnd`, `BootSpan`, `TestEntry`, `TestsResult`, `InventoryEntry`, `InventoryDiff`, `SnapshotPick`.
- `scope`: `Scope` (CurrentView, Session, All) enforced on requests and results.
- `timeline`: `build_timeline`, `TimelineRequest`, lanes.
- `previous_run`:
  - `build_previous_run`, `PreviousRunRequest`, `PreviousRunReport`, `EndingClass`, `CrashEvidenceKind`.
  - `crash_evidence`, `pstore_crash_evidence`, `shutdown_marker`, `unclean_recovery_marker`.
  - `JournalSource` (now with `is_system_journal`), `StaticJournal`, `StoreJournal`, and the caveat constants.
- `incident`:
  - `build_incident`, `IncidentRequest`, `IncidentReport` (new field `offline_guidance`), `Finding`.
  - `MetricShift` (new `basis`), `ShiftBasis`, `SuggestedTest`, `OfflineGuidance`, `GroupKind`.
  - New threshold consts.
- `compare`:
  - `compare`, `CompareRequest`, `RunRef`, `CompareReport` (new `baseline_mark`), `ErrorComparison`.
  - `baseline_marks`, `find_stock_baseline`, `BaselineMark`, `BASELINE_MARKER`, `BASELINE_STOCK_LABEL`.
- `inventory`: new data-only module with `check_snapshot`, `diff`, `Change`, `ChangeKind`, `ChangeClass`, `SnapshotDecodeError`.
- `error`: `AnalyzeError`.

API CHANGES (breaking unless noted)
- `SessionSummary.state` is `Option<SessionState>`; `SessionSummary.recovery` is `Option<RecoveryReport>`; `SessionQuery::state()` returns `Option<SessionState>`.
- `InventoryEntry.snapshot` is `Option<serde_json::Value>`, no longer an `InventorySnapshot`.
- `ErrorComparison.{baseline_errors, candidate_errors}` are `Option<u64>`.
- `inventory::Change` types replace `hypsicare_inventory::Change`; the field layout is the same.
- Additive:
  - `BootEnd::NotVisible`, `BootSpan.end_visible`, `TestsResult.withheld`.
  - `SnapshotPick::AtOrBefore{ms}`.
  - `MetricShift.basis`, `IncidentReport.offline_guidance`, `CompareReport.baseline_mark`.
  - `JournalSource::is_system_journal` (default method).
- Behaviour:
  - Findings and crash classification are stricter for non-kernel sources.
  - `incident_ms` outside the boot is an error.
  - The `Verdict::Interrupted`/`Failed`/`Unsupported` ranking changed in compare.

REMAINING LIMITATIONS
- Without an injected system journal, previous-run classification stays at Uncertain at best.
- Crash recognisers trust the collector's `EventSource` attribution. Files that sysmgmt cannot attribute to the kernel (source File) never count.
- Earlier-boot metric comparison reads only the last 2 h of up to 4 boots and needs at least 3 boots with the metric.
- Baseline marks are plain annotation text (`baseline:stock`); the GUI must write them in that form.
- Under a view, the end-of-recording state is withheld, so previous-run output under a view reports "no end record".
- Network analysis covers link carrier metrics and LinkDown events only; it does not analyse throughput or error rates.

CHANGE REQUESTS FOR OTHER CRATES
- app, sysmgmt or a new crate: provide a real `JournalSource` adapter (journald plus pstore). Analyze must not run commands, because MCP links it. The `PreviousBootLogs` logic is ready for it.
- GUI/app: write baseline annotations as `baseline:stock` / `baseline:<label>` (see `compare::BASELINE_MARKER`). Handle the new `Option` fields and `NotVisible`.
- engines: an `OsResponsiveness` engine, so the `os_responsiveness.probe` params can be checked.
- hypsicare-mcp: `tests/structural.rs` can stay as is; analyze no longer links inventory.
- Workspace Cargo.toml: no change needed (dev-dependencies on gpu, net, engines and inventory are all existing workspace members). ARCHITECTURE sections 2 and 7 need no change because the inventory dependency is gone.