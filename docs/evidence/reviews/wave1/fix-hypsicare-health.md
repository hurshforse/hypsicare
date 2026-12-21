All 9 findings and all 4 spec gaps are addressed in crates/hypsicare-health/ only. fmt, clippy and tests pass.

## Per finding

1. NVMe self-test result 4 counted as failed: FIXED. `nvme_selftest_result` (smart/smartctl.rs) now maps 1,2,3,4,8,9 to Aborted and 5,6,7 to Failed. Reserved 0xA-0xE give `SelfTestResult::Unknown`, and 0xF stays an unused slot. Test: `nvme_selftest_format_abort_is_not_a_failure_and_reserved_values_are_unknown` (new fixture `smartctl/nvme_selftest_format_abort_thresholds.json`, with status 4 and 0xB). It also checks that status 7 still gives `self_test_failed`.
2. `correlate_events` cited boot and driver-load lines: FIXED. A last-seen time is only set when the message reports an error. EDAC needs a CE or UE token. AER needs "Corrected error" or "Uncorrected (Non-Fatal|Fatal)". MCE needs `[Hardware Error]` or "machine check exception / events logged". CE and UE now have separate last-seen fields, and AER has one per severity. Findings cite the matching field. Tests: `boot_and_driver_load_messages_never_become_last_seen_evidence`, `ce_ue_and_aer_severities_keep_separate_last_seen`. I corrected `events_fill_last_seen`, which had asserted the wrong behaviour (a CE message cited for the UE finding).
3. NVMe thresholds from smartctl not parsed: FIXED. For NVMe, `warning_c` comes from `nvme_composite_temperature_threshold.warning`, falling back to `op_limit_max` or `limit_max`. `critical_c` comes from `.critical`, falling back to `critical_limit_max`. A threshold of 0 means "not implemented" and is treated as unavailable. `operating_max_c` stays unavailable for NVMe, since it is an ATA notion. Finding titles now say "NVMe critical composite temperature threshold (CCTEMP)" or "(WCTEMP)". `merge_id_ctrl` now only fills gaps, so it can no longer overwrite smartctl's values with unavailable. Test: `nvme_smartctl_temperature_thresholds_are_wctemp_and_cctemp` (new fixture `nvme_hot_over_critical.json`). It checks that the Error finding fires and that the old "recommended operating maximum" label is gone. `examples/storage.rs` now passes the hwmon reading into `FindingContext`.
4. NVMe multipath head classified Virtual: FIXED. The `nvme*` name check now runs before the generic `/devices/virtual` rule. A new `smart::nvme_controllers_of(root, ns)` resolves controllers from sysfs. It reads the `.../nvme/nvmeN/` path component, or lists `nvmeM` entries under `nvme-subsysN` for multipath. If a head's controllers cannot be listed it returns an empty list rather than guessing. It uses the name rule only if the sysfs link cannot be resolved. It is used for the hwmon temperature lookup (first controller with hwmon wins) and for event identity. Writing the test exposed a bug in my first version, where `nvme-subsystem` matched the `nvme-subsys` prefix. Tests: `nvme_native_multipath_head_is_a_physical_nvme_disk_not_virtual` (classify and scan), `nvme_multipath_head_resolves_controllers_from_sysfs_not_from_the_name`.
5. EDAC CE marked Repeated when the previous count was 0: FIXED. It now requires a previous count above 0, like the UE branch. Test: `first_time_corrected_errors_are_new_not_repeated`.
6. `SelfTestRequest` Deserialize skipped validation: FIXED with `#[serde(try_from = "RawSelfTestRequest")]`, so deserialising goes through `new()`. Test: `self_test_request_deserialisation_is_validated` (rejects `-x`/Other, `../../etc`, and `sda;reboot`).
7. `select()` ignored event source and stacked holders: FIXED.
   - Only `Kernel` and `Hardware` events are selected. `Journal` and `File` events count only when `component == "kernel"`. Everything else is dropped.
   - The identity now has `holders`: transitive dm/md names read from `holders/` of the disk and its partitions. Matches on those use the new `MatchReason::Holder`, with confidence Suspected.
   - Tests: `events_from_userspace_sources_are_not_selected`, `stacked_holders_link_dm_errors_with_lower_confidence`.
8. Per-CPU MCE counts labelled by column: FIXED. The per-CPU counts are now keyed by the CPU numbers in the `/proc/interrupts` header. If there is no header, or the counts and header disagree in length, the per-CPU reading is `Unavailable(Error)`. The total is still read. Test: `machine_check_counts_are_keyed_by_cpu_number_when_cpus_are_offline` (header `CPU0 CPU2 CPU3`).
9. EDAC `rankN` directories skipped: FIXED. `rankN` directories are read like `dimmN` into `EdacController::dimms` (the name shows `rank0`), and findings include them. Test: `edac_rank_directories_are_read_like_dimms`. This is only verified on a fixture tree, since EDAC is absent on this machine.

## Spec gaps
- NVMe temperature over the drive-reported limit via smartctl: closed by finding 3.
- Last-seen reliability: closed by finding 2.
- Event selection by source and holders, and the multipath controller: closed by findings 4 and 7.
- Corpus coverage and missing fixtures: the fuzz corpus now walks every `*.json` under `tests/fixtures` (17 files). `fuzz_corpus_covers_every_fixture_file` guards the count. New fixtures cover NVMe self-test status 4, an NVMe multipath sysfs layout, and smartctl NVMe temperature thresholds.
- "The crate has no shaders": not applicable.

