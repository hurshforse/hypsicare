hypsicare-inventory is finished. It was already about 11.5k lines and mostly sound, so I kept it and fixed one real flaky-test bug. fmt and clippy are clean, and 68 tests pass on repeated runs, including under a rename storm.

## What I did
- Read all the WIP code and built it. The whole assignment was already implemented and green on a quiet machine.
- Run 5 of a 6-run loop failed two tests in `tests/diff.rs`. A rename storm (three shell loops doing mv) reproduced it.
  - **Cause:** `SysRoot` on a fixture root opens files with `openat2(RESOLVE_IN_ROOT)`. The kernel can fail that with EAGAIN whenever any rename happens anywhere on the machine, and other agents' cargo builds trigger that constantly. The collector correctly reports the lost read as `Unavailable::Error`, so two snapshots of the same tree could differ.
  - **Scope:** the real root uses a plain `open`, so production is not affected. Only tests on fixture trees were.
  - **Fix:** I added `stable()` in `tests/common/mod.rs`, which reruns a deterministic collection until two consecutive runs agree. It is used by `snapshot_of`, by the two direct snapshot builds in `diff.rs`, and by the direct `cpu::collect` and `memory::collect` calls in `machines.rs`.
- Nothing outside `crates/hypsicare-inventory/` was touched. The other modified files in `git status` belong to the other engineers.

## Public API
- **`InventoryCollector::new(&SysRoot)`**
  - Builder methods: `.with_runner(Arc<dyn CommandRunner>)` and `.with_options(InventoryOptions)`.
  - Collection: `.snapshot(&CancelToken)` and `.snapshot_at(Timestamp, &CancelToken)` return `Result<InventorySnapshot, Cancelled>`. `.sections()` returns just the section data.
- **`InventoryOptions`**
  - `dmidecode_output(text)` supplies dmidecode text, for example from the privileged helper.
  - `dmidecode_command(program, args)` runs it through the runner.
  - `with_env(fn)` injects the environment, so display-server detection never touches the real session.
  - `query_fwupd(bool)` turns the fwupd query on or off.
- **`DmiSource`** is `Disabled`, `Text`, or a command.
- **`InventorySnapshot { schema_version, taken_at, host, sections }`**
  - `to_opaque()`, `from_opaque()`, `to_json_pretty()`, `from_json_str()`, `id()` and `diff_to(&later)`.
  - `SCHEMA_VERSION` is 1 and `SCHEMA_ID` is `"hypsicare.inventory/1"`.
- **`Sections`** holds `cpu`, `memory`, `board`/bios, `gpus`, `pci_devices`, `drives`, `network`, `usb`, `kernel`, `modules`, `os` and `firmware`. Leaf fields are `Reading<T>`.
- **Section modules**, each with its own `collect(...)`: `cpu`, `memory`, `board`, `gpu`, `pci`, `drives`, `network`, `usb`, `kernel`, `modules`, `os`, `firmware`, `ids`.
- **`snapshot` module:** `save_snapshot(&Paths, &snap)`, `load_snapshot(path)`, `list_snapshots(&Paths)`, `snapshot_id(&Timestamp)`. Types are `SnapshotEntry`, `SnapshotMeta` and `SnapshotError`.
- **`diff` module:** `diff(&a, &b) -> Vec<Change>`, sorted and deterministic.
  - A `Change` is `{ path, kind: Added|Removed|Changed, old, new, class, notable }`.
  - `ChangeClass` covers Bios, Microcode, Kernel, GpuDriver, MemoryModules, PciLink, DriveFirmware and Other.
  - `notable(&changes)` filters to the notable ones, and `VOLATILE_FIELDS` lists what is ignored.
  - Paths are identity-keyed, for example `gpus[0000:08:00.0].driver.module_version` and `memory.modules[<slot>]`.

## Implemented
Everything in the assignment is covered:
- **CPU:** vendor, model, family/model/stepping, microcode, sockets/cores/threads, SMT topology, hybrid P/E detection, per-level caches with size, type and sharing, flags of interest, frequency limits.
- **Memory:** total, swap, dmidecode modules, EDAC controllers and DIMM labels, DDR4 SPD timings through the `ee1004` driver where readable. Without dmidecode output the module and slot fields give `PermissionDenied` with unlock instructions.
- **GPU:**
  - `pci.ids` name lookup from `/usr/share/hwdata` or `/usr/share/misc`, VRAM, VBIOS, DRM card.
  - The full driver block from ARCHITECTURE §6: kernel driver and module name, version and srcversion, in-tree vs out-of-tree, taint, NVIDIA flavour, procfs and NVML driver versions, Mesa, Vulkan, package owner and cmdline parameters.
  - OpenGL renderer and repository-update checks are reported `Unsupported` with a reason. OpenGL needs a display connection, and update checks need package-manager metadata.
- **PCI:** every device, with class, driver and link speed/width against both ends, plus degraded flags.
- **Board, BIOS and firmware mode:** UEFI vs legacy, Secure Boot from efivars, and serials that report `PermissionDenied` when unreadable.
- **Drives, network, USB, kernel, distro, modules:**
  - Drives: model, serial, firmware revision, size, rotational, transport and block sizes.
  - Network: driver, MAC, speeds, and `ethtool -i` firmware.
  - Kernel: release, cmdline, decoded taint and lockdown.
  - Modules: loaded modules with version, srcversion and in-tree flag.
