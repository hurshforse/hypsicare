# Compatibility matrix

This document records what Hypsicare has been verified on, and at which level. It is built only from files in
this repository. Where the evidence does not exist, the entry says so. Nothing here is a promise that an untested
combination works.

Evidence sources:

- `docs/evidence/host/` (README and run outputs): the single physical machine used for hardware checks.
- `docs/evidence/install/results.md` and `install/*.log`, `install/raw/`: container install, launch, upgrade and
  removal per distribution.
- `docs/evidence/build/` (`ARTEFACTS.md`, `repro.md`, `SHA256SUMS`): build artefacts and a reproducibility check.
- `docs/evidence/SUMMARY.md` and `docs/evidence/evidence.json`: the automated suite and the end-to-end evidence lines.
- `crates/*/tests/fixtures/`: simulated machines (listed in section 6).
- `docs/evidence/KNOWN_LIMITATIONS.md`: verification gaps and known limits.

## 1. Verification levels

| Level | Meaning |
|---|---|
| **A** | Physical hardware verification: the code ran on a real machine with the hardware in question. |
| **B** | Virtual machines or containers: the code ran in a container or VM. No physical hardware of that kind was involved. |
| **C** | Simulated tests: fixture trees, scripted tools or fake clients, a software GPU adapter (llvmpipe). |
| **D** | Untested: no evidence in the repository. A "not verified" entry is level D. |

A cell that mixes levels names each level it uses. Levels are never merged into a single "works" claim.

## 2. Summary table

Distribution rows describe what was verified for that distribution. Container rows used the distribution's
container image, not its installed desktop. The Nobara row is the development host: it is the only physical
machine in the evidence.

| Distribution | Build | Package install | Launch | Headless GUI render | Recorder | Real sensors | GPU tests |
|---|---|---|---|---|---|---|---|
| Fedora | **B**: RPM and tarball built in a `fedora:latest` container (Fedora Linux 45 userland). | **B**: RPM installed in the container; install, upgrade 0.1.0 to 0.1.1 and removal completed without failure. | **B**: `--version` checks, `hypsicared --once`, MCP stdio round trip in the container. | **B**: overview rendered headless with software Vulkan (`gui-screenshot`). | **B**: a one-sample session via `--once` only; a long recording was not run here. | **D**: not verified (no hardware in the container). | **D**: software Vulkan installed, GPU engine tests not run in this image. |
| Nobara (development host, Fedora-based, kernel 7.3.8-201.nobara.fc44) | **A**: release build on the host; `release-build` step ok in `SUMMARY.md`. | **D**: no package was installed on the host. Packages were installed in containers only. | **A**: release binaries run on the host (`--once`, a 20 s recording, MCP read-back). Run from build output, not from an installed package. | **C**: offscreen render with the software renderer. The live overview screenshot was taken on the host but with the software renderer, so it is C on A hardware. | **A**: 20 s recording at 1 s sampling, clean stop, no gaps. | **A**: CPU, board, disk, NIC and NVIDIA GPU sensors read on this machine (see section 3). | **A**: bounded real-GPU smoke run (section 5). **C**: the suite's GPU tests on the software adapter. |
| Debian | **B**: `.deb` built in a `debian:stable` container (Debian 13, trixie). | **B**: `.deb` installed in the container; install, upgrade and removal completed without failure. | **B**: as Fedora. | **B**: as Fedora. | **B**: one-sample session only. | **D**: not verified. | **D**: not verified. |
| Ubuntu | **D**: not built on Ubuntu. The Debian-container `.deb` was reused. | **B**: the Debian-built `.deb` installed in an `ubuntu:latest` container (Ubuntu 26.04.1 LTS); install, upgrade and removal completed without failure. | **B**: as Fedora. | **B**: as Fedora. | **B**: one-sample session only. | **D**: not verified. | **D**: not verified. |
| Arch | **B**: `.pkg.tar.zst` built in an `archlinux:latest` container. | **B**: package installed in the container; install, upgrade and removal completed without failure. | **B**: as Fedora. | **B**: as Fedora. | **B**: one-sample session only. | **D**: not verified. | **D**: not verified. |
| CachyOS | **D**: not built on CachyOS. The Arch-container package was reused. | **B**: the Arch-built package installed in a `cachyos:latest` container; install, upgrade and removal completed without failure. | **B**: as Fedora. | **B**: as Fedora. | **B**: one-sample session only. | **D**: not verified. | **D**: not verified. |
| Other | **D** | **D** | **D** | **D** | **D** | **D** | **D** |

