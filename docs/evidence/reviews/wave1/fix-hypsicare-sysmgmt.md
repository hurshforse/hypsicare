## hypsicare-sysmgmt: review response

All 15 findings fixed, all 7 spec gaps implemented, nothing rejected, nothing deferred. Every fix has a regression test. I could not check that each test fails without its fix. The tests were written together with the fixes and I never re-ran them against the old code.

**Environment and housekeeping**
- A unit test of mine created an empty `~/.local/state/hypsicare/probe` on the real machine. The reviewer advisor flagged it. I confirmed both directories were empty and created today, removed them with `rmdir` only, and verified they are gone. The test now uses `Paths::under(tempdir)`. All later cargo runs set `HYPSICARE_HOME` to a tempdir.
- `Cargo.lock` was changed by cargo, because of the new `jiff` dependency. It resolved to jiff 0.2.46, and no sibling crate uses jiff. I did not touch the root `Cargo.toml`.

### Findings

1. **Forged kernel and systemd events (blocker): fixed.**
   - Scope now comes from provenance only, never from a name the sender chooses. The journal sets `EventSource::Kernel` only for `_TRANSPORT=kernel`, and `EventSource::Service` only for `_PID=1`.
   - `ClassifyInput::of(e)` uses `e.source`. `ClassifyInput` gained a `systemd: bool` field.
   - Other readers follow the same rule:
     - kmsg: only facility 0 is the kernel. `systemd[1]:` lines keep Service provenance, because writing `/dev/kmsg` needs root.
     - File logs: `kern.log` and `dmesg` readers stay kernel. A `kernel:` tag in `messages` or `syslog` is plain text unless the caller opts in with `FileLogReader::trust_kernel_tag(true)`.
   - Tests: `tests/classifier_corpus.rs::spoofed_kernel_and_systemd_identifiers_do_not_gain_scope` sends every scoped corpus line (more than 500 spoof cases) through `event_from_journal_json`. It checks that spoofed lines classify exactly like unscoped text. `genuine_provenance_keeps_scope` checks the real thing still works. Also `journal::spoofed_identifiers_never_gain_provenance`, `kmsg::only_facility_zero_is_the_kernel`, `filelog::kernel_tag_is_only_trusted_when_asked_and_kern_log_is_kernel`, `analysis::forged_user_space_lines_do_not_become_findings`, and a proptest of the provenance invariant.
2. **fsync probe measured tmpfs (major): fixed.**
   - The default scratch directory is now `<state>/probe`, falling back to `/var/tmp`. It is never `$TMPDIR`.
   - The probe resolves the backing filesystem from `/proc/self/mountinfo`, including the upper layer of an overlay. On `tmpfs`, `ramfs`, `devtmpfs` or `rootfs` it skips the fsync phase with a note, and produces no scores. The filesystem type is always recorded in the notes.
   - `ResponsivenessConfig::allow_ram_filesystem` is an explicit opt-in. When it is used, the note says "NOT storage latency".
   - Tests: `filesystem_backing_is_resolved_from_mountinfo`, `fsync_never_reports_ram_filesystem_as_storage` (uses a mountinfo override, so it does not depend on the host), `default_scratch_is_persistent_state_never_the_system_temp_dir`.
