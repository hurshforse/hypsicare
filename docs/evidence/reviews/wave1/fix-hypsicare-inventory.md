hypsicare-inventory: all 5 findings fixed with regression tests. Of the 9 spec gaps, only the fixture-coverage gap is addressed; the other 8 are deferred below, each with its limitation. Changes are confined to crates/hypsicare-inventory/ (the golden JSON files were regenerated).

## Findings
1. **PCIe switch links never judged (major): fixed.**
   - `pci.rs` now alternates facing along the sysfs path from the root complex. A root port (depth 0) and a switch downstream port (depth 2) face down, so they stay Unsupported and are judged on the device behind them.
   - A switch upstream port (depth 1) faces up. Its own link is the slot link and is now judged against its parent's maximum.
   - An endpoint behind a degraded upstream port gets `degraded=Value(true)`. `note` names the degraded port, and `degraded_speed`/`degraded_width` still describe the endpoint's own link.
   - Tests in `tests/regressions.rs`: `switch_upstream_port_link_is_judged_and_propagated` (root port 01.1, upstream 01:00.0, downstream 02:00.0, GPU 03:00.0, as in the report) and `healthy_switch_is_not_flagged`.
   - I did not re-run the new tests against the old code to confirm they fail without the fix. The switch and CPU tests build the reviewer's reproduction trees.
2. **Missing per-CPU `online` files counted as offline (major): fixed.**
   - A CPU without an `online` file is now online. Unparsable content is still `Error`.
   - Test: `cpus_without_online_files_are_online` (arm64-style `Features:` cpuinfo, 4 CPUs, no online files; threads=4, cores=4, sockets=1, smt=false).
3. **vpd_pg80 serial kept the raw header (major): fixed.**
   - New `drives::parse_vpd_pg80` reads bytes, checks byte 1 is 0x80, bounds-checks the length, trims spaces and NULs, and accepts only printable ASCII.
   - Tests: unit test `vpd_pg80_header_is_stripped` and `vpd_only_serial_has_no_header_bytes`, which builds the sysfs tree with the reviewer's bytes.
4. **`parse_nvidia_smi` panic and dropped PCI domain (major): fixed.**
   - New `gpu::normalise_bus_id` splits on `:` and `.` and parses hex. There is no byte slicing, and the domain is kept, so `00010000:E0:00.0` becomes `10000:e0:00.0`.
   - Tests: `smi_multibyte_bus_id_does_not_panic` and `smi_keeps_non_zero_domain` in `gpu.rs`, plus a new proptest `nvidia_smi_survives_unicode_first_field` that feeds arbitrary unicode into the first field.
5. **Diff volatility and MemTotal (minor): fixed.**
   - `VOLATILE_FIELDS` now includes `pci_devices.link.current_speed_mts`, `degraded_speed` and `degraded`. Max speed, max width and current width remain notable.
   - `memory.total_bytes` is now non-notable context. It becomes notable only when it moves by more than `diff::MEMORY_TOTAL_NOTABLE_BYTES` (1 GiB).
   - Tests: `live_pci_speed_is_context_not_notable` now asserts an empty diff, and `memtotal_jitter_is_not_a_module_change` is new.
6. **Vacuous determinism and cancellation tests (minor): fixed.**
   - `collection_is_deterministic` no longer uses `stable()`. It collects 8 raw runs per machine and compares them as JSON. The only difference tolerated is a read that failed with `Unavailable(Error)`, which is masked.
   - New `cancellation_mid_collection_stops_later_sections` uses a runner wrapper that fires the token on the 2nd command. It asserts that `snapshot` returns Err and that `ethtool` (network section) is never started.

## Spec gaps
- **`firmware_files`: deferred.** The only real "loaded" sources are root-only debugfs (`amdgpu_firmware_info`, i915 guc/huc status) and the kernel log. Listing installed candidates from `modinfo -F firmware` would mislabel the field. It stays `Unsupported`, with the reason stated. The limitation is that the loaded firmware list is empty; sysmgmt events can fill it.
- **Driver load/reset events: deferred to the sysmgmt events layer.**
- **`update_available`: deferred.** It needs a distro-specific repository query. It stays `Unsupported`.
- **NVML via dlopen: deferred.** This would add a libloading dependency and a large FFI surface. `nvidia-smi` CSV through `CommandRunner` stays. Limitation: when `nvidia-smi` is missing, the NVIDIA VBIOS/VRAM from it are absent, though the version still comes from `/proc/driver/nvidia`.
- **Vulkan identity via wgpu or VkPhysicalDeviceDriverProperties: deferred.** It needs wgpu or ash and an instance creation. `vulkaninfo --summary` stays, and the field is absent without vulkan-tools.
- **`opengl_renderer`: unchanged.** It stays Unsupported because the inventory never connects to a display.
- **fwupd over D-Bus: deferred.** `fwupdmgr get-devices --json` through `CommandRunner` stays, and it is only queried when fwupd is already running. This is the fallback the assignment allows.
- **DDR5/SPD5118 and dmidecode timings: deferred.** This is a new decoder with no fixture hardware here. Limitation: timings exist only for DDR4 via ee1004.
- **Fixtures: partly addressed.** Switch topology, no-online CPUs and VPD-only serials are covered by the tempdir trees above, and the arm64-style cpuinfo gives an ARM case for CPU parsing. There is still no full server or ARM machine fixture.