## API changes
- `board::MceCounts::exceptions_per_cpu` changed from `Reading<Vec<u64>>` to `Reading<Vec<(u32, u64)>>` (cpu number, count).
- `DeviceEventIdentity` gained `nvme_controllers: Vec<String>` and `holders: Vec<String>`, plus `Default`. Both new fields have `#[serde(default)]`. Code that builds the struct with a literal must add `..Default::default()`.
- `events::MatchReason` gained `Holder`.
- `board::EdacController` gained `last_ce_seen` and `last_ue_seen`. `last_seen` is now the latest CE or UE error event.
- `board::AerDevice` gained `last_correctable_seen`, `last_nonfatal_seen` and `last_fatal_seen`. `last_seen` is the latest AER error of any kind.
- `smart::nvme::nvme_controllers_of` is new and re-exported along with `nvme_controller_of`. `events::is_kernel_origin` is new. All new `Option` fields have `#[serde(default)]`.
- `SelfTestRequest` deserialisation can now fail.
- `TemperatureLimits::operating_max_c` is no longer filled for NVMe.

## Current public API overview
- `hypsicare_health::HEALTH_DISCLAIMER` is the drive-health non-verdict text.
- `storage` builds the physical-to-mount map:
  - `scan_storage(&SysRoot, &dyn FsUsageProvider) -> StorageMap` and `StorageScanner`.
  - `StorageMap` has `devices`, `filesystems` and `other_mounts`, with `device()`, `partition()`, `physical_disks_of()` and `render_tree()`.
  - Other types: `BlockDevice`, `DeviceClass` (with `is_physical()` and `label()`), `VirtualKind`, `MediaKind`, `LayerKind`, `FsUsage`, `FsUsageProvider`, `StatvfsProvider`, `FixedUsage`.
  - Submodules: `classify::classify`, `mountinfo::parse_mountinfo` and `unescape_octal`, `scan::udev_signature_from_text`.
- `smart` reads and assesses drive health:
  - `HealthReader::new(&SysRoot, &dyn CommandRunner).read(dev, &CancelToken) -> HealthReport`. The report holds `health`, `unlock: Option<HelperInvocation>`, `hwmon`, `temperature_c` and `attempts`.
  - `HelperInvocation` builds the pkexec argv (`smart_read`, `nvme_log`, `smart_selftest`). `parse_helper_output` parses helper output.
  - Parsers: `parse_smartctl_json`, `parse_nvme_smart_log`, `parse_nvme_id_ctrl`.
  - `DriveHealth` holds identity, assessment, temperature and limits, wear, ATA attributes, the NVMe log, `self_tests` and `tool_status`. Related types: `SmartctlExitStatus`, `SmartctlExitFlag`, `CriticalWarningBit`, `HealthSource`, `SmartAssessment`.
  - `assess_drive(&DriveHealth, &FindingContext{previous, hwmon}) -> Vec<Finding>`.
  - `read_nvme_hwmon` and `NvmeHwmonTemps` give an NVMe temperature without any tool.
  - Self-tests: `SelfTestRequest::new` with `helper_invocation()`, `privileged_tool_argv()` and `estimated_minutes()`. Also `progress_argv`, `poll_selftest`, `parse_selftest_progress`, and `SelfTestInfo::remaining_percent()` and `failed_entries()`.
- `events::DeviceEventIdentity::from_sysfs(root, name)` offers `match_message()` and `select(&[Event]) -> Vec<EventMatch{index, reason}>`. `MatchReason::confidence()` gives the confidence.
- `board` reads sensors and error counters:
  - `BoardCollector::new(&SysRoot).snapshot()` or `snapshot_at(ts)` returns a `BoardSnapshot`. It has `correlate_events(&[Event])` and `coverage()`.
  - `board_findings(&snap, Option<&prev>) -> Vec<Finding>`. `BOARD_DISCLAIMER` is the non-certification text.
  - `read_hwmon` returns `HwmonSnapshot`, with `chips` (`HwmonChip`) and `grouped()` by `SensorKind`. Channels are `SensorChannel`, and rail guesses are `RailGuess`, labelled Uncertain.
  - `read_edac` returns `EdacSnapshot`. `read_aer` returns `AerSnapshot`, and `parse_aer_counters` parses a counter file. `read_machine_check` returns `MachineCheckInfo`, and `parse_interrupts_mce` parses `/proc/interrupts`.
- `examples/storage.rs` prints the real storage map, the unprivileged health view and the board snapshot. I ran it and it works. On this machine smartctl gets permission denied on sda and sdb. It prints the `pkexec hypsicare-helper smart-read <dev>` hint and does not run it.

## Remaining known limitations
- The EDAC rank layout and NVMe multipath path resolution are verified only on fixture trees. This machine has no EDAC and no multipath.
- Holder matching covers `holders/` names (`dm-N`, `mdN`), not `/dev/mapper` aliases.
- Boot and driver-load messages are rejected by wording rules. An unusual kernel wording that does not contain CE/UE or Corrected/Uncorrected simply sets no last-seen time (it fails safe).
- SCSI/SAS self-tests are not driven.

## Requests for hypsicare-core
None.

## Final status
- `cargo fmt -p hypsicare-health --check` is clean.
- `cargo clippy -p hypsicare-health --all-targets -- -D warnings` is clean.
- `cargo test -p hypsicare-health` passed on two runs with 75 tests each: 26 unit, 12 board, 10 events and fuzz, 19 smart corpus, 8 storage map. Before this pass there were 62.
- My first few cargo runs forgot to export `CARGO_TARGET_DIR`, so they built into the shared `target/` directory. The final fmt, clippy and test runs used `target/agents/hypsicare-health`.