3. **Follow mode lost events (major): fixed.**
   - Follow no longer applies `limit`. A burst larger than the capture cap is drained by consecutive polls, each resuming after the last cursor.
   - `FollowSummary.malformed` counts records that could not be parsed.
   - Tests: `follow_never_drops_a_burst_larger_than_the_query_limit` (the reviewer's repro, now delivers m1 to m5) and `follow_counts_records_it_could_not_parse`.
4. **Pstore and file-log events dropped (major): fixed.** Events without a boot id are now analysed as their own group. Finding ids end in `.unattributed`, novelty is `NearIncident` or `Unknown`, and a note states the number of events involved. Test: `events_without_boot_id_are_analysed_not_dropped`.
5. **Crashes attributed to "kernel" (major): fixed.**
   - A new data-driven `subject_of(class, message)` extracts the program name. It handles the segfault line, `traps:`, the coredump line and audit `ANOM_ABEND`. Fallbacks are the unit name, then the declared process for user-space lines.
   - Tests: `repeated_crashes_are_split_by_the_crashing_program`, built through `event_from_journal_json`, and `crash_subject_comes_from_the_message`.
6. **Counts were log lines, not incidents (major): fixed.**
   - `StabilityConfig::incident_window` (default 5 s, measured from the first line of an incident) collapses lines into incidents. Titles and novelty rates count incidents. The summary says "N incident(s) in M log line(s)". All lines stay as evidence.
   - Test: `one_incident_is_counted_once_whatever_number_of_lines_it_logged`. Four OOM lines give 1, a WARN splat gives 1, a PID-1 unit failure gives "failed (1x)", and a later OOM kill makes 2.
7. **Confidence inverted (major): fixed.**
   - Verified now requires every line to come from the Kernel, Service or Hardware source. User-space lines (Journal or File) are Suspected, with a `missing` entry that says why.
   - Tests: the unit-failure and coredump assertions in the two tests above.
8. **Storage and DRM regex gaps (major): fixed.**
   - `storage-io-error` now matches `<kind> error, dev X, sector N` with or without the `blk_update_request:` or `print_req_error:` prefix. It also covers the NVMe `(sct/sc)` lines and the SCSI `Sense Key : Medium|Hardware Error` lines.
   - The drm pattern now crosses `[amdgpu]]`.
   - I added 10 positive corpus lines and 3 benign ones. The corpus test now asserts the exact class set per line. That surfaced and fixed three over-matches (workqueue lockup also tagged KernelWarn, "Dependency failed for Local File Systems" also tagged FilesystemError, `watchdog: BUG:` also tagged Watchdog). Multi-class lines (for example OOM panic) are listed with comma-separated classes.
9. **"Module is not loaded now" falsehood (major): fixed.**
   - `DeviceSnapshot::module_present()` is backed by the new `present_modules`, every entry in `/sys/module`. The `|| true` is gone.
   - Module-load findings are Verified only when the log lines come from the kernel or PID 1.
   - Tests: `a_loaded_module_without_a_bound_device_is_not_called_unloaded` and `user_space_modprobe_lines_do_not_verify_a_module_failure`.
   - Firmware findings are gated the same way, as the advisor review asked. Untrusted lines give Uncertain and Notice, with a `missing` entry. Test: `user_space_firmware_lines_do_not_make_a_confident_finding`.
10. **Soft lockup also produced a watchdog finding (minor): fixed.** `watchdog: BUG:` was removed from `wd-clocksource`. Tests: the exact-set corpus assertion and `scope_follows_provenance_not_the_declared_name`.
11. **Syslog timestamps read as UTC (minor): fixed.**
    - New `LocalZone` (backed by jiff, no unsafe) is the default zone, `LocalZone::system()`. Daylight saving is applied per stamp. A note states the assumption.
    - Added `parse_log_line_in_zone`, `FileLogReader::with_local_zone`, and `LocalZone::{system, posix, fixed}`.
    - `with_time` does not clear the zone. Pass `with_local_zone(None)` to fall back to the fixed `utc_offset_secs`.
    - Tests: `local_syslog_stamps_use_the_zone_with_daylight_saving` (CET winter and CEST summer), `reader_applies_its_zone_and_states_the_assumption`, `with_time_does_not_discard_the_local_zone`.
12. **apt downgrade reported as an update (minor): fixed.** `dpkg --compare-versions <cand> gt <inst>` decides, with the versions validated before they become argv. Exit 1 gives UpToDate. Any other failure gives Unavailable. Tests: `apt_candidate_older_than_installed_is_not_an_update` and `apt_versions_with_odd_characters_are_not_passed_to_dpkg`.
13. **Cancelled file-log and pstore reads looked complete (minor): fixed.** They now set `truncated` and add a "read cancelled" note. Tests: `filelog::cancelled_read_is_marked_incomplete` and `pstore::cancelled_read_is_marked_incomplete`.
14. **`kernel_only` implied the current boot, and range bounds were widened (minor): fixed.**
    - `kernel_only` now uses the `_TRANSPORT=kernel` match instead of `--dmesg`. On this machine it returns events from 6 boots.
    - The exact time window, severity, boot and kernel filters are re-applied in `run_once`. Unit matching is left to journalctl, because `--unit` also matches `COREDUMP_UNIT` and similar subject fields. `next_cursor` stays at the last entry journalctl returned.
    - Tests: `kernel_only_uses_a_transport_match_and_keeps_all_boots` and `requested_window_is_applied_exactly`.
15. **Novelty claimed without history, misleading comment, kmsg facility unused (minor): fixed.** A unit that is failed now with no failure event gets `Novelty::Unknown`. The misleading comment is gone, because the bound-device conflict check it described now exists (see gap 3). kmsg facility now decides source and process. Test: `failed_units_finding_and_unavailable_note`, plus the kmsg test under finding 1.

### Spec gaps

1. **Proptests: done.** `tests/parser_proptests.rs` has 15 properties:
   - journal JSON, including the provenance invariants and "no scope without provenance";
   - kmsg: stream accounting and a structured round trip;
   - file-log lines in every format, plus a structured syslog round trip;
   - pstore reason line and `PstoreReader` on arbitrary dump bytes;
   - systemctl units and unit-files JSON and `show` blocks;
   - modinfo and modprobe configuration;
   - glob and modalias laws;
   - PSI, including a round trip.

   There are also proptests for boot timing, critical-chain and busctl parsing in `boot.rs`.
2. **Fault injection: done.**
   - The probe reads `spec.params` through `FaultInjection::from_params`. The builders are `with_params(...)` and `harness(bool)`.
   - A refused or malformed request gives `Verdict::Failed` and no measurement. An accepted one is marked "FAULT INJECTION ACTIVE" in the result and the sink.
   - The fsync phase now reads each block back and verifies it. All four fault kinds are injected through `FaultInjector` and detected. The result is `VerifiedErrors{count:1}` with a `TestMismatch`. A real mismatch gives the same verdict.
   - Tests: `fault_injection_is_refused_when_the_gate_is_closed`, `injected_faults_are_detected_and_marked`, `clean_run_verifies_every_block_without_mismatch`.
3. **Bound-device conflicts: done.** `DriverBinding::Bound` now carries `rivals`, the other modules matching the alias. A rival that is loaded although blacklisted gives a `SuspectedConflict` finding (Notice, Suspected). Test: `bound_device_with_a_loaded_blacklisted_rival_is_a_suspected_conflict`. The healthy nvidia + blocked nouveau case still reports nothing.
4. **fsync on tmpfs: done** (finding 2).
5. **Storage classifier coverage: done** (finding 8).
6. **Per-program crash grouping: done** (finding 5).
7. **Boot breakdown: done.**
   - Timing is read from the `*TimestampMonotonic` Manager properties via `busctl --json=short get-property`. If that fails, it falls back to `systemd-analyze time`. A "boot not finished" answer from D-Bus is final.
   - I checked the arithmetic against this machine's real values. It reproduces `systemd-analyze` exactly: 15.979s, 5.613s, 8.384s, 1.839s, 15.084s, total 46.901s.
   - `parse_critical_chain` parses the tree, including `-.mount`, timespans with spaces, and ASCII glyphs.
   - The boot-delay finding names the slowest critical-chain link and the timing source.
   - Tests: `dbus_timestamps_reproduce_systemd_analyze_time`, `dbus_timestamps_without_initrd_firmware_or_finish`, `fetch_prefers_dbus_and_falls_back_to_systemd_analyze`, `critical_chain_parses_tree_timespans_and_odd_unit_names`, `boot_delay_names_the_slowest_critical_chain_link_and_the_timing_source`.
   - Limitation: there is no zbus-native D-Bus client. `busctl` is the D-Bus client, because zbus is not in the workspace.

### API changes

These break struct literals:
- `ClassifyInput.systemd`
- `FollowSummary.malformed`
- `DriverBinding::Bound.rivals`
- `DeviceSnapshot.present_modules`
- `StabilityConfig.incident_window`
- `BootAnalysis.{critical_chain, timing_source}`
- `ResponsivenessConfig.allow_ram_filesystem`

Behaviour changes:
- `EventSource::Kernel` and `Service` now mean proven provenance.
- File logs use the system time zone by default.
- `kernel_only` queries are no longer limited to the current boot.
- `BootSummary.boot_id` can be `None`.
- New finding ids end in `.unattributed`.
- `StabilityConfig` counts incidents, not lines.

Outside this crate, only `hypsicare-app` and `hypsicare-recorder` have a Cargo dependency, and `hypsicare-mcp/tests/structural.rs` mentions the crate. Nothing in their `src` uses it yet, so nothing breaks now.

### Current public API

**Crate root**
- `MAX_MESSAGE_BYTES`
- `ProposedChange { description, argv, requires_privilege }`. It is only ever reported, never executed.

**`events` module**
- Query types: `EventQuery`, `BootSelector`.
- Reader trait: `EventSourceReader { name, read, follow }`.
- Result types: `EventBatch`, `FollowSummary`.
- Readers: `JournalReader` (`new`, `with_timeout`, `with_output_cap`, `user_scope`), `KmsgReader` (`new`, `with_clock`), `FileLogReader` (`new`, `with_rotated`, `with_max_bytes`, `with_time`, `with_local_zone`, `trust_kernel_tag`), `PstoreReader`.
- `UnifiedEvents { with_source, add_fallback, read }`, returning `UnifiedResult` and `SourceStatus`.
- Parsers and helpers:
  - `journal_args`
  - `event_from_journal_json`
  - `parse_kmsg_stream`, `KmsgRecord`, `BootClock`
  - `parse_log_line`, `parse_log_line_in_zone`
  - `LogFormat`, `LogTimeConfig`, `LocalZone`
  - `parse_pstore_reason`
  - journal `MESSAGE_ID_*` constants
- Classifier:
  - `Classifier` (`builtin`, `new`, `classify`, `classify_event`, `tag_event`)
  - `ClassifyInput`, `Classification`
  - `EventClass`: 22 classes, with `core_tag()` and `id()`
  - `Scope`, `PatternSpec`, `builtin_specs()`
  - `classes_of`, `classify`, `class_severity`
  - `subject_of(class, message)`

**`devices` module**
- `DeviceScanner::new(root, runner).scan(&DeviceScanOptions, &CancelToken)` returns a `DeviceSnapshot`:
  - fields `devices`, `modules`, `present_modules`, `blacklist`, `taint`, `kernel_release`, `notes`
  - methods `module()` and `module_present()`
- Record types: `DeviceRecord`, `DriverBinding::{Bound{driver, module, rivals}, Unbound{candidates, candidates_known}}`, `ModuleCandidate`, `ModuleRecord`.
- `analyze_devices(&snapshot, &events, &updates)` returns a `DeviceAnalysis`:
  - fields `findings: Vec<DeviceFinding{kind, subject, finding, proposed}>`, `firmware`, `device_events`, `update_gaps`
  - `DeviceIssueKind` covers NoDriver, ModuleLoadFailed, FirmwareLoadFailed, KernelTaint, SuspectedConflict, UpdateAvailable.
- Updates: `check_package_update` (rpm/dnf, dpkg/apt, pacman, read-only, strict argv) with `PackageUpdateInfo`, `UpdateStatus`, `PackageManager`.
- Other helpers: `AliasIndex`, `BlacklistSet`, `glob_match`, `normalize_module`, `parse_modprobe_conf`, `parse_cmdline_blacklist`, `ModInfo`, `parse_modinfo`, `fetch_modinfo`, `firmware_presence`, `TaintInfo`, `TAINT_FLAGS`.

**`services` module**
- `ServiceManager` trait: `init_system`, `list_units`, `failed_units`, `unit_details`, restart history, logs, `plan` and `execute` for `ServiceRequest` / `ServiceAction` / `ServiceOp`. Control operations never run in tests.
- Implementations: `SystemdManager` (systemctl JSON/show through `CommandRunner`), `OtherInitManager` (OpenRC/runit/s6, read-only best effort), `UnsupportedManager`, `FakeServiceManager`.
- `service_manager_for(root, runner)`, `detect_init_system`.
- Types and parsers: `ServiceUnit`, `UnitDetails`, `ResourceUse`, `RestartHistory`, `ActionOutcome`, `ServiceError`, `LoadState`, `ActiveState`, `StartupState`, `ServiceScope`, `InitSystem`, `valid_unit_name`, `parse_systemctl_units`, `parse_systemctl_unit_files`, `parse_show_blocks`.

**`stability` module**
- `analyze_stability(&StabilityInput, &StabilityConfig)` returns a `StabilityReport { focus_boot, boots, findings, notes }`.
  - Related: `BootSummary`, `NoveltyInputs`, `decide_novelty`, `annotate_device_novelty`.
- Boot: `fetch_boot_analysis`, `fetch_boot_timing_dbus`, `BootAnalysis`, `BootTiming`, `BlameEntry`, `ChainEntry`, `TimingSource`, `parse_analyze_time`, `parse_analyze_blame`, `parse_critical_chain`, `parse_busctl_timestamps`, `timing_from_timestamps`, `parse_timespan`.
- PSI: `read_pressure`, `parse_psi`, `PressureSnapshot`, `ResourcePressure`, `PsiLine`.
- Probe: `ResponsivenessProbe` implements `DiagnosticTest`, `TestKind::OsResponsiveness`.
  - builders: `new`, `with_params`, `harness`
  - config: `ResponsivenessConfig`
  - helpers: `LatencyStats`, `percentile_sorted`, `fs_backing`, `FsBacking`
  - scores: `wakeup_overshoot_*`, `fsync_*`, `spawn_*` (p50/p99/max)

### Known limitations

- **User-manager unit failures:** failures logged by `systemd --user` no longer classify as UnitFailed. Their `_COMM` and identifier are forgeable, so they have no trusted provenance. Failed user units still show through `ServiceManager`.
- **General log files:** lines tagged `kernel:` in `/var/log/messages` or `syslog` are not kernel-scoped by default. On syslog-only systems such as Alpine, most kernel classes will therefore not fire. Use `kern.log` or `dmesg`, or opt in with `trust_kernel_tag(true)` when the log is fed only by trusted producers.
- **Crash loops:** the 5 s incident window can merge a crash loop that restarts faster than that into one incident.
- **kmsg trust for `systemd[1]`:** it rests on the message text, which is acceptable only because writing `/dev/kmsg` needs root.
- **Overlay filesystems:** an overlay whose upper layer cannot be resolved (typical inside containers) is measured, with a note.
- **Boot timing:** it uses `busctl`, not zbus. Blame has no D-Bus path.

### Requests for hypsicare-core changes

None. Optional: re-export `FAULT_INJECTION_NOTE` and `FaultInjectionError` at the crate root. They are reachable as `hypsicare_core::testing::*`.

### Smoke run on this machine

`examples/events.rs`, bounded and redacted, run with a tempdir `HYPSICARE_HOME`:
```
journal: 200 events, truncated=false, malformed=0
tagged events: 0 of 200
  untagged [Journal/Warning] plasma-keyboard | Failed to register with host portal QDBusError("org.freedesktop.portal.Error.Failed", ...
  untagged [Journal/Warning] kded6 | Failed to register with host portal QDBusError(...
kernel warnings, all boots: 200 events from 6 boot(s), 0 tagged
boot os time: Value(25.30936s) (source Some(Dbus))
critical chain: 11 units, first Some("graphical.target")
stability: 1 finding(s), 1 boot(s) in data
  Notice New Slow units during boot (1 evidence)
  note: only one boot is present in the events: nothing to compare the findings with
```

### Final gate

With `CARGO_TARGET_DIR`, `CARGO_BUILD_JOBS=6` and a tempdir `HYPSICARE_HOME`:
- `cargo fmt -p hypsicare-sysmgmt --check`: clean.
- `cargo clippy -p hypsicare-sysmgmt --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-sysmgmt`, run twice, green both times:

| Target | Tests |
|---|---|
| lib (unit) | 173 |
| `classifier_corpus` | 5 |
| `parser_proptests` | 15 |
| **Total** | **193** |

Files are under `<repo>/crates/hypsicare-sysmgmt/`. New file: `tests/parser_proptests.rs`. Extended: `tests/corpus/*.tsv`, `tests/classifier_corpus.rs`, `examples/events.rs`. Nothing was committed.