Notes on the table:

- "Launch" in the container rows means the installed binaries start and answer: version checks for the GUI, daemon,
  MCP server and helper; one daemon sample; an MCP `initialize` and `tools/list` over stdio (13 tools); a headless
  screenshot. No container ran a long recording.
- Container install results are from commit `b668aca`. Each install ran an upgrade from 0.1.0 to 0.1.1 with user
  data preserved, and a removal that left user data under `HYPSICARE_HOME`. The results file lists no failures.
- Container base images are not pinned by digest in the test scripts. The digests used are recorded in
  `docs/evidence/install/results.md`.
- The Ubuntu and CachyOS rows install packages built on another distribution's container. This shows that the
  packages install and run there. It does not show that they build there.

## 3. Hardware matrix

Each row says which level applies and what was exercised. "Not exercised" lists what is missing.

### 3.1 CPU

| Vendor | Level | What was exercised | Not exercised |
|---|---|---|---|
| AMD | **A** for collection and sensors on AMD Ryzen 9 3950X (16 cores) on the Nobara host: CPU metrics, `k10temp` temperature channels. | Metric collection and the 20 s recording. | The CPU stress and benchmark engines on real hardware. They are opt-in (`HYPSICARE_HW_TESTS=1`) and were not run. Multi-socket numbering is a heuristic (limitation 48). |
| Intel | **C**: fixture tree `crates/hypsicare-collect/tests/fixtures/intel_laptop` and inventory fixture `intel-laptop-hybrid`. | Collectors and inventory parsing against fixture files. | Any Intel CPU on real hardware: **D**. |

### 3.2 GPU

| GPU | Level | What was exercised | Not exercised |
|---|---|---|---|
| NVIDIA, driver `nvidia` 615.78.08 (GeForce RTX 3080 Ti, 12 GiB) | **A** on the Nobara host. Inventory (GPU, driver, VRAM); GPU sensors (temperature 30 to 33 C over the recording); Vulkan identity; bounded real-GPU smoke run (section 5). | The bounded smoke run only. | Full-power load (see section 5). Thermal behaviour under sustained load. The kernel-module flavour (open or proprietary) is not recorded in the evidence. |
| NVIDIA, open kernel module | **D** | Nothing recorded. | Everything. |
| NVIDIA without NVML | **C**: fixture tree `crates/hypsicare-collect/tests/fixtures/nvidia_no_nvml`. | Collector fallback when NVML is absent. | On real hardware: **D**. |
| AMD | **C**: fixture tree `crates/hypsicare-collect/tests/fixtures/amd_desktop` (the `amdgpu` collector is verified against fixtures only, limitation 7). | Collectors against fixture files. | Any AMD GPU on real hardware: **D**. |
| Intel (`i915`, `xe`) | **C**: fixture tree `crates/hypsicare-collect/tests/fixtures/intel_laptop`; the `i915` and `xe` collectors are verified against fixtures only. | Collectors against fixture files. | Any Intel GPU on real hardware: **D**. |
| Software (llvmpipe, Mesa 26.3.2, LLVM 22.1.8) | **C**: used for the suite's GPU tests (known-answer matrix, GPU compute and VRAM rows), for all 19 demo screenshots, and for the headless GUI renders in the containers (B). | GPU compute, VRAM and render paths on a CPU-backed Vulkan adapter. | Any real GPU behaviour. |

### 3.3 Storage

