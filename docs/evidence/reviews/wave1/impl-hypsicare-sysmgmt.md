## hypsicare-sysmgmt: final report

I resumed the WIP crate. The existing events, services and devices modules were sound and compiled. I fixed 12 clippy errors in them. `stability` was an empty placeholder, so I wrote it. I also added `FakeServiceManager` and `examples/events.rs`.

Everything is inside `crates/hypsicare-sysmgmt/`. No core changes are needed, and nothing was committed.

### Verification
- `cargo fmt -p hypsicare-sysmgmt --check` is clean.
- `cargo clippy -p hypsicare-sysmgmt --all-targets -- -D warnings` is clean.
- `cargo test -p hypsicare-sysmgmt` ran twice with identical results and no flakes:
  - 139 unit tests passed.
  - 4 integration tests in `tests/classifier_corpus.rs` passed. They run `tests/corpus/positive.tsv` (203 rows) and `benign.tsv` (94 lookalike rows that must not match).
  - Doc-tests: 0.
- The unit tests ran in about 1.2 s.
- `cargo doc` gave no warnings.

### Public API
Everything is re-exported from `lib.rs` and the module `mod.rs` files.

**`common`**
- `ProposedChange{description, argv, requires_privilege}` plus `display_command()`. Nothing in the crate executes it, except `ServiceManager::execute` after the user approved the action.
- `MAX_MESSAGE_BYTES`.

**`events`**
- `EventSourceReader` trait: `name`, `read(&EventQuery, &CancelToken) -> Reading<EventBatch>`, `follow(query, cancel, poll_interval, sink) -> Reading<FollowSummary>`.
- `EventQuery{boot: BootSelector, range, min_severity, units, kernel_only, after_cursor, limit}`. `EventBatch` carries `events, truncated, malformed, next_cursor, notes`.
- Readers:
  - `JournalReader`: `journalctl --output=json`, argv only. Journal cursors are the origin locators. Handles array and binary `MESSAGE`, huge lines and invalid UTF-8. Follow mode is cancellable.
  - `KmsgReader`: `/dev/kmsg`. Reports `PermissionDenied` when it cannot be read.
  - `FileLogReader`: syslog, messages, kern.log and dmesg formats, rotated `.1` and `.gz`.
  - `PstoreReader`.
  - `UnifiedEvents`: merges sources with fallbacks and reports a per-source `SourceStatus`. Register sources with `with_source` and `add_fallback`.
- Classifier:
  - `Classifier::builtin()` and `classify_event`.
  - `tag_event` adds the core `EventTag`s to an event.
  - `EventClass` has 22 classes. `PatternSpec` and `builtin_specs()` expose the data-driven pattern table.

**`services`**
- `ServiceManager` trait: `list_units`, `failed_units`, `unit_details`, `resource_use`, `restart_history`, `related_logs`, `plan(ServiceRequest) -> ServiceAction{proposed argv}`, `execute(action)`.
- Implementations:
  - `SystemdManager`: `systemctl --output=json` and `show` through `CommandRunner`.
  - `OtherInitManager` and `UnsupportedManager`: OpenRC, runit and s6. `detect_init_system` and `service_manager_for` pick the right one.
  - `FakeServiceManager` (new): in-memory, records executed actions, for GUI and recorder tests.
- `execute` re-plans the request and refuses an action whose argv differs (`ActionMismatch`). It runs plain `systemctl`, never sudo.

**`devices`**
- `DeviceScanner::new(&SysRoot, runner).scan(opts, cancel) -> DeviceSnapshot`.
- The snapshot has `DeviceRecord` (bus, modalias, `DriverBinding` Bound or Unbound with candidates and blacklist), `ModuleRecord` (version, srcversion, taint, firmware on disk), kernel taint and the blacklist.
- `check_updates` queries rpm/dnf, dpkg/apt and pacman through `CommandRunner`.
- `analyze_devices(&snap, &events, &updates) -> DeviceAnalysis` produces `DeviceFinding{kind, finding, proposed: Vec<ProposedChange>}`. The kinds are no driver, module load failed, firmware load failed, taint, suspected conflict and update available. Each carries Evidence.
- Device-finding novelty is left `Unknown` here. Call `annotate_device_novelty` to fill it from events.

