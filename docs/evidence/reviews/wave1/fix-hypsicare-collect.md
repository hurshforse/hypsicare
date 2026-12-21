## hypsicare-collect review round: report

**Gate:** `cargo fmt -p hypsicare-collect --check` is clean. `cargo clippy -p hypsicare-collect --all-targets -- -D warnings` is clean. `cargo test -p hypsicare-collect` was run twice with no flakes: 112 unit tests, 8 integration tests (`tests/machines.rs`), 0 doctests. That is 120 tests, up from 95 unit tests at the start. I only touched `crates/hypsicare-collect/`, and nothing was committed.

### Findings

1. **Blocker, reused `hwmonN` number: fixed.**
   - `hwmon.rs` now has a `ChipIdentity` (`name` plus `device` link basename) and a crate-private `IdentityGuard`. The guard re-reads the chip identity once per sample per `hwmonN` directory, before any value is read. On a mismatch the metric reports `Unavailable(NotPresent)` ("hwmonN is now `acpitz`, not `k10temp`") and a rescan is scheduled.
   - `HwmonCollector`, the CPU temperature entries and the GPU hwmon probes (`Probe.hw`) all use the guard.
   - Rescans re-point an id only when name and device match exactly. GPU probes are re-pointed with the same exact-identity rule, in the 30-sample reconcile pass.
   - I kept the PCI-device-to-hwmon-chip matching for GPUs rather than locating the chip through `card0/device/hwmon/`. The identity check gives the same guarantee.
   - Regression tests:
     - `hwmon::tests::reused_hwmon_number_is_not_another_chips_sensor` (the reviewer's repro (a), 35 samples, plus re-pointing when the chip returns as `hwmon3`).
     - `cpu::tests::reused_hwmon_number_does_not_become_the_cpu_temperature`.
     - `gpu::tests::reused_hwmon_number_does_not_become_the_gpu_temperature` (the reviewer's repro (b), 40 samples).
     - `gpu::tests::hwmon_chip_moving_to_a_new_number_is_followed_by_identity`.
   - Not run against the pre-fix code. The reviewer's repro showed the old behaviour for (a) and (b).
2. **Major, cancellation cannot interrupt `sample()` and drop/join wait without bound: fixed.**
   - `Drop`, `join()` and the new `join_timeout(grace)` wait at most `JOIN_GRACE` (250 ms) in total, joining only finished threads.
   - Threads still inside a read are detached and counted in `detached_threads()`.
   - A detached thread publishes nothing when its read returns. It checks the cancel token first and exits.
   - The crate docs and the `Collector` doc no longer say "within one slice". They say a read in progress cannot be interrupted.
   - Tests: `sampler::tests::drop_does_not_wait_for_a_stuck_read` (1.5 s `sample()`: drop takes under 700 ms, and `join_timeout(100 ms)` returns 1 detached thread).
3. **Major, interval stamped before the counters are read: fixed.**
   - New `util::now()` stamps each counter immediately before its own read. It is used per fdinfo file, per process (`/proc/pid/stat` and `/proc/pid/io` separately), per RAPL domain, per GPU energy and RC6 probe, and per network interface.
   - `FdinfoScanner::scan` no longer takes a timestamp. This is crate-private and does not affect the public API.
   - `util::test_clock` provides a scripted clock for tests.
   - Tests:
     - `process::tests::rates_use_the_time_each_counter_was_read_not_the_snapshot_start` (exactly 100.0%).
     - `fdinfo::tests::scans_fixture_and_computes_engine_percent` (exactly 50.0% on the scripted clock).
   - RAPL and net stamping have no dedicated test, only the same mechanism.
4. **Major, unparsable fdinfo memory became 0 B: fixed.** `MemGroup` poisons a group when any line in it is unparsable. A poisoned group gives `None`, never `Some(0)`, and a valid `drm-memory-vram` is no longer hidden. Test: `fdinfo::tests::unparsable_memory_is_never_zero`, including the reviewer's `12 TiB` case.
5. **Minor, overrunning collector samples back-to-back: fixed.**
   - After an overrun the sampler waits for the next interval boundary, and never less than half an interval. Skipped ticks are counted.
   - Test: `sampler::tests::overrunning_collector_does_not_sample_back_to_back` (a 300 ms read at a 250 ms interval gives cycle starts at least 440 ms apart).
6. **Minor, NVML GPU lost reported as `NotPresent`: fixed.**
   - Codes 15 and 16 now map to `Unavailable::Error` with the detail `nvml::GPU_LOST` ("GPU lost (fell off the bus or needs a reset)"). Codes 6 and 28 stay `NotPresent`.
   - A lost GPU also schedules an NVML re-init (see finding 7).
   - Tests: `nvml::tests::error_mapping` and `gpu::tests::gpu_that_fell_off_the_bus_is_an_error_not_an_absent_device`.
7. **Minor, GPUs and NVML found only at construction: fixed.**
   - `GpuCollector` now runs a reconcile pass every 30 samples, or sooner after an hwmon mismatch or a lost GPU. It appends new DRM cards with the next index and rebuilds a card in place (same index) when its driver or card name changed, for example when the nvidia module loads late.
   - It also retries `dlopen`/`nvmlInit` while NVML is `ServiceAbsent` and an NVIDIA GPU exists, and reloads NVML after a GPU-lost error.
   - Tests: `gpu_appearing_after_construction_is_discovered`, `nvidia_driver_loading_late_rebuilds_the_device_in_place`.
   - Limitation: the real `dlopen` retry and reload cannot be tested without a real NVML. Only the fake-NVML paths are tested. NVML sources given through `with_nvml` or on fixture roots are never reloaded.
8. **Minor, `cpu.load.*` used `Unit::Ratio`: fixed.** They now use `Unit::None`. Test: `cpu::tests::load_average_is_not_a_ratio`.
9. **Minor, second socket dropped: fixed.**
   - Package 0 keeps the old ids. Other packages get `cpu.package.P.temp`, `.tctl`, `cpu.package.P.phys_core.C.temp` and `cpu.package.P.ccd.N.temp`.
   - For `coretemp` the package comes from the `coretemp.N` device. For `k10temp` and `zenpower` it is the chip's rank by device address, fixed per chip identity once assigned.
   - Tests: `second_socket_temperatures_are_kept`, `second_k10temp_socket_gets_its_own_package`.
   - The k10temp socket mapping is a heuristic (one chip per socket) and no hardware tests it.
10. **Minor, chip id changes when a same-named chip appears: fixed.**
    - Ids are assigned once per chip identity and kept. The first scan keeps the old scheme: same-named chips get a device suffix. A later same-named chip gets `<name>.<device>` while the first keeps `hwmon.nvme.composite`.
    - Test: `hwmon::tests::metric_id_stays_when_a_second_same_named_chip_appears`.
11. **Minor, tautological assertion in `machines.rs`: fixed.** The test now creates the `/boot/efi` directory and asserts a value, then removes it and asserts `NotPresent`.

### Spec gaps

- **xe `drm-cycles` (unverified claim): implemented.** I could not check against a real xe driver, but the upstream xe fdinfo format uses `drm-cycles-*` and `drm-total-cycles-*`, so I added support. The scanner now computes GPU% as the delta of cycles over the delta of total cycles. The old `drm-engine-*` nanosecond path is kept. The NotSampled detail now says "or the driver reports none". Test: `xe_cycles_give_a_percentage` (exactly 25%). The xe format is untested on real hardware.
- **Loaded firmware: partly fixed.**
  - amdgpu: the unprivileged `device/fw_version/*_fw_version` sysfs files are read first, then debugfs. Test: `amd_firmware_from_unprivileged_sysfs`. On kernels without that directory and without debugfs access the reading still reports why.
  - Intel i915/xe: the `guc_info` and `huc_info` debugfs files are parsed (GuC/HuC version and `found` value). They are root-only, so unprivileged users get `PermissionDenied` or `Unsupported`, with a detail that names debugfs. There is no unprivileged interface for Intel, so this is a hard limitation. Test: `intel_firmware_reports_why_it_is_missing`.
  - NVIDIA still reports GSP only, through NVML.
- **Runtime PM: implemented.** A GPU whose `power/runtime_status` is `suspended` or `suspending` is not polled at all (no sysfs, hwmon or NVML). Its metrics are `NotSampled` with the detail "runtime-suspended; not polled so that monitoring does not wake it". Test: `runtime_suspended_gpu_is_not_polled`. NotSampled is a stand-in for a missing "asleep" reason (see the core change request below).
- **User names: implemented.** Uids not in `/etc/passwd` are resolved through `getent passwd <uid>`, for homed, SSSD/LDAP and DynamicUser accounts.
  - Calls go through `CommandRunner`, and `ProcessCollector::set_user_resolver` lets you inject a runner.
  - There are at most 4 lookups per snapshot. Results are cached, negative results for 30 snapshots, and lookups stop once `getent` is absent.
  - The default is `RealCommandRunner` on the real root only. Fixture roots do not spawn anything.
  - Tests: `users_outside_etc_passwd_are_resolved_through_getent`, `missing_getent_disables_lookups`.
- **diskstats 32-bit wrap: implemented.** The four time fields (ms reading, ms writing, io_ticks, weighted ticks) are tracked as `WrapAt(u32::MAX)`. Test: `disk::tests::thirty_two_bit_time_counters_wrap_instead_of_resetting` (latency is computed across the wrap, and a genuine reset is still a reset). A reset from a value above 2^31 down to a small one is indistinguishable from a wrap.
- **EDAC: implemented.** New metrics:
  - `mem.edac.ce_count` and `mem.edac.ue_count` are totals over all memory controllers. They are `Unsupported` when no EDAC driver is present.
  - `mem.edac.mcN.ce_count` and `mem.edac.mcN.ue_count` are per controller.
  - A controller that vanishes reports `NotPresent`, and the total then becomes unavailable instead of a partial sum.
  - Test: `memory::tests::edac_counters_per_controller_and_total`.
- **i915/xe/amdgpu only through fixtures: deferred, cannot be fixed here.** This workstation has an NVIDIA GPU only. I could not test those drivers live, and the code paths remain fixture-tested.
- **Per-process VRAM join live: demonstrated.** `examples/live.rs` now joins GPU usage into the process table. On this machine it shows 11 processes using GPU 0 through NVML, for example chrome 175 MB and plasmashell 134 MB. fdinfo per-process percentages could not be shown live, because NVML covers every process here.
- **Collector trait doc: fixed.** The trait doc and `lib.rs` now say what is true: local reads, `statvfs` and NVML. They also say a stuck read cannot be interrupted, and that the sampler bounds shutdown.

### API changes

- `SamplerHandle::join(self)` returns `usize` (the detached thread count) instead of `()`.
- New: `SamplerHandle::join_timeout`, `detached_threads`, and the constant `sampler::JOIN_GRACE`.
- New field `CollectorOverhead::skipped_ticks`. Struct-literal construction of that type would break, but only the sampler builds it.
- New in `hwmon`: `ChipIdentity` (public) and `HwmonChip::identity()`.
- New: `ProcessCollector::set_user_resolver`, `gpu::nvml::GPU_LOST`, and the metrics `mem.edac.*`.
- Changed unit: `cpu.load.{1,5,15}` is now `Unit::None`.
- Changed ids: second-socket CPU temperatures now exist under `cpu.package.P...` for P greater than 0. Package-0 ids are unchanged.
- GPU metric ids stay stable, but late-discovered GPUs are appended with the next index.

### Current public API overview

- **`collector`:** `Collector` is the trait (`name()`, `describe() -> Vec<MetricDesc>`, `sample() -> Vec<Sample>`), with `Send` required.
- **`delta`:** `DeltaTracker<N>` converts counters to rates with first-sample, reset, wrap (`CounterWidth`) and unplug handling. `Delta<N>` is its result.
- **`cpu`:** `CpuCollector::new(&SysRoot)` produces:
  - utilisation, frequency and temperature metrics (`cpu.total.*`, `cpu.core.N.*`);
  - `cpu.package.P.*`, `cpu.phys_core.C.temp` and `cpu.ccd.N.temp`;
  - `thermal.throttle.*`, `cpu.rapl.*.power`, `cpu.load.*`, `cpu.ctxt_rate` and `cpu.intr_rate`.

  `CpuCollector::freq_info() -> Vec<CpuFreqInfo>` and `CpuCollector::rescan()` complete the module.
- **`memory`:** `MemoryCollector` produces `mem.*`, `swap.*`, `mem.hugepages.*`, `mem.zram.*`, `psi.*` and `mem.edac.*`.
- **`hwmon`:** `HwmonCollector` produces `hwmon.<chip>.<label>` and has `rescan()`. Also `scan_hwmon(&SysRoot) -> Vec<HwmonChip>` and the types `HwmonChip`, `HwmonInput`, `HwmonKind`, `ChipIdentity`.
- **`gpu`:**
  - `GpuCollector::new`, `with_nvml_paths` and `with_nvml` produce `gpu.<i>.*`.
  - Methods: `gpus() -> Vec<GpuInfo>`, `driver_info() -> Vec<GpuDriverInfo>`, `usage_share() -> GpuUsageShare`, `nvml_status()` and `set_fdinfo(bool)`.
  - Types: `GpuVendor`, `GpuInfo`, `ProcessGpuUsage`, `GpuUsageShare`, `GpuDriverInfo`, `NvidiaDriverInfo`, `ModuleInfo`, `FirmwareEntry` and `NvidiaModuleFlavour`.
  - Also `gpu::nvml` (the `Nvml` trait, `NvmlLib`, `GPU_LOST`) and the helpers `gpu_cmdline_params` and `taint_letters`.
- **`disk`:** `DiskCollector` produces `disk.DEV.*` and `fs.*`. Methods: `devices()`, `mounts()`. Types: `DiskFilter`, `DiskInfo`, `MountInfo`.
- **`net`:** `NetCollector` produces `net.IF.*`. Method: `interfaces() -> Vec<NetIfInfo>`.
- **`process`:**
  - `ProcessCollector::new` and `with_options` take `ProcessOptions`. Methods: `snapshot() -> ProcessSnapshot`, `set_gpu_source`, `set_user_resolver`, `share() -> SnapshotShare`.
  - `ProcessSnapshot` has the tree helpers `get`, `children_of`, `roots`, `ancestors`, `descendants` and `tree`, the `filter(&ProcessFilter)`, `search`, `top_by_cpu` and `top_by_rss` helpers, and `join_gpu`.
  - `ProcessInfo` carries cpu%, rss, io rates, user and `CgroupInfo` (unit, slice, scope), plus a `gpu` list.
- **`sampler`:**
  - `Sampler::new(SamplerConfig).with(..).start(&CancelToken) -> io::Result<SamplerHandle>`.
  - Handle methods: `live()`, `lag()`, `set_interval`, `interval`, `stop`, `join`, `join_timeout`, `detached_threads`, `overhead() -> OverheadSnapshot`.
  - Types: `Batch { collector, seq, ts, samples, new_metrics }`, `CollectorOverhead` (now with `skipped_ticks`), plus `clamp_interval`, `MIN_INTERVAL` and `MAX_INTERVAL`.

### Remaining known limitations

- A `sample()` already in progress cannot be interrupted. Shutdown is bounded and the stuck thread is detached until the read returns.
- A runtime-suspended GPU reports `NotSampled`, which is not the right reason. A dedicated "asleep" reason in core would be.
- Intel and xe firmware stay root-only through debugfs.
- GPU-less NVML devices that end up duplicated by an NVML-only device are not merged. This is an artificial-fixture case only.
- The real NVML `dlopen` retry and reload cannot be tested without a real NVML.
- Package numbering for `k10temp` and `zenpower` on multi-socket machines is a heuristic.
- i915, xe and amdgpu are verified only against fixtures. Live evidence is limited to this NVIDIA machine, and fdinfo is covered only by unit tests.

### Requests for hypsicare-core changes

1. Add an `Unavailable::Asleep` reason (or similar) for devices in runtime suspend. The GPU collector currently uses `NotSampled` with a detail string.
2. Optional: document `Unit::Ratio` as strictly 0..1, so load averages are not tempted to use it. This is already documented, so no change is needed.

### Live run on this machine

`cargo run --example live` ran in about 11 s. At a 250 ms interval the collector threads used 18.6% of one CPU in total, with no panics and no overruns. Per-collector mean cycle times:

| Collector | Mean cycle |
|---|---|
| cpu | 2.1 ms |
| memory | 0.5 ms |
| hwmon | 2.3 ms |
| net | 0.8 ms |
| disk | 0.9 ms |
| gpu | 14.0 ms (max 69.2 ms) |
| process | 26.6 ms (max 51.8 ms) |

Other numbers from the run:
- The run was with NVML loaded.
- `hwmon.k10temp.tctl` read 70.9 °C and `cpu.load.1` read 4.72.
- `mem.edac.*` reported `unsupported` (no EDAC driver, no ECC reporting).
- `sampler.join` stopped the threads in 2.4 ms.