| Type | Level | What was exercised | Not exercised |
|---|---|---|---|
| SATA SSD | **A** for inventory and disk metrics: the host has two SATA block devices (`sda` and `sdb`); `sda` is reported non-rotational. Disk metrics (`disk.sda.*`) recorded during the 20 s recording. | Inventory and I/O metrics. | SMART health on this machine: no SMART result from the host is in the evidence. Storage write and verify engines on real hardware (opt-in, not run). |
| SATA HDD | **C**: `crates/hypsicare-health/tests/fixtures/smartctl/sata_hdd_pending_sectors.json`, and `drive_in_standby.json`. | Parsing and classification of fixture output. | Any HDD on real hardware: **D**. |
| NVMe | **C**: `crates/hypsicare-health/tests/fixtures/nvme/` (identify and SMART logs, including an old field-name variant) and `smartctl/nvme_*.json`. | Parsing and thresholds against fixtures. | NVMe on real hardware: **D**. No NVMe device is present in the host evidence. |
| USB storage | **C**: `smartctl/usb_stick_no_smart.json`, `usb_bridge_unsupported.json`. | Unsupported-bridge and no-SMART handling. | USB storage on real hardware: **D**. Host USB controllers are listed in the inventory (**A**), but no USB storage device was used. |

### 3.4 Network

| Type | Level | What was exercised | Not exercised |
|---|---|---|---|
| Ethernet | **A** for interface metrics on the Nobara host (one wired interface, `enp4s0`: speed, duplex, carrier, counters). **C** for the known-answer probe: a clean loopback run and a lossy DNS proxy run (`known-answer-matrix/net-guided`). | Interface counters, link state and the guided DNS probe on loopback. | Network probes against real destinations: the host run ran no network probes (`host/README.md`). Per-process bandwidth is unsupported (limitation 50). |
| Wi-Fi | **C**: the `hypsicare-net` tests cover `wlx`-named interfaces. | Name classification and parsing through tests. | Any Wi-Fi interface on real hardware: **D**. |

### 3.5 Sensors

| Sensor | Level | What was exercised | Not exercised |
|---|---|---|---|
| CPU temperature (`k10temp`), board and ACPI sensors (`gigabyte_wmi`, `acpitz`) | **A** on the Nobara host (metric ids are present in the recording). | Readings during the 20 s recording and the `--once` run. | Sensors on other boards. |
| NVIDIA GPU temperature | **A** on the Nobara host (30 to 33 C during the recording). | Readings in the recording. | Thermal stop under load on real hardware (see section 5). |
| Sensor loss mid-recording | **C**: `concurrency/sensor-loss` (a `temp1_input` file is deleted during recording). | Missing values are recorded as unavailable, never as zero. | Real sensor loss on hardware: **D**. |
| Thermal stop | **C**: exercised with a fake sensor (limitation 5). | Stop logic. | With a real temperature rise: **D**. |
| Sensors on the other fixture machines | **C**: fixture trees listed in section 6. | Parsing only. | **D** on real hardware. |

## 4. Display servers

| Server | Level | What was exercised | Not exercised |
|---|---|---|---|
| Wayland | **D** for windowed operation. **C** for offscreen rendering (software Vulkan, headless). | Offscreen rendering and screenshots. The display server is detected and shown in the Hardware view (tested in `hypsicare-app`). | Windowed runs were made only on private KWin virtual desktops (one NVIDIA card); they are not part of the repository evidence. Other compositors, a real monitor and the clipboard are untested. |
| X11 | **D** for windowed operation. **C** for offscreen rendering. | As the offscreen part of Wayland. | No window was opened under X11. |

The development host ran its headless checks with `DISPLAY` and `WAYLAND_DISPLAY` unset. The desktop session type
of the host is not recorded in the evidence.

## 5. Real-hardware runs and what was not run

Full-power hardware stress tests were **not** run on the development machine. The repository treats them as
opt-in (`HYPSICARE_HW_TESTS=1`, `HYPSICARE_SOAK=1`, see `docs/TESTING.md`), and they put full load on the machine. They
were not run without the owner's explicit opt-in. Consequently, the following are unproven on real parts: thermal
behaviour, throttling and failure detection under sustained maximum load.

The bounded real-GPU smoke run that was done (`docs/evidence/host/gpu-smoke.json`, about 6 s in total) is:

- Moose Bench, Calf preset: 300 frames at 1280x720 offscreen, with an integrity pass (two renders bit-identical).
  The file marks this run as **not comparable** with a full run (1800 frames). Yearling, Bull, Monarch and the
  Extreme density were not rendered on hardware.