## API changes
- **Additions:**
  - `gpu::normalise_bus_id`
  - `drives::parse_vpd_pg80`
  - `diff::MEMORY_TOTAL_NOTABLE_BYTES`
  - three entries in `diff::VOLATILE_FIELDS`
- **Behaviour changes:**
  - `PciLink.degraded` can now be true because of an upstream switch port.
  - The Unsupported detail text for down-facing bridges changed to "downstream port: its link is judged on the device behind it".
  - Live link speed and `degraded` no longer appear in diffs.
- **No schema changes:** no struct fields were added, and `SCHEMA_VERSION` is unchanged. Only the golden strings for the bridge detail text changed.

## Current public API
- `InventoryCollector`: `new(&SysRoot)`, `with_runner`, `with_options`, `snapshot(&CancelToken)`, `snapshot_at(Timestamp, &CancelToken)`, `sections(&CancelToken)`.
- `InventoryOptions`: dmi runner config, `query_fwupd`, env function.
- `InventorySnapshot`: schema version, taken_at, host, `sections`; `to_json_pretty`, `from_json_str`, Opaque conversion, save/load/list in `snapshot.rs`.
- `Sections`: cpu, memory, gpus, pci_devices, board, bios, firmware, drives, network, usb, kernel, os, modules. Every leaf is a `Reading<T>`.
- `cpu`: `collect`, `Cpu`, `CpuThread`, `CpuCache`, `HybridCores`, `parse_cpuinfo`.
- `memory`: `collect`, `parse_dmidecode_memory`, `parse_meminfo_kb`, EDAC and SPD decode.
- `pci`: `collect`, `PciDevice`, `PciLink`, `is_pci_address`, `parse_link_speed`, `evaluate_degradation`.
- `gpu`: `collect`, the driver block, `parse_nvidia_smi`, `normalise_bus_id`, `parse_nvidia_version`, `parse_nvidia_gpu_info`, `parse_vulkaninfo_summary`, `gpu_cmdline_params`, `VULKANINFO_ARGV`.
- `drives`: `collect`, `Drive`, `Transport`, `transport_from_path`, `parse_vpd_pg80`.
- Other collectors: `network` (including `parse_ethtool_info` and `parse_ethtool_supported_speeds`), `usb`, `firmware` (`parse_fwupd_devices`), `board`, `kernel` (taint), `os` (`parse_os_release`), `modules` (`parse_proc_modules`).
- `ids`: `PciIds` and `UsbIds`, loaded from `pci.ids` and `usb.ids`.
- `diff`: `diff(&old, &new) -> Vec<Change>`, `Change{path, kind, old, new, class, notable}`, `ChangeKind`, `ChangeClass`, `notable()`, `VOLATILE_FIELDS`.

## Remaining limitations
- GPU firmware list, driver events and update check are empty (see the gaps above).
- NVIDIA data depends on the `nvidia-smi` CLI, not NVML.
- Vulkan identity depends on `vulkaninfo`.
- fwupd is queried by CLI, and only when it is already running.
- Memory timings exist only for DDR4.
- The only "server" case is the arm64-style CPU test; there is no full server or ARM machine fixture.
- On this machine's real run, the RTX 3080 Ti link shows `degraded=Some(true)` with the idle-downshift note: 5.0 GT/s now against 16.0 GT/s max, and a gen3 root port (max 8.0 GT/s) upstream. That is expected idle behaviour, not a fault.

## Requests for hypsicare-core
- Retry `EAGAIN` inside `SysRoot::open_fd`. This is the existing request; it is the reason masked `Unavailable(Error)` diffs are tolerated in the determinism test.
- Optionally, add a callback-capable `ScriptedCommandRunner` so tests can cancel mid-run without a wrapper.

## Final results
- `cargo fmt -p hypsicare-inventory --check` is clean.
- `cargo clippy -p hypsicare-inventory --all-targets -- -D warnings` is clean.
- `cargo test -p hypsicare-inventory` is green on two runs: 37 unit, 9 diff, 3 golden, 11 machines, 8 proptests, 5 regressions, 4 snapshot and 1 doctest, 78 in total.
- The real-machine example still runs and shows the RTX 3080 Ti with its PCIe link information.