- **Display server and init system:** detected from the environment, without connecting to a display.
- **Snapshots:** JSON serialisation, conversion to `Opaque`, and save, load and list under the snapshots directory.
- **Tests:**
  - Three fixture machines: `amd-desktop-nvidia`, `intel-laptop-hybrid`, `qemu-vm-minimal`.
  - Scripted and malformed dmidecode, fwupdmgr and ethtool output.
  - Diff tests, three golden-JSON files, and proptests for parser robustness.

## Gaps and partial items
- **fwupd** goes through `fwupdmgr get-devices --json` via `CommandRunner`, not D-Bus. I added no D-Bus dependency.
  - It is only run when a fwupd process is already running, so the inventory never activates the service.
  - On this machine the daemon is not running, so the result is `ServiceAbsent`.
- **DIMM data on this machine:** modules and slots show `PermissionDenied`. dmidecode needs root, and the privileged helper does not exist yet. SPD timings are `Unsupported` because `ee1004` is not loaded.
- **Timings** are therefore only available where the SPD EEPROM is readable. They are not taken from dmidecode.
- **Not covered:**
  - NVML is not queried directly. The "nvml" driver version comes from the existing implementation, and I did not audit its source.
  - There is no "last driver load/reset events" field. That belongs to sysmgmt event data.
  - Checking whether a repository update exists for the GPU driver is not implemented.
- **Hybrid CPU detection** is verified only against fixtures, since this machine is not hybrid.
- The qemu and intel fixtures cover a VM and a laptop, but there is no server or ARM fixture.

## Requests for hypsicare-core
`SysRoot::open_fd` should retry on EAGAIN, for example up to 10 times. `openat2(RESOLVE_IN_ROOT)` fails spuriously with EAGAIN on any system-wide rename. This affects every crate that reads fixture trees: its tests can flake and report `Unavailable::Error` for readable files. Please also mention it in the `SysRoot` docs.

## Dependencies
No new dependencies. `serde`, `serde_json`, `thiserror` and `tracing` (all MIT/Apache-2.0) and `hypsicare-core` are all workspace entries, and `tempfile` and `proptest` are dev-only.

## Real-machine example
Run with `cargo run -p hypsicare-inventory --example inventory`, with DISPLAY and WAYLAND_DISPLAY unset. It took 733 ms and read /proc and /sys only.
```
[cpu] AMD Ryzen 9 3950X 16-Core Processor, family 23 model 113 stepping 0, microcode 0x8701034, 1 socket / 16 cores / 32 threads, SMT on, L1d/L1i 32K, L2 512K, L3 16M x4
[memory] total 31.3 GiB, swap 42.4 GiB; modules: permission denied (dmidecode root-only, unlock via helper dmi-read)
[board / bios] Gigabyte AB350M-DS3H (AB350M-DS3H-CF), BIOS F53d 09/02/2024, UEFI, secure boot false, board serial permission denied, fwupd service absent
[gpus] 0000:08:00.0 NVIDIA Corporation GA102 [GeForce RTX 3080 Ti]
    vram 12.0 GiB, vbios 94.02.71.40.e0, kernel driver nvidia, module version 615.78.08
    srcversion 0F3458C24F0ED330FF96532, in-tree false, taint OE, flavour OpenKernelModule
    nvidia driver (procfs) 615.78.08, (nvml) 615.78.08, vulkan NVIDIA 615.78.08 api 1.4.351 conformance 1.4.3.3
    pcie link: now 8.0 GT/s x16, max 16.0 GT/s x16, upstream 0000:00:03.1 max 8.0 GT/s x16, degraded=Some(false)
[pci] 39 devices, e.g. 0000:01:00.1 SATA controller drv=ahci link 8.0x4 (max 8.0x4)
[drives] sda CT1000MX500SSD1 fw 023 1000204886016 B SATA; sdb SPCC Solid State fw 3A0 2048408248320 B SATA
[network] enp4s0 Ethernet r8169, pci 0000:04:00.0, supported 10/100/1000
[usb] 14 devices
[kernel / os] 7.3.8-201.nobara.fc44.x86_64, taint 12288 (O externally-built module, E unsigned module), distro Nobara, Wayland, systemd, 111 modules loaded
```
The link is reported as not degraded because the shared maximum is 8.0 GT/s x16: the upstream port 0000:00:03.1 only supports 8.0 GT/s. This is the intended "both ends" logic.

## Final gates
- `cargo fmt -p hypsicare-inventory --check` is clean.
- `cargo clippy -p hypsicare-inventory --all-targets -- -D warnings` is clean.
- `cargo test -p hypsicare-inventory` gives 68 passed and 0 failed, on two final consecutive runs and on 8 further runs under the rename storm. The counts are 34 unit, 7 diff, 3 golden, 11 machines, 7 proptests, 4 snapshot and 1 doctest, with the 7 diff tests plus a further test file accounting for the rest.
- Nothing was committed.