That was the earlier moose scene. The feathered Hypsi Bench scene (scene revision 1) was later timed on an RTX 3080 Ti
at all four presets and run at full length, offscreen, at 1080p, 1440p and 4K. Scene revision 2 (the iridescent
shading) was timed with the frame profiler at 1080p, 1440p and 4K on the same card, not at full length, and its
integrity check matched at 1080p and 4K. Scene revision 3 has not been timed at full length on that hardware.
Scene revision 4 (the current scene) has not been timed on the RTX 3080 Ti.

On one AMD Radeon integrated GPU (Renoir, RADV), revisions 3 and 4 were timed by median whole frame: 1080p about 31.5 ms
on revision 3 and 32.5 to 34.8 ms on revision 4, and 1440p about 98 ms and 102.5 ms. On the same GPU one 8K still was
rendered and read back correctly. A 10-frame 8K profiling run there ended in a GPU reset (driver "ring gfx timeout")
and a "GPU device lost" error. 8K has no measured frame time, no completed benchmark run and no integrity check. The
Extreme density was rendered on hardware only in that 8K still, and was not benchmarked.
- VRAM test: 64 MiB, zero mismatches.
- GPU compute: about 2 s sustained, 8187 verified executions, zero mismatches.

The other real-machine runs are bounded: `hypsicared --once`, a 20 s recording at 1 s sampling, one MCP
read-back over stdio, one live overview screenshot, and the report export of that recording.

## 6. Simulated machines (fixture trees)

These are simulated machines, not verification on hardware.

| Crate | Fixture tree | Files | Simulated machine |
|---|---|---|---|
| `hypsicare-collect` | `amd_desktop` | 119 | AMD desktop (sysfs, procfs, boot and etc trees). |
| `hypsicare-collect` | `intel_laptop` | 104 | Intel laptop. |
| `hypsicare-collect` | `minimal_vm` | 20 | Minimal virtual machine. |
| `hypsicare-collect` | `nvidia_no_nvml` | 39 | NVIDIA GPU without NVML. |
| `hypsicare-health` | `nvme` | 4 | NVMe identify and SMART logs. |
| `hypsicare-health` | `smartctl` | 13 | SMART output: SATA SSD and HDD, NVMe, USB bridge and stick, standby, self-test, failed status. |
| `hypsicare-inventory` | `amd-desktop-nvidia` | 265 | AMD desktop with an NVIDIA GPU. |
| `hypsicare-inventory` | `intel-laptop-hybrid` | 305 | Intel laptop with hybrid graphics. |
| `hypsicare-inventory` | `qemu-vm-minimal` | 58 | Minimal QEMU virtual machine. |

## 7. Init systems

| Init system | Level | What was exercised | Not exercised |
|---|---|---|---|
| systemd | **B** for file layout: the `hypsicared.service` unit is installed in all container packages, its `ExecStart` path exists, and no enablement link is shipped. **D** for running as a service. | The unit file's presence and paths, in containers. | The unit was never loaded into systemd. No host service was started (limitation 9). The daemon ran in the foreground on the host. |
| OpenRC | **C**: one inventory test (`hypsicare-inventory/tests/machines.rs`) detects OpenRC from a fixture. | Detection of the init system. | Services on a real OpenRC system: **D**. |
| runit | **D**: detection code exists in `hypsicare-inventory` and `hypsicare-sysmgmt`, with no test in the repository. | Nothing verified. | Everything. |
| s6 | **D**: detection code exists in the same crates, with no test in the repository. | Nothing verified. | Everything. |
| Other or none | **D**: the code reports "no supported init system" (`hypsicare-app`, Services view). Not tested. | Nothing verified. | Everything. |

Non-systemd code paths exist. They are not verified beyond the single OpenRC fixture test.

## 8. Privileged helper and polkit

| Item | Level | What was exercised | Not exercised |
|---|---|---|---|
| Helper packaging | **B**: binaries and helper names are 0755 root:root, no setuid, no file capabilities, policy and desktop files installed, and the policy's `exec.path` entries exist. Checked in every container install. | Modes, paths and links in the packages. | - |
| Helper refusal logic | **C**: `e2e_08_helper_boundary` refuses privileged verbs without root (exit 4), refuses 26 of 26 hostile argument vectors before any execution, and enforces the per-class install names. | Refusal paths with the real helper binary, unprivileged. | - |
| Helper class check in containers | **B**: `helper-class-enforced` ended ok in each container (a `dmi-read` name refuses `smart-read`). | As stated. | - |
| Polkit prompt and `pkexec` | **D**: never exercised for real. | Nothing. | The authentication dialog, the grant path and a real privileged action. Limitation 2. |