**`stability`** (new)
- `analyze_stability(&StabilityInput, &StabilityConfig) -> StabilityReport{focus_boot, boots, findings, notes}`.
  - Input: events from any number of boots, an optional focus boot, an optional `incident_ms`, `BootAnalysis`, earlier boot times, failed units, a PSI snapshot, and `source_gaps`.
  - Finding kinds: OOM, GPU reset, storage, thermal, MCE, PCIe AER, EDAC, lockup, kernel warning, oops, crash (split per process, with a repeat threshold), unit-failed, driver reset, filesystem error, watchdog, current failed units, slow boot and slow units, resource pressure.
  - Every finding has evidence origins, a `missing` list, `next_tests` and a `Novelty`.
  - `decide_novelty` is a pure function, unit-tested over its decision table.
- `fetch_boot_analysis(&dyn CommandRunner) -> BootAnalysis{timing, blame}` parses `systemd-analyze time` and `blame`. `parse_timespan` is exposed too.
- `read_pressure(&SysRoot) -> Reading<PressureSnapshot>` reads PSI.
- `ResponsivenessProbe` implements `DiagnosticTest` with `TestKind::OsResponsiveness`.
  - It measures timer overshoot, write+fsync in a private tempdir (at most 8 MiB), and spawn plus reap of `true`.
  - Scores are `*_p50`, `*_p99` and `*_max` in µs, with lower being better.
  - Defaults are about 200 wakeups, 30 fsyncs and 20 spawns, with a 5 s budget.
  - Cancel and the deadline are polled at least every 100 ms.
  - The verdict is `CompletedNoErrors` when it ran, `Interrupted` on cancel, `Failed` if nothing could be sampled. It applies no pass/fail threshold.

### Real-machine smoke run (`cargo run -p hypsicare-sysmgmt --example events`)
The example reads the current boot's journal at warning level and above (newest 200), tags the events, then prints boot timing, pressure and findings. Output is redacted.
```
journal: 137 events, truncated=false, malformed=0
  [2026-12-20T03:19:30.396Z] Warning tags=[] xone_gip: loading out-of-tree module taints kernel.
  [2026-12-20T03:21:01.914Z] Warning tags=[UnitFailed] dbus-:1.2-org.kde.KSplash@1.service: Failed with result 'exit-code'.
tagged events: 2 of 137
boot os time: Value(25.307s)
stability: 1 finding(s), 1 boot(s) in data
  Error New Unit dbus-:1.2-org.kde.KSplash@1.service failed (1x) (2 evidence)
  note: only one boot is present in the events: nothing to compare the findings with
```
The taint line is classified as `KernelTaint`, which has no core `EventTag`, so its `tags` list is empty.

### Gaps and partial items
- **Services over D-Bus:** I used `systemctl --output=json` and `show` through `CommandRunner`, not zbus. This follows the assignment's "pick one". No async runtime is needed, but no D-Bus signals are available.
- **Boot timing from D-Bus:** boot timing comes only from `systemd-analyze` text. There is no D-Bus path, and `critical-chain` is only suggested in `next_tests`, not parsed.
- **Journald:** it is read through `journalctl` only, not libsystemd.
- **OpenRC, runit and s6:** these give a best-effort read-only listing or `Unsupported`. I could only test them against fixtures, not real installs.
- **Package updates:** these are detected where the package manager answers reliably, otherwise `Unavailable`. I did not test against real repositories (tests use scripted output only).
- **Pressure finding:** it has no per-boot baseline, so its novelty is `New` and it carries a `missing` note saying so.
- **Standing device findings:** device findings with no event evidence, such as "no driver bound", stay at novelty `Unknown`. `annotate_device_novelty` only sets novelty when evidence events can be resolved, because history cannot be inferred from a static state.
- **Boot-delay and failed-unit findings:** these list unit names in the summary, but their evidence has no event origins. Failed-unit evidence uses `service` origins of the form `scope:name`.
- **Fault injection:** the responsiveness probe ignores the `inject_fault` params key. It is a latency probe with no known answer to corrupt.
- **Proptests:** the analysis proptest runs 24 cases, because 256 cases took about 11 s in debug builds.
- **Spawn phase:** it needs `/usr/bin/true`, `/bin/true` or the NixOS path. If none exists, the phase is skipped with a note.

### Requests for hypsicare-core
None.

### Dependencies
- Added in the crate's `Cargo.toml`:
  - `flate2 = "1.1.11"` (MIT OR Apache-2.0), for rotated `.gz` logs.
  - `tempfile`, via the workspace entry (MIT OR Apache-2.0), for the probe's scratch directory.
- Workspace dependencies in use: `hypsicare-core`, `serde`, `serde_json`, `thiserror`, `tracing`, `parking_lot`, `regex`, `libc`, `time`, and `proptest` as a dev-dependency.