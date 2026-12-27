# Hypsicare

![Hypsicare logo](assets/logo/hypsicare-256.png)

Hypsicare is a diagnostics suite for Linux desktops. It records hardware and OS data in the background,
runs bounded stress and health tests, and helps you reconstruct what happened before a crash or reboot.
Anything it cannot measure is shown as a missing state, never as zero. A finished test reports
"No errors detected" or leaves evidence worth investigating. Hypsicare does not certify hardware, and a
recording that stops is not proof that Linux crashed.

The suite has these programs:

- `hypsicare`: the desktop window. Hypsi Bench, the GPU benchmark, runs inside it.
- `hypsicared`: the background recorder.
- `hypsicare-mcp`: an MCP server that lets an AI assistant read the data you choose to share.
- `hypsicare-helper`: a small privileged helper, started through `pkexec`, with four fixed read-only or
  self-test verbs for drives and memory modules.

## Status

Version 0.1.0, first release. Every view in the navigation is implemented. Some parts are verified only
with fixtures, scripted commands or synthetic data, and the GUI has been run in windows only on private KWin
(Wayland) virtual desktops. The
[known limitations](#known-limitations) section and
[docs/evidence/KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md) list them. The evidence behind
the release is summarised in [docs/RELEASE_VERIFICATION.md](docs/RELEASE_VERIFICATION.md).

## Core workflow

1. **Start recording.** The recorder samples metrics and events in the background and writes them to a
   local store.
2. **Run tests.** Use Stability, Hypsi Bench, the network tests or the responsiveness probe. Every finished
   test is saved to the results store, with or without a recording. With a recording running, the sensor
   readings around the test are kept too.
3. **Come back after a crash or reboot.** Open Investigate > Previous run to see what the last recording
   that did not end cleanly contains.
4. **Inspect, share or export.** Use Investigate for the timeline and incident view. Use Share > AI access
   to let an AI client read data over MCP, or Share > Export to write Markdown files.

## Features

The window groups its views the same way the navigation does. `Ctrl+1` to `Ctrl+8` select a group.

| Group | View | What it does |
|---|---|---|
| Monitor | Overview | Live cards, top processes and recent notable events. |
| Monitor | Processes | Read-only process table with CPU, memory, GPU and disk per process where available. The per-process network column always reads "unsupported". |
| Monitor | Hardware | Inventory sections, driver details, snapshots and snapshot comparison. |
| Test | Stability | Component checklist (CPU, RAM, storage, GPU, VRAM), presets and a live run panel. |
| Test | Hypsi Bench | GPU benchmark with feather rendering at 720p, 1080p, 1440p, 4K and 8K, a benchmark or stress mode, and a result card. |
| Test | Results | All saved test results, with a comparison of two results and a baseline mark. |
| Health | Storage | Device tree, SMART or NVMe health, and drive self-tests. Hypsicare never writes to raw devices. |
| Health | Board | Grouped motherboard sensors with mapping confidence, EDAC, PCIe AER and machine-check sources. |
| System | Devices | Devices with driver, module, firmware and state, plus evidence and proposed changes. Changes are shown for you to run yourself; "Apply" is disabled. |
| System | Services | systemd units with filters and detail. Start, stop, restart, enable and disable each need confirmation. |
| System | Events | Unified event log with filters, a density strip and a detail drawer. |
| System | OS stability | Findings grouped by novelty, plus a responsiveness probe (it writes a small temporary block to disk). |
| Network | Network | Interface cards, routes, connections and a guided network test. |
| Investigate | Timeline | Time-aligned lanes with zoom, pan and range selection. |
| Investigate | Previous run | What the last unterminated recording shows. It does not claim that Linux crashed. |
| Investigate | Incident | Four questions with evidence and suggested next tests. |
| Share | AI access | Sharing status, a grant wizard, a redaction preview, revoke, and the MCP audit trail. |
| Share | Export | Markdown export of the selection or of everything retained, after a preview. Redaction is on by default. |
| Settings | Settings | Recorder, Interface, Tests, Privacy, Paths and About. |

Stability presets are Quick check (5 min), Sustained (1 h), Alternating load / idle (20 min) and Custom.
For sustained heat generation, select **Stability → GPU compute → Heat stress** and set the duration.
Select CPU, RAM and VRAM in the same checklist to run them together. Heat stress keeps floating-point
work queued on the GPU. The actual load depends on the adapter, power limits and competing jobs.
Use Burst or Sustained for checked calculations. The heat run reports completed work without verifying
numerical accuracy.

A temperature limit (default 90 C) is on by default: CPU and RAM tests stop at the CPU sensor, and GPU
compute and VRAM tests stop at the GPU core sensor. Storage tests have no temperature limit. Storage tests
either read and compare a file or device without writing, or run a bounded write test that uses a
temporary file and deletes it. Hypsi Bench in Stress mode also stops itself at 90 C on the GPU and after at
most 60 minutes, and its result says so when no GPU temperature sensor could be read.

## Supported distributions and verification

Hypsicare is built for glibc-based x86_64 Linux. The package specification also lists aarch64, which was
never built or tested. The binaries need the glibc of the container they were built in: 2.44 for the Fedora
and Arch packages, 2.39 for the Debian package.

The release install check (`cargo xtask verify-install`) builds the packages in Fedora, Debian, Arch
containers and installs them in Fedora, Debian, Ubuntu, Arch and CachyOS containers (the Ubuntu and CachyOS
rows reuse the Debian and Arch packages). It then launches, upgrades (0.1.0 to 0.1.1) and removes each
package. The recorded result, [docs/evidence/install/results.md](docs/evidence/install/results.md), shows
every step of all five distributions completing without a failure, for commit `b668aca`. Containers are
not desktops: no package was installed on a physical machine, and no GUI window was opened.

Hardware testing so far used one machine with one NVIDIA GPU. The AMD and Intel GPU code paths are tested
with fixtures only. For the full picture, see [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md).

## Install

Packaging files live in `packaging/`:

- `hypsicare.spec` for RPM-based systems.
- `PKGBUILD` for Arch Linux.
- `install.sh` and `uninstall.sh` for the generic tarball.
- The polkit policy, the desktop file, the AppStream metainfo and the systemd user unit.

Packages are produced with `cargo xtask dist`, and the output goes to `target/dist/`. The release
packages are the ones built in the distribution containers; a package built on your own machine needs your
glibc and is not a release artefact. [docs/BUILD.md](docs/BUILD.md) has the commands, the install layout
and the recorded results.

From the unpacked tarball, run this as root:

```sh
sudo sh install.sh
```

Packages install under `/usr` only. Nothing is enabled or started.

To build from source, use a clean export of the repository ([docs/BUILD.md](docs/BUILD.md), sections 3
and 5). A plain build looks like this:

```sh
cargo build --locked --release -p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper
```

The toolchain is set by `rust-toolchain.toml` (Rust 1.98 or newer).

## Quick start

Open the window:

```sh
hypsicare
```

Try it without recording anything. `--demo` uses synthetic data and reads or writes nothing on this
machine:

```sh
hypsicare --demo
hypsicare --view previous_run
```

Start the recorder. Use the "Start recording" button in the window, or run it from a terminal:

```sh
hypsicared --detach        # background recorder in its own session
hypsicared status          # show the state; add --json for JSON
hypsicared stop            # end the session cleanly
```

Run a quick check. Open Test > Stability, choose Quick check (5 min) and start it. Results appear under
Test > Results.

After a restart, open Investigate > Previous run. It reads the stored recording, so it shows only what
the recorder saved. A recording that stops is not proof that Linux crashed. Sudden power loss can lose the
newest unsaved data. The default checkpoint is 5 s.

To start the recorder at login, run this after installing a package:

```sh
systemctl --user enable --now hypsicared.service
```

The unit is never enabled automatically.

## Safety and privacy

- Normal use needs no root. Drive and memory reads that need root go through `pkexec` and
  `hypsicare-helper`, which accepts four fixed verbs: `smart-read`, `smart-selftest`, `nvme-log` and
  `dmi-read`. Each verb has its own installed name and polkit action under `/usr/libexec/hypsicare/`, and
  polkit asks for authorization every time. The helper has no verb for services; system-scope service
  actions use systemd's own polkit prompt.
- Nothing is sent anywhere unless you turn on sharing.
- AI access is off until you start a grant. The AI integration is read-only, opt-in, revocable and
  audited. A grant lasts 15 minutes, 1 hour (the default), 24 hours, or until you revoke it. You see a
  redaction preview before you confirm. The audit log is `mcp-audit.jsonl` in the state directory.
- Redaction removes identifiers (host and account names, addresses, serials, Wi-Fi names, secrets) from
  exports. For AI clients it is a choice per grant: a new grant shows identifying details as recorded unless
  you tick "Hide identifying details from AI clients" in the wizard, while recognised passwords, tokens and
  keys stay hidden. It is best effort, not a guarantee: review the preview before you share anything.
  [docs/SECURITY.md](docs/SECURITY.md) describes the model and its gaps, and
  [docs/MCP_SETUP.md](docs/MCP_SETUP.md#4-redaction) the AI setting.
- The window does not open a network port. `hypsicare-mcp` serves stdio by default. The HTTP mode is
  opt-in, listens on loopback by default, and needs a bearer token that `hypsicare-mcp token show` prints
  once. HTTP has no TLS.
- Export writes Markdown files to a folder you choose, after a preview. Redaction is on by default and
  can be turned off after a confirmation.
- Results are evidence worth investigating. They are not certification.

## Connecting an AI assistant

Print a ready configuration with `hypsicare-mcp`:

```sh
hypsicare-mcp print-config claude-code
hypsicare-mcp print-config claude-desktop
```

The MCP server offers 13 read-only tools, including `list_sessions`, `get_previous_run`,
`get_incident_report`, `list_test_results` and `search_events`. It reads only the data that a grant
allows. It does not run commands or change settings. [docs/MCP_SETUP.md](docs/MCP_SETUP.md) has the setup
steps and states which connections were tested. In short: the real server binary was driven by scripted
clients over stdio and HTTP, and no live Claude or ChatGPT client was ever connected to it.

## Optional external tools

Hypsicare runs without any of these. Each one adds data. Missing tools appear as a state in the views, not
as zero.

| Tool (package) | Used by | What it unlocks |
|---|---|---|
| `smartctl` (smartmontools) | Storage view, `hypsicare-helper` | SMART attributes, health and self-tests. Read without privileges first; a read that needs root goes through the helper after you confirm. |
| `nvme` (nvme-cli) | `hypsicare-helper` | NVMe health log. |
| `iw` (iw) | Network view | Wi-Fi link details. Without it the view says "iw not available". |
| `dmidecode` (dmidecode) | `hypsicare-helper` | SMBIOS memory information (`dmi-read`). |
| `fwupdmgr` (fwupd) | Hardware view | Firmware list. Queried only while fwupd is running. |
| `pkexec` (polkit) | `hypsicare-helper` | Authorization for the privileged drive and memory reads and self-tests. |

Some other tools are used when present: `journalctl` for journal events, `nvidia-smi` for NVIDIA GPU data,
`vulkaninfo` for a Vulkan summary, and `resolvectl` for DNS state.

## Known limitations

The complete, grouped list is [docs/evidence/KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md). The
ones that matter most when you use the program:

- **Windows were tested in one setup.** The GUI ran in windows on private KWin (Wayland) virtual desktops on
  one machine with one NVIDIA card. Other compositors, X11, a real monitor, the clipboard and other graphics
  cards are untested. Most other GUI testing was offscreen with a software renderer.
- **The polkit prompt was never exercised.** The helper's refusal paths are tested; a real authentication
  dialog was not. That covers the Storage "Unlock SMART read" and self-test buttons and the Hardware
  "Unlock" for memory module details. The latter is enabled only when `pkexec` and the packaged helper are
  installed; otherwise the view shows the command to run yourself.
- **Hypsi Bench.** The feathered scene was run on a software Vulkan adapter and on one RTX 3080 Ti (frame
  timings of all four presets; full-length runs of 1080p, 1440p and 4K). The previous moose scene used different
  geometry and shaders. Its scores and hardware results do not transfer. The full-length runs and the 720p timing
  were made before scene revision 2 (the shading of revision 2 and later) and do not carry over to it. Revision 2
  was timed with the frame profiler at 1080p, 1440p and 4K on the RTX 3080 Ti, and its integrity check matched at
  1080p and 4K.
  Revisions 3 and 4 were also timed on one AMD Radeon integrated GPU (Renoir, RADV), median whole frame: 1080p
  about 31.5 ms on revision 3 and 32.5 to 34.8 ms on revision 4; 1440p about 98 ms and 102.5 ms. Revision 4 is
  the current scene. The 8K preset has no measured frame time, no completed benchmark run and no integrity check.
  One 8K still was rendered and read back correctly on the AMD GPU, but a 10-frame 8K profiling run there ended in
  a GPU reset and a "GPU device lost" error. On an integrated GPU an 8K run can make the driver reset the GPU, which
  can end the desktop session. The app warns before an 8K run starts.
- **Stress tests.** The CPU, RAM, storage, GPU and network engines were run only in bounded form on real
  hardware. Thermal behaviour and failure detection under sustained maximum load are unproven.
- **GPU coverage.** The live evidence is one NVIDIA machine, plus one AMD integrated GPU for Hypsi Bench. AMD and
  Intel collectors are tested with fixtures. The VRAM and GPU compute tests need a real Vulkan adapter. The Vulkan
  API version is not shown.
- **Devices.** "Apply" is disabled on a real machine; proposed commands are shown for you to run.
- **Temperature limit.** It is enforced only when the relevant sensor can be read (the CPU sensor for CPU
  and RAM tests, the GPU sensor for GPU tests). The run says when it could not be enforced. Storage tests
  have none.
- **Network.** The guided test does not use traceroute-style probing, and one destination cannot separate
  ISP, transit and destination faults. Per-process bandwidth is unsupported.
- **Previous run.** Only a kernel panic, a reset watchdog, a fatal machine check or a pstore panic dump is
  fatal evidence. An oops or a lockup alone reads "Possible crash, not established". MCP and the Markdown
  export see only the recorded store, so they can say "not queried" where the window shows a verdict that
  used the live journal.
- **Redaction.** It is heuristic. A few log forms that quote an account name are recognised only after the
  name is learned from another line (see [docs/SECURITY.md](docs/SECURITY.md)). The privacy names you add in
  Settings apply to exports and Copy as Markdown, not to `hypsicare-mcp`. With a grant's redaction off, AI
  clients see identifiers as recorded.
- **Overview ranges.** The Overview holds only what the window itself sampled (raw samples for about 50
  minutes at a 1 s interval, then one-minute averages, at most 24 hours). A longer range is filled in from
  the active recording; without one the graphs reach back only to when the window started and the page
  says so.
- **Recorder settings.** Changes to the total cap, the free-space reserve and a raised session cap apply
  from the next session. The window reports which settings were deferred.
- **MCP over HTTP.** The server sends single JSON responses and has no event stream (`GET /mcp` answers
  405). The remote token and tunnel flow was never tested against a real tunnel.
- **Power loss.** The last seconds after the newest checkpoint can be lost. Hard power loss durability
  could not be tested on the development machine.

## Documentation

- [docs/USER_GUIDE.md](docs/USER_GUIDE.md): using the window and the recorder, view by view.
- [docs/MCP_SETUP.md](docs/MCP_SETUP.md): connecting an AI assistant, and what was and was not tested.
- [docs/BUILD.md](docs/BUILD.md): building, packaging, installing and the recorded install results.
- [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md): what was verified on which distribution and hardware.
- [docs/SECURITY.md](docs/SECURITY.md): the threat model, the privileged helper, redaction and its limits.
- [docs/TESTING.md](docs/TESTING.md): running the tests, and the opt-in hardware tests.
- [docs/DEVELOPER_GUIDE.md](docs/DEVELOPER_GUIDE.md): code layout and how to extend it.
- [CONTRIBUTING.md](CONTRIBUTING.md) and [CHANGELOG.md](CHANGELOG.md).
- [docs/RELEASE_VERIFICATION.md](docs/RELEASE_VERIFICATION.md): the evidence behind the 0.1.0 release.
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): the architecture contract and the rules every crate follows.
- [docs/UI_DESIGN.md](docs/UI_DESIGN.md): the screens, navigation and states.
- [docs/MOOSE_BENCH_CONCEPT.md](docs/MOOSE_BENCH_CONCEPT.md): the current feather workload and the original concept.
- [docs/SHADERS.md](docs/SHADERS.md): the WGSL shaders.
- [docs/evidence/](docs/evidence/): test counts, packaging and host evidence, and
  [KNOWN_LIMITATIONS.md](docs/evidence/KNOWN_LIMITATIONS.md); the engineering review reports are in
  [docs/evidence/reviews/](docs/evidence/reviews/).
- [packaging/BUILD.txt](packaging/BUILD.txt): the raw command sequence behind the release artefacts.
- [packaging/THIRD-PARTY-NOTICES.md](packaging/THIRD-PARTY-NOTICES.md): third-party licences.

## Licence

Hypsicare is free software under the GNU General Public License, version 3 or later
(GPL-3.0-or-later). See [LICENSE](LICENSE). Third-party licences and notices are in
[packaging/THIRD-PARTY-NOTICES.md](packaging/THIRD-PARTY-NOTICES.md).

## Artwork

The Hypsicare logo is artwork by the project owner. The logo files are in `assets/logo/`. The Hypsi Bench
scene and the stills in `assets/artwork/` are procedural and original to the project: nothing is loaded
from external model or texture files.