## 9. AI clients (MCP server)

The MCP server is `hypsicare-mcp`. It has 13 tools. HTTP and stdio transports are implemented.

| Client or path | Level | What was exercised | Not exercised |
|---|---|---|---|
| Claude Desktop and Claude Code over stdio | **C** for protocol behaviour: scripted clients drive the real server binary over stdio, including grants, revocation, expiry, hostile logs and the secret sweep. **B** for the `initialize` and `tools/list` round trip in each container. | Protocol and security behaviour with a scripted client. | A live Claude Desktop or Claude Code session. **D**. Client-specific quirks (tool-name handling, schema strictness, timeouts) are untested (limitation 3). |
| Remote connectors over HTTP | **C**: HTTP authentication (401 without or with a wrong token, token in URL refused), foreign `Origin` and `Host` refused (403), and HTTP grants. | Server-side HTTP checks with a scripted client. | A live remote connector. `GET /mcp` answers 405 (no SSE stream), so clients that need a stream may not work (limitation 35). The token and tunnel flow is print-only and untested against a real tunnel (limitation 37). **D**. |
| ChatGPT | **D** | Nothing. | Any connection from ChatGPT. |

Each MCP `tools/call` is recorded in an audit file. The audit trail records counts and redactions, not what was
disclosed (limitation 38).

## 10. Build and reproducibility

- The release artefacts for 0.1.0 are listed with SHA-256 digests in `docs/evidence/build/ARTEFACTS.md`.
- Two builds from one `git archive` in two directories gave bit-identical output (`docs/evidence/build/repro.md`).
  Both builds ran on the same host, user and `CARGO_HOME`. The check shows the build does not depend on the
  checkout path. It does not show that another machine or toolchain produces the same bytes (limitation 6).
- The Nobara host ran the full suite on rustc 1.98.1 with commit `353b0f0`. The suite ran 2490 tests with 0 failed and 0
  failed and 15 ignored tests (`docs/evidence/SUMMARY.md`). The ignored tests are soaks and hardware tests that
  were deliberately not run. The host README records that later commits changed one test file, documents and
  evidence files only.

## 11. Contributing verification results

The repository does not define a formal process for submitting hardware reports, and it contains no report template.
The steps below use commands and variables that exist in the repository.

- Read `docs/TESTING.md` before running anything that loads the machine. The hardware and soak tests are opt-in.
- Routine checks are `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo test --workspace` (`docs/DEVELOPER_GUIDE.md`, section 14.1).
- A bounded one-sample run of the daemon and an MCP read-back are described in `docs/evidence/host/README.md`.
- Before publishing any output, remove host names, account names, drive serials, MAC addresses, UUIDs and mount
  points. The identifier checks described in `docs/evidence/host/README.md` show the kind of material to look for.

Results that are reported should state the distribution and version, the kernel, the CPU, the GPU and driver, the
session type, and the level (A, B or C). Results that repeat a claim in this document should not be recorded as
A-level unless real hardware ran the test.

## 12. Not confirmed

These points are not confirmed by the repository evidence:

- Any windowed run on X11, on a Wayland compositor other than KWin, or on a real monitor (level D). The KWin virtual-desktop runs of section 4 are not part of the repository evidence.
- The polkit prompt and any real privileged action through `pkexec` (level D).
- A live connection from Claude Desktop, Claude Code, a remote connector or ChatGPT (level D).
- Full-power stress on any machine, including the development host (not run).
- Real AMD, Intel, NVIDIA open-module, NVMe, HDD, USB storage and Wi-Fi hardware (level C or D only).
- Any distribution other than the five container images and the host, including "other" (level D).
- systemd service start and runit, s6 and other init systems on a running system (level D).
- Builds of the Ubuntu and CachyOS packages on their own distribution (not built there).
- SMART health output from the host's SATA SSD (not in the evidence).
- The kernel-module flavour (open or proprietary) of the NVIDIA driver on the host.
- The desktop session type of the development host.
