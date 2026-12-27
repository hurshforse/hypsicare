# Hypsicare user guide

<p align="center">
  <img src="../assets/logo/hypsicare-256.png" alt="Hypsicare logo" width="128">
</p>

This guide explains what Hypsicare does, how to install and start it, and how to use each view.
It describes the behaviour of the code in this repository at version 0.1.0. Where a feature is incomplete,
the guide says so. Where a statement could not be confirmed, it is marked **not yet verified**. The
complete list of known limitations is [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md). Windowed
runs were made only on private KWin (Wayland) virtual desktops on one machine with one NVIDIA card; most other
testing used an offscreen renderer and screenshots. A problem that shows only with another compositor, on X11,
with another graphics card, on a real monitor or in clipboard use would not have been seen.

Related documents: [README.md](../README.md), [BUILD.md](BUILD.md), [COMPATIBILITY.md](COMPATIBILITY.md),
[ARCHITECTURE.md](ARCHITECTURE.md), [UI_DESIGN.md](UI_DESIGN.md), [MCP_SETUP.md](MCP_SETUP.md)
(connecting AI clients), [SECURITY.md](SECURITY.md), [TESTING.md](TESTING.md),
[DEVELOPER_GUIDE.md](DEVELOPER_GUIDE.md), [MOOSE_BENCH_CONCEPT.md](MOOSE_BENCH_CONCEPT.md).

## Contents

1. [What Hypsicare is and is not](#what-hypsicare-is-and-is-not)
2. [Installing and first run](#installing-and-first-run)
3. [Reading the interface](#reading-the-interface)
4. [The recorder](#the-recorder)
5. [Monitor: Overview, Processes, Hardware](#monitor)
6. [Test: Stability, Hypsi Bench, Results](#test)
7. [Health: Storage, Board](#health)
8. [System: Devices, Services, Events, OS stability](#system)
9. [Network](#network)
10. [Investigate: Timeline, Previous run, Incident](#investigate)
11. [Share: AI access, Export](#share)
12. [Settings](#settings)
13. [Workflow: investigating an intermittent crash](#workflow-investigating-an-intermittent-crash)
14. [Overclocking and stability diagnostics](#overclocking-and-stability-diagnostics)
15. [Known limitations](#known-limitations)
16. [Troubleshooting and FAQ](#troubleshooting-and-faq)
17. [Where data lives and how to delete it](#where-data-lives-and-how-to-delete-it)

---

## What Hypsicare is and is not

Hypsicare is a Linux desktop diagnostics and stability suite. It has four parts:

- `hypsicare`: the graphical application. It shows live readings, inventory, test results and the recorded history.
- `hypsicared`: a background recorder. It writes sensor readings, events and test records to disk so that you can
  look back at a period later, including after the window was closed.
- `hypsicare-mcp`: a read-only server for AI assistants. It only shows data you have explicitly shared (see [AI access](#ai-access)).
- `hypsicare-helper`: a small privileged helper. It runs only fixed commands, and only through `pkexec`, when you
  confirm an action that needs root (for example reading SMART data).

Hypsi Bench is the 3D GPU benchmark inside the application.

Hypsicare is:

- a tool for collecting measurements and listing evidence worth investigating;
- local. Nothing is sent anywhere unless you enable sharing and create a grant.
- read-only by default. Normal use does not need root.

Hypsicare is not:

- a certification of hardware, a board or a power supply. A finished test that finds nothing says
  **No errors detected**, which is not a statement that the hardware is good.
- a repair tool. It never writes to raw devices, edits partitions, repairs filesystems, changes clocks,
  firmware or drivers silently, or kills processes.
- a remote monitoring service or a cloud service.
- proof of a cause. A finding is "evidence worth investigating", with a confidence level.

## Installing and first run

### Install

Hypsicare is distributed as source and as release packages built from this repository.

- Packages for Fedora (RPM), Debian and Ubuntu (deb) and Arch and CachyOS (pacman) and a generic tarball
  are described in [BUILD.md](BUILD.md), with the install, upgrade and removal commands. Installing in a
  container image was verified for all five distributions ([COMPATIBILITY.md](COMPATIBILITY.md)); no
  package was installed on a desktop in the evidence.
- Generic tarball: `sudo sh install.sh` from the unpacked directory installs under `/usr` (as root, or with
  `DESTDIR` set). It does not enable or start the recorder.
- Build from source: [BUILD.md](BUILD.md), section 3.

The installed files include `/usr/bin/hypsicare`, `/usr/bin/hypsicared`, `/usr/bin/hypsicare-mcp`,
`/usr/libexec/hypsicare/hypsicare-helper` with one hard link (a copy in the deb) per polkit action
(`hypsicare-helper-drive-read`, `hypsicare-helper-drive-selftest`, `hypsicare-helper-dmi-read`), a polkit
policy with three actions, the `hypsicared(1)` man page, and the systemd user unit
`/usr/lib/systemd/user/hypsicared.service`. The unit is never enabled by a package.

Optional tools. Each one unlocks a part of the interface. Without it, the affected view shows a state, not an error:

| Tool | What it enables |
|---|---|
| `smartmontools` (`smartctl`) | SMART health and self-tests for ATA and NVMe drives (SCSI self-tests are shown as unsupported) |
| `nvme-cli` | NVMe log pages |
| `iw` | Wi-Fi details in the Network view |
| `dmidecode` | DIMM and SMBIOS details in Hardware |
| `fwupd` | Firmware state in Hardware |
| `polkit` | Authorization prompts for privileged reads and actions |

The install script names these same optional tools.

### Command-line options of `hypsicare`

```text
hypsicare [--demo] [--home DIR] [--session ID] [--view NAME] [--theme system|dark|light|black] [--scale PERCENT|auto]
hypsicare --version | --help
```

- `--demo`: start with synthetic data. Nothing on the machine is read or changed. Use it to see every screen.
- `--home DIR`: use this directory for data and settings instead of the default locations (overrides `HYPSICARE_HOME`).
- `--session ID`: select a recorded session at start.
- `--view NAME`: open a view at start. Names are the view slugs, such as `overview`, `processes`, `hardware`,
  `stability`, `moose_bench`, `results`, `storage`, `board`, `devices`, `services`, `events`, `os_stability`,
  `network`, `timeline`, `previous_run`, `incident`, `ai_access`, `export`, `settings`. The title also works
  (case and spaces ignored).
- `--theme system|dark|light|black`: override the theme for this run only. It is not saved. `system` follows the
  desktop's colour scheme; in demo and screenshot mode it is dark. `black` (or `darker`) is Deep night.
- `--scale PERCENT|auto`: override the interface size (50 to 300 %, or automatic) for this run only.
- `--screenshot VIEW OUT.png WxH` renders one view to a file. It is a development aid.

### First run

On first start, the Overview shows a short welcome. It says what Hypsicare is and that you should start recording
before you test. You can dismiss it. The recording continues when you close the window. After a restart it only
starts again if start on login is on (Settings > Recorder), and a shutdown ends the session.

The Overview and the Hardware, Storage and Network views show capability states for anything that is missing
(for example `smartctl not available` or `needs permission`). Read the state text; it names the cause and, where
one exists, the command that fixes it.

## Reading the interface

### Layout

The window has a top bar, a left rail with the views, the active view, and a status bar. The window can be made as
small as 480 x 480.

**The menu.** The button with three bars at the top left hides and shows the rail in a wide window, and your choice is
saved. In a window narrower than 960 points the rail is a menu that opens over the page from that button; it closes when
you pick a view, press `Esc` or click beside it. Its foot holds the size and theme controls.

**Small windows.** Nothing is lost in a small window, it is arranged differently:

- A list with a details panel (Processes, Devices, Services, Results and others) shows one of the two at a time. Pick a
  row, or **Show details**, to open the details, and **Back to the list** (or `Esc`) to return. Opened with the
  keyboard, the details start on **Back to the list** and going back returns to the row.
- Tables leave out their least important columns and say which. The details of a row still have the values.
- Stability shows **Set up** and **Live run** as two pages.
- Pages scroll up and down, each on its own. `Tab` scrolls the page to the control it moves to, and the arrow keys in a
  table take the page along with the row.
- The top bar shortens its texts and may put the time range on a second row. **Stop all** stays visible while
  tests run. The previous-run banner becomes one line in a small or low window; point at it for the whole sentence.

**First window.** It opens at 1280 x 800. On a screen that has no room for that with a title bar and a panel (1366 x 768,
or a Full HD screen scaled to 125 % or more) it opens maximised.

**Theme and size.** The buttons at the right of the status bar (in a small window: at the foot of the menu) choose
System, Light, Dark or Black and make the interface larger or smaller. Black (Deep night) is darker than Dark, with a
true black window; System never picks it. Settings > Interface has the same choices with
explanations. A small window cannot be enlarged without limit (in a 480 x 480 window the most is 150 %); your choice is
kept and applies again when the window is larger.

- **Top bar**: the recorder pill, the running-tests chip with **Stop all**, and the time range selector (shown on
  Overview, Board and Stability, the screens that follow it). A view with a text filter (Devices, Events, Processes,
  Results, Services and AI access) has its own search field, and `Ctrl+F` goes to that field.
- **Recorder pill**: `Not recording`, `Recording HH:MM:SS · size · saved N s ago`, or `Recorder unreachable`.
  The pill has a **Start recording** button when recording is off. While tests are starting, the chip reads
  `starting tests...` and still offers **Stop all**.
- **Previous-run banner**: appears when the newest recorded session did not end with a clean stop. Its wording is
  `The previous recording (<session>) did not end cleanly: <when>.` It offers **Review previous run** and **Dismiss**.
  The banner never says that Linux crashed.
- **Rail**: 19 views in 8 groups. Badges show problems: a red dot for verified errors, an amber mark for suspected
  findings, or a count.
- **Status bar**: sampling interval, frame rate and recorder overhead, then the size and theme controls. The frame
  rate reads `UI 30 fps` once it is measured. `UI idle` means the window has been drawn only now and then, because
  nothing has changed; hover over it for the explanation.

Keyboard shortcuts (from the code):

| Key | Action |
|---|---|
| `Ctrl+1` to `Ctrl+8` | go to a rail group; press again to step through its views |
| `Ctrl+R` | start or stop recording |
| `Ctrl+F` | search: the search field of the view on screen |
| `Tab`, then arrows and `Enter` | a table is one `Tab` stop: `Up`, `Down`, `Page Up`, `Page Down`, `Home` and `End` move the row, `Enter` picks or opens it; `Left` and `Right` close and open a branch in the process tree |
| `Ctrl++` / `Ctrl+-` | make the interface larger or smaller |
| `Ctrl+0` | automatic interface size |
| `Ctrl+.` | stop all running tests, and cancel tests that are still starting |
| `Esc` | close a dialog (answers "no") or the menu, or go back to a list; in Hypsi Bench, one step back |
| `F11` | Hypsi Bench: full screen on and off |
| `Tab` / `Shift+Tab` | move to the next or previous control |

### Data states

When a value cannot be shown, the interface shows one of these states. The text is the same everywhere.
A missing value is never shown as `0`, and an empty graph never looks like an idle machine.

| State | Shown as | Meaning |
|---|---|---|
| Value | the number, with its unit | a measured value |
| Not present | `not present` | this machine has no such device or sensor |
| Unsupported | `unsupported` | the driver or kernel does not expose it |
| Needs permission | `needs permission` | readable only by root; the tooltip shows the command that unlocks it |
| Tool missing | `<tool> not available` (or `tool not available`) | an optional program is not installed or its service is not running |
| Waiting | `waiting` | no sample yet ("No sample yet") |
| Gap | `gap` | no data was recorded for this period; the tooltip gives the times and the reason |
| Asleep | `asleep` | the device is in a low-power state; Hypsicare does not wake it just to read it |
| Read failed | `read failed` | the read failed; the tooltip gives the detail |
| Unavailable | `unavailable` | a reason this version does not know |

Graphs draw a gap as a break with a hatched band, never as a line to zero.

### Test verdicts

Each finished test shows one verdict:

| Verdict | Meaning |
|---|---|
| **No errors detected** | the test ran to completion and found no errors. This is not a certification. |
| **Errors verified — N** | a deterministic check found N errors (for example a known-answer mismatch) |
| **Problems detected — N** | the test completed and found N problems that are not known-answer mismatches (for example packet loss). Read the findings for the evidence. |
| **Interrupted — reason** | the test stopped early, for example by you or because the recording ended |
| **Could not run — reason** | the test itself could not run correctly |
| **Unsupported — reason** | prerequisites are missing (for example no hardware GPU) |
| **Unknown outcome** | written by a newer version of Hypsicare |

Neither wording is a certification. **No errors detected** applies to the run that produced it, under the conditions
of that run.

Findings carry a confidence chip:

- **Verified**: established by a deterministic check or an unambiguous record.
- **Suspected**: the evidence points this way, but other explanations remain.
- **Uncertain**: weak or conflicting evidence.

A chip of `Verified` does not mean the cause is known. It means the observation itself is solid.

### Confirmation dialogs

Any action that changes the system or starts load first opens a dialog. The dialog shows the exact command or
action and says what will happen. It then says one of these:

- `No password prompt follows.` for actions that run only inside Hypsicare.
- `A system password prompt (pkexec) will follow. Hypsicare never sees the password.` for root actions.
- A polkit prompt from systemd, for system-scope service actions.

Cancelling does nothing.

## The recorder

### What it records

While recording, `hypsicared` writes an append-only session to disk. A session contains:

- metric samples from these collectors: `cpu`, `memory`, `hwmon` (board and drive temperatures, fans, voltages),
  `disk`, `net`, `gpu`. The `process` collector (process counts) is off by default;
- kernel and journal events at or above `notice` severity by default. Events with a diagnostic tag are kept regardless;
- service state changes (polled every 15 s by default);
- inventory snapshots: one at session start, and re-checked every 60 s;
- test records and annotations you add, including the start and finish of tests run from the GUI.

The network monitor is off by default. When enabled with `--net-monitor`, it reads interface state. It sends probes
only with `--net-probes` (the gateway and the DNS resolver).

### It keeps running when the window closes

The recorder is a separate process. Closing the window does not stop it. Use the recorder pill or `Ctrl+R` to stop it,
or `hypsicared stop` from a terminal. The recorder ends a session cleanly on a stop request. On a termination signal
it records a `Signal` end. When the system shuts down, it records `Shutdown`.

### Checkpoints and what can be lost

- Data is flushed and synced to disk at each checkpoint. The default checkpoint period is 5 seconds
  (range 1 to 3600 seconds, `--checkpoint`).
- Sudden power loss can lose the newest data that was not yet checkpointed. The last few seconds of unsaved data can
  be lost. Hard power loss itself could not be tested on the development machine.
- A killed process (for example `SIGKILL`) keeps the data up to the last checkpoint. In the end-to-end kill tests
  the last saved sample was 51 ms before the kill in one run, and at most 249 ms over 25 kills. These were
  measured on one test machine and are not a guarantee.
- A torn final frame is detected and ignored when the session is read again.

### Disk limits, rotation and retention

Defaults (from the recorder configuration):

| Setting | Default | Meaning |
|---|---|---|
| metric interval | 1 s | how often samples are taken (250 ms to 10 s) |
| checkpoint | 5 s | how often data is synced |
| session cap | 512 MiB | a single session stops recording metrics at this size |
| total cap | 4 GiB | finished sessions are removed, oldest first, to stay under this |
| retention | 30 days | finished sessions older than this are removed |
| free space reserve | 1 GiB | below this free space the recorder keeps events and stops writing metrics |

- A session is written as a series of segments. Segments rotate by size. Readers can read across segments.
- Retention runs in the background. The newest unterminated session is never removed, so an interrupted recording stays
  available for [Previous run](#previous-run).
- When a cap or the free-space reserve is reached, the recorder drops to events only and writes a gap entry that says why.
  It does not crash.

### Overhead

The recorder review (wave 2a) measured these values in a release build on one test machine, over 10-second runs.
The CPU figure is a percentage of one core. These are measurements from one machine, not a guarantee. The known
limitations list gives about 2 % of one core at 1 s sampling and 5 % at 0.25 s; the GPU collector (up to 60 ms
per sample) dominates at short intervals:

| Scope | Interval | CPU (recorder reported) | Write rate | RSS |
|---|---|---|---|---|
| Collectors only | 1 s | about 1.4 % | about 10.5 kB/s | about 32 MiB |
| Collectors only | 0.25 s | about 4.6 % | about 41 kB/s | about 32.5 MiB |
| Full default daemon (events, services, inventory) | 1 s | about 1.3 % | about 10.5 kB/s | about 50 MiB |
| Full default daemon (events, services, inventory) | 0.25 s | about 3.9 % | about 41 kB/s | about 49 MiB |

CPU time of child tools (`journalctl`, `systemctl`, inventory tools) is not included in these figures.
The GUI shows the live overhead in the status bar and in Settings.

### The `hypsicared` command line

```text
hypsicared [run] [OPTIONS]     run the recorder in the foreground (default)
hypsicared status [--json]     show the state of a running recorder
hypsicared stop                end the session cleanly and stop a running recorder
hypsicared --version | --help
```

`run` options:

| Option | Meaning |
|---|---|
| `--detach` | start in the background (own session, output to `hypsicared.log` in the state directory) and return |
| `--config PATH` | read settings from this TOML file (default: the `[recorder]` table of `config.toml` in the config directory) |
| `--interval DUR` | sampling interval, `250ms` to `10s` (`500ms`, `2s`, or milliseconds as a number) |
| `--checkpoint SECS` | checkpoint period in seconds, 1 to 3600 (default 5) |
| `--collectors LIST` | comma-separated: `cpu,memory,hwmon,disk,net,gpu,process` |
| `--event-severity S` | record events at least this severe (default `notice`); events with a diagnostic tag are always recorded |
| `--no-events` | do not follow journald or the kernel log |
| `--no-services` | do not track service state changes |
| `--no-inventory` | do not take inventory snapshots |
| `--net-monitor` | also run the network monitor (passive unless `--net-probes`) |
| `--net-probes` | let the network monitor probe the gateway and the DNS resolver |
| `--no-record` | start idle and wait for a start request |
| `--once` | take one sample batch and one inventory, write a session and exit |
| `--sysroot PATH` | read `/proc`, `/sys` and `/etc` from this directory instead of `/` (testing) |

Exit codes for `run`: `0` stopped as asked, `1` failed, `2` usage error, `3` another recorder is already running,
`4` stopped with problems.

`status` prints whether the recorder is running, its state, its session and its overhead. `--json` prints the same
as JSON. If nothing runs, it prints `hypsicared is not running`.

The environment variable `HYPSICARE_HOME=<dir>` moves all data, config, runtime and state directories under `<dir>`.

Example, recording with a 500 ms interval and no process scan:

```sh
hypsicared run --interval 500ms --collectors cpu,memory,hwmon,disk,net,gpu
```

### Settings file

The recorder reads the `[recorder]` table of `config.toml` in the config directory. Other tables in that file belong
to the GUI and are ignored by the recorder. The keys are:

```toml
[recorder]
interval_ms = 1000               # 250 to 10000
checkpoint_secs = 5              # 1 to 3600
record_events = true
record_metrics = true
max_session_mib = 512            # cannot be zero; leave out for no cap
max_total_mib = 4096             # cannot be zero; leave out for no cap
retention_days = 30              # at least 1; leave out for no age limit
min_free_mib = 1024
collectors = ["cpu", "memory", "hwmon", "disk", "net", "gpu"]
net_monitor = false
net_monitor_probes = false
event_min_severity = "notice"
event_rate_per_sec = 100.0
event_burst = 400
event_summary_interval_ms = 5000
service_poll_secs = 15           # 0 disables service tracking
inventory_check_secs = 60        # 0 disables re-snapshotting
```

Unknown keys inside the `[recorder]` table are an error. The GUI's Settings view writes this table and keeps the
other tables untouched.

Some changes apply only to the next session: `max_total_mib`, `min_free_mib` and a raised `max_session_mib`. A lowered
session cap and the checkpoint period apply at once. The Settings view tells you which changes are deferred. Changes to
the network monitor and event severity need a recorder restart. After a size cap is reached, the recorder re-reads the
other sessions' sizes every 10 s, so recording can resume up to 10 s after room exists.

### Start recording

- From the GUI: the recorder pill's **Start recording** button, or `Ctrl+R`. If no recorder runs, the GUI starts
  `hypsicared --no-record` in the background and then starts the recording.
- From a terminal: `hypsicared run` in the foreground, or `hypsicared run --detach`.
- Starting a test from the Stability view also offers **Start recording too** when the recorder is off. Without a
  recording the test still runs and its result is still saved (see [Results](#results)); the recording adds the sensor
  readings and events around it.

### Start at login

The shipped systemd user unit runs `/usr/bin/hypsicared run`. It restarts on failure, except for exit codes 2, 3 and 4.

```sh
systemctl --user enable --now hypsicared.service    # start now and at login
systemctl --user disable --now hypsicared.service   # stop and remove from login
systemctl --user status hypsicared.service
```

The Settings view offers the same enable and disable actions. It shows the exact command in a confirmation dialog first.
The unit is not enabled by the package install.

### Running without systemd

Start the recorder yourself:

```sh
hypsicared run --detach      # runs in its own session; output goes to <state>/hypsicared.log
hypsicared status
hypsicared stop
```

`<state>` is `~/.local/state/hypsicare` unless the XDG or `HYPSICARE_HOME` settings change it.
Nothing is started at login in this mode. Add the command to your session startup if you want that.

---

## Monitor

### Overview

Six live cards: **CPU**, **GPU**, **Memory**, **VRAM**, **Disk**, **Network**. Each card shows the current value, a
sparkline over the selected range, and minimum, average and maximum. Secondary readings depend on the device
(for example CPU frequency, temperature, power and throttle count; GPU temperature, clock, power and fan).
Beside the big figure, Memory and VRAM say *used*, Disk says *busy time* and Network says *download*.

- Click a card to open a full-width detail graph, with per-core or per-device series toggles.
- **Time range** presets: 1 min, 5 min, 15 min, 1 h, 6 h, 24 h. The window keeps raw samples for about 50 minutes at a
  1-second interval and one-minute averages beyond that, for at most 24 hours. It holds only what it sampled itself. A
  longer range reaches back into the active recording; without a recording the graphs reach back only to when the
  window started, a line above the cards says so, and **Start recording** is offered.
- **Sampling interval** presets: 0.25 s, 0.5 s, 1 s, 2 s, 5 s, 10 s.
- **Top processes** (five rows) links to Processes.
- **Recent notable events** (five rows, warnings and worse) links to Events. While a recording is active the rows come from
  that recording; otherwise from the journal of the current boot (read with `journalctl`, bounded and reused for about
  45 s). When neither can be read, the card says why instead of showing an empty list.
- A reading that has not updated for `max(3 × interval, 3 s)` is shown as `waiting`, not as the last value. If the
  sampler stalls, a red banner appears.

### Processes

A searchable table of processes:

- Columns: name, PID, user, CPU %, memory, GPU %, VRAM, disk I/O, network, service or unit, cgroup. A column for which
  this computer has no source (for example GPU or network) is left out. When the window is narrow, the note above the
  table names the columns it hides.
- **Tree** or **flat** view. In tree view, sorting orders the children of each parent only.
- Click a header to sort. Clicking cycles big-first, small-first, and off. Unavailable values sort last.
- Options: **Hide kernel threads** (on by default), **Pause**, **Expand all**, **Collapse all**, and **GPU users only**
  (disabled when GPU data is not available).
- The table refreshes every 2 seconds in a background job. A failed refresh shows a `refresh failed` chip over the old data.
- Selecting a row opens a side panel with the full command line (with a copy button), unit, slice and cgroup,
  state, user, parent and children, threads, and CPU. **Open unit in Services** jumps to the unit.
- The Network column is always `unsupported`: there is no per-process network source yet.
- The related-events list in the side panel uses the same event source as the Overview (the active recording, or
  the current boot's journal).
- Hypsicare does not kill, renice or otherwise change processes.

### Hardware

A read-only inventory, as collapsible sections:

- CPU and topology, caches, memory modules and timings, GPU, PCIe devices, motherboard, BIOS/UEFI, firmware (fwupd),
  drives, network adapters, USB devices, and kernel, distribution and drivers (taint flags, command line, loaded modules).
- **GPU driver** block for each card: kernel driver and module version, proprietary, open or in-tree module, Mesa,
  Vulkan and OpenGL versions, VBIOS, firmware files, package and update availability (a DKMS-built module names the
  package that owns its source). **Last driver reset** is always `unsupported`, because the kernel exposes no such
  value. Vulkan identity comes from `vulkaninfo`, NVIDIA data from `nvidia-smi` and NVML, and fwupd is asked only
  while it runs; memory timings exist only for DDR4.
- **PCIe devices** show the current and the maximum link speed and width, with one word for the link: `full link` when
  it runs as fast as the device can; `slot limit` when the port offers less than the device could use (nothing is
  wrong); `degraded`, flagged as a warning, when it runs below what the device and slot support. Hover for the reason.

Snapshots and compare:

- **Save snapshot** writes the whole inventory to `<data>/snapshots/`. The header shows the date of the newest readable snapshot.
- **Compare with** opens a menu of saved snapshots. Compare shows only what changed: added, removed and changed items, as
  old → new values, grouped by section. **Notable only** filters for changes such as BIOS, microcode, kernel, GPU driver,
  memory modules, PCIe link width and drive firmware.
- A snapshot file that cannot be read is listed as `read failed` and cannot be compared.

Root-only details:

- DIMM details (SMBIOS memory tables) need root. The view explains this and shows the exact command
  `pkexec /usr/libexec/hypsicare/hypsicare-helper-dmi-read dmi-read` with a **Copy command** button.
- **Unlock...** is enabled when `pkexec` and the packaged helper are both installed. It opens a confirmation that shows the
  command and says that a system password prompt follows; Hypsicare never sees the password. Without them the button is
  disabled and the view tells you to run the command in a terminal. The polkit dialog itself was never exercised in
  testing (only the helper's refusal paths were).
- Board, chassis and product serials and the product UUID show `needs permission`. The view offers no unlock action
  for them.

## Test

### Stability

Stress tests that load the CPU, RAM, storage and GPU, with verdicts. The view has three parts.

**Presets** (the buttons at the top):

| Preset | Duration | Notes |
|---|---|---|
| Quick check | 5 min | CPU stress and a RAM test side by side; with default settings the CPU test leaves the RAM workers their share, so the plan never asks for more threads than the CPU has |
| Sustained | 1 h | |
| Alternating load/idle | 20 min | alternates load and idle periods |
| Custom | as set | edited options |

**Components** (checklist on the left; options appear when a component is selected):

- **CPU**: stress kernels, working set, mode (sustained or other), threads.
- **RAM**: amount, patterns, stop-after, and memory locking (`mlock`, which needs a sufficient memlock limit; the test says
  when it could not lock).
- **Storage**: a read test of a file or a block device you can read, or a write test in a bounded temporary file in a
  directory you choose. The write test writes a file up to 64 MiB by default, then deletes it. `/tmp` is often RAM,
  so pick a directory on the disk you want to test. An unreadable device such as one that needs root shows
  `needs permission`, and nothing starts.
- **GPU** (compute) and **VRAM**: run only on a real Vulkan adapter. With a software renderer only, the view says
  the GPU tests need a hardware GPU and will report that they could not run.

**Global controls**: duration, stop on first error, temperature limit, and maximum errors. The temperature limit is on
by default at 90 C (adjustable from 40 to 115 C, or switch it off). CPU and RAM tests stop at the CPU temperature
sensor; GPU compute and VRAM tests stop at the GPU core sensor. Storage tests have no temperature limit. When the
sensor that a test watches cannot be read, the limit is not enforced for that test and the view and the result say so.
For GPU compute, VRAM and GPU stress tests the result also says when the sensor gave no reading for 3 seconds or
more, at the start or part-way through.

**Estimate line**: shows the threads, memory and disk writes the chosen tests will use, before you start.

**Start** opens a confirmation that lists every test and says that the machine will be heavily loaded and may become
slow. It names each test's duration, workers, stop conditions and temperature limit, and the memory it will take: for a
RAM test how much it locks (or fills, when memory locking is off) and how much is kept free, for a VRAM test how much
video memory. When installed or available memory is unknown, it says so instead of guessing. It states that
`No password prompt follows.` **Stop all** (`Ctrl+.`) ends every running test and also cancels tests whose start is
still pending; a start cancelled this way reports "stopped before the test started".

**Live run panel** (on the right): one lane per running test, with phase, progress, errors, time to first error,
rates, and a Stop button per lane. Graphs of temperature, power, clocks and throttling share a time axis. A missing
sensor is shown as a state, not as zero. A finished lane becomes a verdict row, with details.

**RAM coverage statement.** The RAM lane always states how much memory the test reached, in this form:

> covered X GiB of Y GiB installed; Z GiB not accessible while Linux is running

The memory that Linux is using, that other processes hold, that firmware reserves and the safety margin cannot be
reached from user space. Physical addresses cannot be chosen from user space either. If installed memory is unknown, the
sentence says so. The RAM safety margin is a percentage of installed memory that the test leaves free (default 15 %,
from 5 to 50, set in Settings > Tests). The test also never touches memory that the system reports as in use.

**When to use an offline memory test.** A RAM test inside Linux checks only the memory the kernel gives it. For
exhaustive coverage, boot a dedicated offline tester (for example MemTest86+ from its own boot medium) with the
system otherwise idle, and run several passes. The Stability view links to this guidance from the RAM lane.

Every finished test is shown as a verdict row and saved to Results, with or without a recording. With a recording running,
the sensor readings around the test are kept too (see [Results](#results)).

### Hypsi Bench

A 3D benchmark of a procedurally generated feathered dinosaur (a Hypsilophodon), whose feathers are drawn as
strands on the GPU through a Vulkan-capable adapter. The scene is deterministic: nothing is loaded from external model
or texture files. It is a different GPU workload from the Moose Bench of 0.1.0, so do not compare scores between them.

**Presets** (from the code; they set the whole quality profile):

| Preset | Resolution | Strands | Simulation | Shadows | Reflections | MSAA | Frames |
|---|---|---|---|---|---|---|---|
| 720p | 1280×720 | 150,000 | Guard | key 1024² | Off | ×2 | 1800 |
| 1080p | 1920×1080 | 600,000 | Guard | key 2048² | Body | ×4 | 1800 |
| 1440p | 2560×1440 | 2,000,000 | Full | key and rims 2048² | Body and fur | ×4 | 3600 |
| 4K | 3840×2160 | 6,000,000 | Full | key and rims 4096² | Body and fur | ×8 | 3600 |
| 8K | 7680×4320 | 16,000,000 | Full | key and rims 4096² | Body and fur | ×4 | 3600 |

Custom settings: feather mesh, strand density, simulation (Off, Guard, Full), shadows, reflections (Off, Body, Body and
fur), lighting quality, resolution, MSAA and frame count. 8K is also a custom resolution.

**8K is not yet verified.** It needs a strong discrete card with at least 4 GB of free video memory. Save your work
before you start an 8K run. On an integrated GPU an 8K run can make the driver reset the GPU, which can end the
desktop session. The app warns of this before an 8K run starts. There is no measured frame time for it yet, and no
8K benchmark or integrity check has completed.

**Looking around.** The preview, and the picture of a running benchmark or stress test, can be moved:

- Drag to turn. `Shift` and drag (or drag with the right or middle button) to move.
- `Ctrl` and the wheel (or a pinch) zooms. A plain wheel zooms only after you have clicked the picture; before that it
  scrolls the page.
- With the picture focused, the arrow keys turn, `Shift` and arrows move, `+` and `-` zoom, `Home` or `0` resets.
- Double-click or **Reset view** goes back to the standard view. Zoom buttons sit next to it. The idle preview also has
  **Pause rotation**, **Feather detail** and **Side view**.

Moving the view while a benchmark or stress run is timing frames changes the work the card does. The picture is then
labelled **VIEW MOVED**, the result notes how many frames were drawn from a moved view, Results does not compare that
run's frame rates or frame times, and **Save as baseline** is off. **Reset view** restores the picture, not the run's
comparability. An untouched run draws exactly the benchmark camera.

**Expand and full screen.** **Expand** fills the program window with the picture and a slim control strip under it.
**Full screen** (the button, or `F11`) fills the monitor. `Esc` goes back one step: out of full screen to the view it
was entered from, or from the expanded picture to the page. Going to another screen leaves the big view. In Expand the
strip stays. In full screen with no run, the strip hides after 3 seconds without pointer or keyboard input and comes
back on input. During a run it stays, so **Stop** is always in reach.

**Modes:**

- **Benchmark**: renders a fixed number of frames offscreen at the preset resolution, independent of window size and
  vsync. The simulation uses a fixed timestep of 1/60 s per frame, so frame *N* is the same picture on every machine.
  It reports frames per second, frame times, and the 1 % and 0.1 % lows.
- **Stress**: loops the scene until you press Stop, or for at most 60 minutes. It stops itself when the GPU reaches 90 C
  and says so in the result; when no GPU temperature sensor could be read, the result states that the limit was not
  enforced. A sensor that stops answering during a run does not stop the run: the saved result's notes say from about
  when (or between which times) the limit was not enforced. Both cases are shown as a warning on the result card, and
  in the Stability view's details of the run. The confirmation of a stress run names both limits. Timed benchmark runs
  have the same 90 C limit and carry the same notes; the standalone integrity pass has no temperature limit. Optional
  load transitions alternate full load and idle at a period you set. The HUD and the result record GPU utilization,
  temperature, clocks, power, VRAM and fault indicators.
- **Integrity pass**: renders a fixed low-resolution frame twice on the same device and compares the two images
  bit for bit. A mismatch is a **Suspected** GPU or VRAM fault, not a verified one. Verified GPU errors come only
  from the compute and VRAM tests.

**Running**: **Run** opens a confirmation that names the action. Runs go through the same test runner as the
Stability view, so **Stop all** and the running-tests chip cover them too, including a run that is still starting.

**HUD** under the preview: FPS, a frame-time graph, the 1 % low (shown as `waiting` until enough frames are sampled),
GPU %, temperature, clock, power and VRAM. Sensors that cannot be read show a state.

**VRAM estimate**: warns when the estimate is larger than the adapter's VRAM. It says `not known` when the total is
not readable.

**Result card** after a run: first, any warning that the 90 C GPU temperature limit was not, or not always, enforced
during a benchmark or stress run; then average FPS, 1 % and 0.1 % lows, frames, duration, frame time, a verdict chip and fault
chips (device lost, GPU errors, integrity result). The adapter and driver version are printed with the result.
The Vulkan API version is not shown, because the graphics library used does not expose it.

- **Compare to…** opens Results.
- **Save as baseline** adds a `baseline: <label>` note: to the timeline of the recording when one is running, otherwise
  to the saved copy of this result.

**Limits and verification status**

- The live preview runs on the window's GPU device. On a discrete graphics card it is drawn at 1280×720, 1920×1080 or
  2560×1440, depending on how large the picture is; on any other adapter, or when the page is first opened during a
  run, at 640×360. While it turns it is drawn at most 60 times a second on the stage, at the repaint cap of the
  settings on the page, and 10 times a second when the window is not focused. Without a graphics window (headless and
  screenshot runs) the view shows an embedded still instead, and the adapter line says `unsupported`.
- Real-card runs were made on one NVIDIA RTX 3080 Ti: frame timings of all four presets, full-length offscreen runs of
  the 1080p, 1440p and 4K presets with matching integrity passes, and, in windows on private KWin (Wayland) virtual
  desktops, the live preview and a 1080p stress run. These were made before scene revision 2. Revision 2 was timed
  with the frame profiler at 1080p, 1440p and 4K on the same card, not in full-length runs, and its integrity check
  matched at 1080p and 4K. Revision 3 has not been timed at full length on that hardware.
- Revisions 3 and 4 were also timed on one AMD Radeon integrated GPU (Renoir, RADV), median whole frame: 1080p about
  31.5 ms on revision 3 and 32.5 to 34.8 ms on revision 4; 1440p about 98 ms and 102.5 ms. Revision 4 is the current
  scene. On that GPU one 8K still was rendered and read back correctly. A 10-frame 8K profiling run there ended in a
  GPU reset (driver "ring gfx timeout") and a "GPU device lost" error. 8K has no measured frame time, no completed
  benchmark run and no integrity check yet.
  **Not yet verified**: a full-length 720p run, full-length runs of revisions 2 to 4, 8K on a discrete card, the
  Extreme density on a discrete card, other graphics cards, other compositors and X11. The stress mode's thermal stop
  was exercised with a fake sensor.
- Device loss is reported only through the graphics library. Vendor-specific driver reset events are not visible.

### Results

A table of every saved test result. Every test that finishes is saved to `<data>/results`, whether or not a recording is
running, and Results also lists the tests found in recordings. Export, Incident, Timeline, Previous run and the MCP server
read these saved results too. Columns: date, test, preset, verdict, score, duration, session, and a baseline tag. The table
is sortable and filterable by text, verdict and test kind.

- Click two rows to compare them. The older run is the **baseline** and the newer one the **candidate**, unless one of
  them is marked as a baseline; **Swap** exchanges them. Marking a run while it is compared makes it the baseline,
  also after a Swap or when the other one is marked too. A third pick replaces your earlier one. **Compare to...** on a
  finished run arrives with that run as the candidate and asks for the earlier run.
  Swap and Clear are offered.
- Every Hypsi Bench result records the revision of the scene it drew (the note `Hypsi scene revision: N`). When two
  benchmark runs, or two stress runs, record different revisions, or only one records one, the comparison says so and
  lists the scores as **not comparable**, with no better or worse and no percentage. The current revision is 4. It
  changes the hands (now mirror images) and the fur (plush underfur). Revision 3 reworked the eyes, claws, scales,
  brows and feathers. Revisions 1 to 3 are not compared with revision 4, and revision 2
  (the iridescent and glossier shading) is not compared with revision 1. Two results from before the
  revision was recorded (0.1.0 or an earlier development build) carry none, so they are compared without this warning,
  even if one drew the moose and the other an early Hypsi scene. The score column of the table still sorts all results
  together.
- The comparison panel shows both summaries, warnings when the two runs are not like-for-like, score changes
  (better, worse, unchanged or not comparable, in words), errors and time to first error, a settings diff, driver, kernel and BIOS
  changes, side-by-side graphs on a shared axis, and failure-indicator caveats.
- **Mark picked result as baseline** adds the note `baseline: <label>` to the saved copy of the result you picked last.
  No recording needs to be running. It asks first and changes no setting. The label `stock` declares that the settings of
  that run are your restored stock settings.
- Unfinished runs appear as `Interrupted` with an open duration. A run still in progress is marked `still running, not final`.

## Health

### Storage

**Top: device tree.** Device, then partition, then LUKS, LVM or md layer, then filesystem and mount point, with size
and usage bars (a warning at 85 %, critical at 95 %). Each device has a class chip: HDD, SATA SSD, NVMe, USB, SD/MMC,
virtual and others. Network and tmpfs mounts are listed too.

**Selecting a device** opens an identity card and a health panel. Virtual devices link to the physical drives behind them.

**Health panel** rows: Overall, Temperature, Wear, Media errors, Reallocated sectors, Pending sectors, Power-on hours,
Unsafe shutdowns, Interface CRC errors and Critical warning. **Overall** is worded `Drive reports: passed` or
`Drive reports: failed`. It is the drive's own claim, not a Hypsicare verdict. A "What was tried" list shows the exact
commands that ran.

**Attribute table**: the ATA attributes, or the NVMe SMART log. Missing values show a state.

**Evidence findings** link to the related kernel events in Events. The event list is capped at 40 rows.

**Self-tests**: buttons **Short**, **Extended** and **Abort**. Each opens a confirmation that shows the exact command:

```text
pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-selftest smart-selftest <device> short|extended|abort
```

The dialog also shows the drive's estimated duration and says that a password prompt follows. **Abort** is enabled only
while a test runs. Progress is polled every 10 seconds without privileges. The history shows the drive's result with the
verdict vocabulary, for example `No errors detected` or `Problems detected — 1`, and the drive's own message. SCSI
self-tests are shown as `unsupported`.

**Unlock SMART read…** appears when the health read needs root. It shows the exact command and asks first. The command is
`pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read <device>`, or `nvme-log` for NVMe drives.
The unlocked result stays only for this view. Refresh drops it, so you must unlock again.

The fixed footer says: *Hypsicare never writes to raw devices, edits partitions, or repairs filesystems.* The view runs
only `pkexec` commands that start with a hypsicare helper, and self-test commands must match the confirmed command exactly.

Limits:

- There is no history graph of drive health, so findings are always treated as new.
- A `smartctl` retry with `-d sat` is not done.
- Self-test progress needs unprivileged `smartctl`. If that is denied, the panel shows the state and the history from the health read.

### Board

Motherboard and power sensors, with a header that says: *Evidence worth investigating — not a certification of the board or
power supply.*

- **Sensors**, grouped as Temperatures, Fans, Voltages and Power. Each sensor shows a mapping chip: `chip label` when the
  name comes from the chip, or `generic input — mapping uncertain` when it does not. A driver alarm is shown as a chip.
  Limits appear only when they are readable values. Sparklines show the live history where a series exists, otherwise
  `no history`.
- **Hardware error sources**: EDAC memory-controller counts, PCIe AER, and machine-check events, with the last-seen time
  and an **Open event** link. An absence of EDAC counts says nothing about the memory.
- **Findings** carry a confidence chip, `Not known` and `Next` steps, and a **What was checked** list.
- The view refreshes every 5 seconds.

Limits: findings are always `new`, because no baseline is used yet. There is no rail-plausibility check.

## System

### Devices

A table of devices: device, class, bus address, driver, module, firmware, version and state. Filter chips:
**No driver bound**, **Load failures**, **Suspected conflicts**, **Updates available**. The rail badge counts problem
findings; if the kernel log cannot be read, it shows no count rather than zero, because failed loads are seen only
there.

The detail panel lists proposed changes first, each with its exact command and a Copy button, then findings and related
events with evidence links.

**Apply is not available in the live app.** Hypsicare's privileged helper has no verb for module or package changes yet,
so the change is shown for you to run in a terminal. The update check may run several package-manager queries and can be
slow on large systems.

### Services

systemd units, with a search box, a **System** or **User** scope switch, and filters: failed, running, enabled.
Columns: unit, description, active state, startup state, memory, CPU time and restarts. The detail panel shows
dependencies, restart history and recent log lines.

Actions: **Start**, **Stop**, **Restart**, **Enable** and **Disable**. Each opens a confirmation that shows the exact
command, for example `systemctl --user restart -- <unit>`. **Stop** and **Disable** are marked destructive, and the dialog
warns that dependent units may stop. System-scope actions ask for authorization through systemd's own polkit prompt.
User-scope actions need no prompt.

Restart counts are read for at most 80 units, and resource use for at most 400. Without systemd, the view explains what is
and is not available.

### Events

A unified log of journal and kernel messages, as a table with time, severity, source, unit or component, process and message.

- **Boot or session** selector. The live app offers the current boot, the previous boot, and the newest 20 recorded sessions.
- **Time range**: all time, last 15 minutes, last hour, last 6 hours, last 24 hours, or the timeline selection.
- **Filters**: minimum severity, source chips, tags, component, process, unit, and message text (applied on Enter).
  **Clear filters** resets them.
- A **density strip** above the table shows event counts over time, coloured by severity. Clicking a bucket narrows the range to it.
- Rows load in pages of 500. "N loaded of M" shows how much is loaded.
- Selecting an event opens a detail drawer with all fields, the origin locator (with Copy), **Add to export selection** and **Show on timeline**.
- Kernel messages may be restricted (`/dev/kmsg`). Hypsicare shows that as a state rather than hiding it.

Limits: the live app keeps the newest 20,000 events per query, and fewer where they are long (at most 16 MiB of
journal text). The oldest are the ones left out. Totals are then lower bounds, and the view says how many events were
read and from when. An event
from a stored session, or from another boot, cannot be found by its origin in the live view. The view then says it is not
among the loaded events. Columns have fixed widths.

### OS stability

Findings from the journal and kernel log, grouped as **New near an incident**, **Repeated**, **Routine background**
(collapsed by default) and **No history to compare**. Each finding has a category, a confidence chip, the quoted events,
evidence links, and what is missing or what to test next. If **Refresh** fails, the earlier result stays on screen,
with a notice that says so and why.

Event kinds the analysis recognises include OOM kills, GPU resets, storage timeouts and I/O errors, thermal events, machine
checks, PCIe AER, EDAC errors, lockups, kernel warnings and oopses, crashes, failed units, network link changes, driver
resets, firmware load failures, USB disconnects, module load failures, kernel taint, filesystem errors and watchdog events.

The view also shows boot timing and pressure cards.

**Responsiveness probe.** **Run probe** asks first. It runs three short measurements, one after another:

1. scheduler wake-up latency (how late a sleeping thread wakes);
2. `fsync` latency: it writes a small block into a private directory on persistent storage, syncs it, and reads it back.
   It refuses to run on `tmpfs` or `ramfs`, where the number would be meaningless;
3. process spawn latency.

The probe writes a small temporary block to disk. It runs through the same test runner as the other tests, so **Stop all**,
Results and the recorder see it. It reports p50, p99 and maximum values per phase. A phase that did not run shows `unsupported`.

## Network

### Interfaces and tables

- **Interface cards.** Ethernet: link state, negotiated speed and duplex, errors, drops, reconnects, live receive and transmit
  rates, address, driver and MTU. Wi-Fi: SSID and BSSID (masked by default, with a toggle), signal, bitrate, channel and
  frequency, and reconnect count. Wi-Fi details need `iw`.
- **Routes** with a filter, sorting, the default gateway, and states for IPv6 routes and the gateway's MAC address.
- **Connections** (local sockets) with filter chips, a text search and the owning process.
- **Per-process bandwidth** shows `unsupported`. There is no source for it yet.

Reading the interface, route and socket tables sends no packets. The guided test and the optional throughput test send
traffic, and only after you confirm. The recorder's network monitor sends probes only if you enabled them.

### Guided test

Three lanes: **Gateway**, **DNS** (one per resolver) and **Destination** (the address or host name you enter).
Each lane shows latency, jitter, loss, and an outage timeline. Below them, connection stages are drawn as a stacked bar:
DNS, then TCP, then TLS, then first byte.

**Run** opens a confirmation that names the gateway, the resolvers and the destination. Nothing external is contacted
without a valid destination. **Stop** ends a running test. The result is a plain-language conclusion, for example
*Loss starts at the gateway: local link or Wi-Fi*, with evidence links, a verdict and a confidence chip. A result with nothing
to report reads **No errors detected**. Problems read **Problems detected — N**. An unknown gateway lowers the confidence and says that
the gateway could not be probed.

The guided and throughput tests run on the same test runner as the Stability tests. They appear in the running-tests chip,
**Stop all** cancels them, and their results are saved to Results. When a recording is running, the start, progress and
result are forwarded to it, and the view says whether they were delivered, are still queued or were refused.

Limits: a single destination cannot separate ISP, transit and destination faults. Traceroute-style probing is not implemented.

### Throughput test (optional)

Nothing is contacted by default. You enter a download URL and an upload URL. Both are validated before the confirmation,
which names the endpoints. The result shows the mean and peak per direction, bytes transferred, the reason the test
stopped, a mini graph, and a responsiveness-under-load figure with a rating.

## Investigate

### Timeline

The shared investigation surface. Stacked, time-aligned lanes for recording state (gaps are hatched), tests (bars, including
running and unfinished ones), events (ticks coloured by severity, turning into density when crowded), service changes,
annotations, selected metric graphs and boot boundaries (labelled with the boot ID suffix).

- Zoom with **Zoom in**, **Zoom out**, **Earlier**, **Later**, **Fit**, Ctrl+scroll, horizontal scroll, right-drag to pan, and
  double-click to reset.
- Brush-select a range. The strip above the lanes then offers **Export selection**, **Share selection**, **Create
  incident report** and **Clear selection**; **Zoom to selection** is in the zoom bar.
- Click an item to see its details and a link in the strip above the lanes.
- The session picker lists the live session and every stored session, newest first.
- A metric picker chooses which metric graphs are shown.

The same view works for the live session and for any stored session.

### Previous run

Opens at the last saved sample of the newest session that did not end with a clean stop (or a session you choose).

- **Headline facts**: the last saved sample time, how the recording ended, when the next boot started, and the time gap.
- **How the recording ended**: a headline, assessment chips, reasons, evidence links, and `Not known` where the data
  is missing. The headline is one of: `Evidence of a crash` (only for verified fatal evidence), `Possible crash, not
  established`, `Clean shutdown seen`, `Power loss or hard reset`, `Only the recorder stopped` and `Cause of the stop
  unknown`. How sure the analysis is stands in a separate chip beside the headline. Hypotheses are capped at
  Suspected. A routine verified kernel report never drives the headline.
- **Final minutes**: the timeline cropped to the last 10 minutes by default; the **Final minutes** control sets
  another length.
- **Unfinished tests**: tests that were running when the recording ended, shown as `Interrupted — recording ended while test was running`.
- **Previous-boot logs**: aligned with the recording where the journal provides them. Otherwise the view says exactly why they are unavailable.
- **Missing samples**: gaps in the recording.

This view always shows these two sentences, unchanged:

> A recording that stops does not by itself show that Linux crashed.
> Sudden power loss can erase the last few seconds of unsaved data.

### Incident

The four questions, each as a section with evidence chips that open their source:

1. **What changed before the failure?**
2. **Which measurements and events support it?**
3. **What is missing or inconclusive?**
4. **Which test narrows it down?**

A confidence summary sits at the top. Suggested tests are buttons such as `Set up "<test>" in Stability`. The button opens the
Stability view with the test preselected. **Nothing starts**. You still press Start there.

**Export Markdown** and **Share with AI** both put the evidence into the export selection and open Export or AI access.

The incident target is chosen in this order: the timeline selection, then the session you picked, then the newest unfinished
session, then the newest session.

Limits: the "What changed" list shows metric ids (for example `cpu.total.util`) rather than display names. Some ids are
opaque on purpose (`fs.m<hash>`, `disk.d<hash>`, `net.if<hash>`, `hwmon.h<hash>`): they never contain a mount point, serial
or label, so a hash appears where a name would be friendlier. An id can be confirmed against a guess (for example
`/home/<user>`) but reveals nothing by itself.

## Share

### AI access

Hypsicare can let an AI assistant read parts of your recorded data through `hypsicare-mcp`. It is read-only, opt-in,
revocable, and every call is audited.

- The status line says `Sharing is OFF`, or `Sharing: <scope> until <time>` with a **Revoke** button.
- **Grant wizard**: choose a scope, an expiry, whether identifying details are hidden, review a redaction preview, and confirm.
  - Scope: **current view**, **one whole session** (with a session picker), or **Everything retained**. The last one covers every
    stored recording, including ones recorded later, until the grant ends.
  - Expiry: 15 minutes, 1 hour (the default), 24 hours, or **Until I revoke it**.
  - Step 3, **Redaction preview**: the box **Hide identifying details from AI clients** is unticked by default, so the
    assistant sees host names, user names, paths, addresses, serials, UUIDs, Wi-Fi names and e-mail addresses as recorded.
    Passwords, tokens and keys that Hypsicare recognises stay hidden. Tick the box to replace identifying details with
    placeholders such as `<host-1>`. Details are in [MCP_SETUP.md](MCP_SETUP.md#4-redaction). A real dry run shows counts by
    category and, with the box ticked, a before-and-after sample.
- **Active grants** are listed, each with **Revoke**. **Revoke all** turns sharing off at once.
- **Changing a grant's redaction** means making a new grant: there is no edit. Revoke the grant (or **Revoke all**), then
  **Start sharing…** again and set the box as you want. Grants made before this setting existed keep hiding identifying details.
- **Connection help** tabs:
  - **Claude Desktop** and **Claude Code**: a configuration snippet that starts `hypsicare-mcp` locally. If the server is not
    found next to Hypsicare or in `PATH`, the view says so and asks you to replace the program name with its full path.
  - **Remote (HTTP)**: the HTTP server only runs when you start it yourself, in a terminal. It binds `127.0.0.1`, and every request
    needs a bearer token. The token is printed once, only its hash is stored, and **rotate** replaces it. The view never starts the server.
  - **ChatGPT**: ChatGPT can only reach a remote MCP server. Hypsicare has no public address, so you would have to run your own
    tunnel. Anyone with the tunnel address and the token can read what you shared.
- **Audit table**: every MCP call, with the time, client, tool, scope and number of rows returned. The log is `mcp-audit.jsonl`
  in the state directory.

The server offers 13 read-only tools: `get_sharing_scope`, `list_sessions`, `list_boots`, `list_metrics`, `get_metric_series`,
`get_inventory`, `search_events`, `list_test_results`, `get_test_result`, `compare_runs`, `get_incident_timeline`,
`get_incident_report`, and `get_previous_run`.

The AI cannot run commands, read arbitrary files, control services or start tests. Grants are stored in `sharing.json`,
which only the GUI writes. Identifiers such as host names, user names and Wi-Fi names are replaced unless the grant's
redaction is off (see the wizard above). A `hypsicare-mcp` process that was running before an upgrade must be restarted
to honour a grant that has it off; see [MCP_SETUP.md](MCP_SETUP.md#changing-a-grants-redaction).

For client setup, see [MCP_SETUP.md](MCP_SETUP.md). For the threat model, see [SECURITY.md](SECURITY.md).

> The redaction policy you set in Settings > Privacy (the address policy and the extra host, user and Wi-Fi names) applies
> to **Export** and to **Copy as Markdown**. It does **not** apply to AI access: `hypsicare-mcp` does not read it. With a
> grant's redaction on, the server removes this machine's own names and everything that looks like an identifier, and it
> always masks every address except loopback. The AI access preview shows what the MCP server really applies.

### Export

Writes a local Markdown report of your data. Nothing is uploaded.

- **Scope**: **Selected** (the current selection: entries, filters and range) or **Everything retained**.
- **Options**: include the incident report, include the previous-run analysis, include the inventory and changes during the session.
- **Layout**: **Automatic** (one file if it fits, otherwise a folder), **One file**, or **Folder of files**.
- **Preview**: a real dry run. It shows the scope in words, the sessions, the exact file list and sizes, redactions by category,
  missing data, and warnings. It writes nothing.
- **Destination folder**: type a full path, or `~/` followed by a path. The path must not contain `.` or `..` parts, and it cannot
  be the file-system root. The shortcut buttons **Documents**, **Downloads** and **Home** fill in a new timestamped folder
  named `hypsicare-export-<time>` inside that location.
- **Export** writes through a private staging folder and renames it into place. A failed or cancelled export leaves nothing behind.
  Files are created with mode `0600` and folders with `0700`. The destination must belong to you and must not be writable by others.
  Symlinks are not followed.

Missing data is written as a statement, for example `gap`, `unavailable` or `no samples`, never as `0`.

When hand-picked entries leave the incident and previous-run reports out, **Export the whole recording, with these
reports** takes the recording named on the first card, with both reports. It never widens the export to every stored
recording.

## Settings

Settings are grouped in sections.

- **Recorder**: the recorder status, the overhead readings, a note about an unfinished previous session, and the options form.
  - Options: sampling interval (`500ms` or `2s` are accepted), checkpoint period, session, total and free-space limits in MiB
    (at least 1 MiB; the file format cannot express "no cap" in the GUI), retention days, collectors, events and metrics on or off,
    event severity, the network monitor and its probe option.
  - Buttons: **Save**, **Save and apply now**, **Revert**, **Defaults**. Inline errors use the recorder's own limits.
  - Network monitor and event severity changes need a recorder restart. The view says so.
  - **Start on login** shows the unit and the exact command `systemctl --user enable|disable hypsicared.service` in a confirmation.
- **Interface**: theme (System, Light, Dark or Black; dark is the default), size (Automatic or a percentage from 75 to
  200), repaint cap, and units (°C or °F). System follows the desktop's colour scheme; if the desktop does not report
  one, Hypsicare uses dark and says so here.
- **Tests**: default worker count (automatic, or a fixed value from 1 to 4096) and the memory safety margin, a percentage of
  installed memory that the view accepts from 5 to 50 (default 15).
- **Privacy**: the redaction policy for addresses (mask every address except loopback, the default; or keep private and
  link-local addresses readable and mask only public ones), and always-remove names for host names, user names and Wi-Fi names.
  A live before-and-after preview shows the effect. It applies to Export and Copy as Markdown, not to AI access (see
  [AI access](#ai-access)).
- **Paths**: every directory Hypsicare uses, its size against the caps, free space, and an **Open folder** action.
- **About**: version, the GPL-3.0-or-later licence, and third-party notices.

Settings are saved to the `[recorder]` and `[privacy]` tables of `config.toml`. Other tables in the file are kept.
The file is written atomically. A file that is not valid TOML is never overwritten.

## Workflow: investigating an intermittent crash

Use this order when a machine freezes, reboots or a program crashes now and then.

1. **Record before you test.** Press `Ctrl+R` or **Start recording** and check that the pill reads `Recording`.
   If you want history after a reboot, enable [start at login](#start-at-login).
2. **Reproduce the load.** Run the workload you normally use, or a test from **Stability** (for example
   *Quick check* or *Sustained*) with **Start recording too** on. Watch the Overview for temperature, power and throttling.
   Note the time of the failure. Notes you add appear on the Timeline.
3. **Let the failure happen.** If the whole machine freezes, power cycle it. A sudden power loss can lose the last few
   seconds of unsaved data.
4. **Open Hypsicare after the restart.** If the newest recording did not end cleanly, the previous-run banner appears.
   Click **Review previous run**.
5. **Read Previous run.** Check *How the recording ended* first, then *Final minutes*, *Unfinished tests*,
   *Previous-boot logs* and *Missing samples*. Keep the two caveats in mind. An unclean end is not, by itself, a crash.
6. **Answer the four questions in Incident.** Open each evidence chip. Note the confidence of every finding.
   A finding marked **Suspected** or **Uncertain** needs a test before you act on it.
7. **Narrow it down.** Use a suggested test from Incident. It opens Stability with the test preset. Nothing starts until
   you press **Start**. Record while you run it. For RAM, read the coverage statement and consider an offline memory test.
8. **Export or share.** Use **Export Markdown** for a local report, or **Share with AI** to create a narrow, short-lived grant
   in AI access. Revoke the grant when you are done.

In Events, filter for kernel messages with severity `warning` or higher and for the unit or component you suspect.
Machine checks, EDAC and PCIe AER events in the Board view are the usual hardware-side evidence. GPU resets and
driver resets are shown in OS stability.

## Overclocking and stability diagnostics

Hypsicare does not change clocks, voltages, power limits, firmware or drivers. Use your board or GPU vendor's tools
or the BIOS, and record each change.

- **Set a baseline first.** Restore the stock settings. Run the same test or Hypsi Bench preset with the recorder on.
  Then, in Results, click **Mark current recording as baseline** with the label `stock`. That label declares the settings
  in the recording are your restored stock settings.
- **Change one setting at a time.** Run the same preset, duration and conditions, with recording on.
- **Compare in Results.** Pick the baseline and the candidate. Check the warnings about like-for-like runs, the settings
  diff, the driver and BIOS changes, and the errors and time to first error.
- **Clock variation alone is not instability.** Boost and power management change clocks by design. Look for the
  evidence instead: **Errors verified**, **Problems detected**, **Interrupted** (for example a device lost during the run),
  an integrity pass mismatch (a **Suspected** fault, to be confirmed), and kernel events such as machine checks, EDAC
  errors, PCIe AER, GPU resets or storage timeouts in the same period.
- **Judge correctness, not only speed.** Frame rates and scores measure performance. The integrity pass and the
  verified error counts measure correctness. A higher score does not mean the setting is stable.
- **One clean run is not proof.** **No errors detected** applies to the run that produced it, not to all conditions.
  Repeat the run, with a longer duration if you can.
- **Keep the temperature comparable.** Use the same fan curve, room temperature and ambient load for baseline and candidate.
  The Stability temperature limit only applies when a CPU temperature sensor is found.

## Known limitations

The complete, grouped list is [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md). The ones you can run into:

**What was not tested**

- Windows were tested only on private KWin (Wayland) virtual desktops (see the top of this guide). The polkit authentication prompt was never exercised.
- Full-power stress tests were not run on real hardware. Thermal behaviour, throttling and failure detection under
  sustained maximum load are unproven. Hard power loss durability could not be tested.
- Live evidence is one machine with one NVIDIA GPU. The AMD and Intel GPU collectors, EDAC rank layout, NVMe multipath,
  SCSI/SAS self-tests, real `enx`/`wlx` interfaces and mounted FAT volumes were exercised by tests, not hardware.
- Hypsi Bench ran on one real GPU only, and not every preset at full length (see [Hypsi Bench](#hypsi-bench)).

**Recording and previous-run analysis**

- Analysis windows use the wall clock, not the boot clock, so after a clock step inside one boot the windows near the
  step can be wrong. A note says so.
- Only `Kernel panic - not syncing` and its trailer, a reset watchdog, a fatal machine check and a pstore panic dump are
  fatal evidence. An oops, a general protection fault or a lockup alone is at most Suspected: a machine that logged only an
  oops and then lost power reads "Possible crash, not established". A kernel that keeps logging after a panic (kdump,
  netconsole) is read as having survived.
- Previous run in the window can use the system journal. MCP and the Markdown export read only the recorded store, so
  without a recorded journal they can say "not queried" where the window shows a journal-based verdict. On syslog-only systems
  (for example Alpine) most kernel classes do not fire.
- Earlier-boot comparison reads only the last 2 hours of up to 4 boots and needs at least 3 boots with the metric.
  Network analysis covers link carrier and `LinkDown` events only.
- A recorder killed after its store stopped saving cannot say how many records were lost unless a gap was recorded.

**Windows and views**

- Overview ranges beyond the window's own data come from the active recording; there is no live timeline without one.
- Staleness uses one rule for every metric (`max(3 x interval, 3 s)`), so a slower collector can read `waiting`.
- The rail badges refresh at most every minute (Services), every 5 minutes (Devices) and every 15 minutes (OS
  stability), and only while the view is not open. Nothing runs while the application is closed.
- Export has no native folder dialog, only the in-app chooser.
- In a low window the rail scrolls. Characters that no bundled font has (for example CJK) render as a boxed placeholder.
  In narrow windows table cells and long values are cut with an ellipsis; point at one, or open the row's details, for
  the whole value.
- Stop all and the stability confirmation dialog were verified by unit tests and code reading, not in a window.
- Devices "Apply" is disabled on a real machine.

**Tests**

- A fault shared by all reference cores of the SHA-256, CRC, integer-mix and floating-point kernels is reported as "reference
  is suspect", not as the faulty core.
- A buffered storage verify is a device read only where pages can be dropped from the cache (not on `tmpfs`, not unsynced
  `btrfs` data); otherwise the run is Unsupported and tells you to use `O_DIRECT`. Two identical reads prove consistency, not
  correctness, and the result says so. Reading a block device needs privileges and is Unsupported, never escalated.
- In the Quick check preset on a machine with very large RAM, one full pass may not fit in 5 minutes. That is reported as
  Interrupted.
- With fewer workers than cores, per-core mode cycles only the first N allowed cores (the result says so).
- The VRAM test's "GPU copy bandwidth" in a run with a single allocated chunk is the texture round trip, not a buffer-to-buffer
  copy. The result says so.

**Redaction and sharing** (see also [SECURITY.md](SECURITY.md) and [MCP_SETUP.md](MCP_SETUP.md))

- Redaction is heuristic. A secret in an unseen format with no marker word and no known value, such as a random token in free
  prose, is not caught. Review the preview before you share anything.
- Volume labels under `/run/media/<account>/` or `/media/<account>/` are removed as part of the path, but a label with a space
  keeps the part after the first space. A volume at another mount point (`/mnt/data`) keeps its label unless the label is a
  known value.
- User-named network interfaces that Hypsicare does not know stay visible in labels and finding titles. Interface names that
  embed a MAC address are redacted.
- With a grant's redaction on, the MCP server redacts every dotted four-number string as an IP address, so some firmware and
  Vulkan versions appear as `<ip4-N>`. This over-redacts and never leaks.
- With a grant's redaction off, AI clients see identifying details as recorded, and what they read may be sent to the
  assistant's provider. Recognised passwords, tokens and keys are still hidden, by pattern and on a best-effort basis.
- Streamable HTTP has no event stream (`GET /mcp` answers 405). Several current-view grants merge only where one view can
  express the union; otherwise they stay separate and the unmerged grant ids are listed. There is no audit retention by age
  and no rate limit on stdio. The audit trail records how many rows, bytes and redactions, not what was disclosed.

## Troubleshooting and FAQ

**A view says `smartctl not available` (or `nvme-cli`).**
Install `smartmontools` (or `nvme-cli`). The tooltip names the package. Then refresh the view.

**A value says `needs permission`.**
The data is readable only by root. In Storage, **Unlock SMART read…** asks first and runs the helper through `pkexec`.
In Hardware, **Unlock...** reads the DIMM details through the helper; if the helper or `pkexec` is not installed, the
button is disabled and the view shows the command to run yourself.
Check that `polkit` is installed. Exit status 126 from `pkexec` means you dismissed the dialog. Status 127 means
authorization failed. In both cases nothing was run.

**GPU sensors are missing (fan, clocks, power).**
Sensors come from the driver. NVIDIA sensors come through NVML, which needs the proprietary driver's library.
AMD and Intel sensors come from sysfs and hwmon. A driver that does not expose a value gives `unsupported`.
The project's live tests ran on one NVIDIA machine. The AMD and Intel paths are tested with fixtures only.
Hardware GPU tests need a real Vulkan adapter. With only a software renderer, the Stability view says the GPU tests need a hardware GPU and will report that they could not run.

**Board sensor names are generic.**
The sensor-to-label mapping is a heuristic. A `generic input — mapping uncertain` chip means the name did not come
from the chip. Trust the reading, not the label.

**Wayland or X11.**
The application is built with both backends. This guide does not claim how either session behaves beyond that.
The live Hypsi Bench preview and window behaviour were checked only on private KWin (Wayland) virtual desktops.
**Not yet verified**: X11 and other compositors.

**The machine has no systemd.**
Services explains what is unavailable. Use `hypsicared run --detach` for the recorder, and set up start at login
yourself. Event sources depend on what the system provides. The Events view names what is missing.

**The pill says `Recorder unreachable`.**
Hover over the pill for the reason. In a terminal, run `hypsicared status`. Exit status `3` from `hypsicared run`
means another recorder already holds the lock.

**The recording stopped and there is a gap.**
A gap is shown with its reason. It may come from a size cap, the free-space reserve, a stopped recorder, or an
overloaded collector. A stopped recording alone does not show that Linux crashed.

**The previous-run banner appeared after a power cut.**
This is expected. Sudden power loss can lose the last few seconds of data. The rest of the recording is still readable.

**Hypsi Bench reports a VRAM warning.**
The estimate is larger than the adapter's VRAM, or the VRAM total is not readable. Choose a smaller preset.

**A test result is missing from Results.**
Every finished test is saved, so check the filters first. A test that was cancelled before it started leaves no result
(its start reports "stopped before the test started"). If the results folder cannot be written, a toast says "Saving the
test result failed".

**Can I delete one recording from the app?**
No. The application has no delete action. Retention removes old finished sessions automatically
(see [Disk limits, rotation and retention](#disk-limits-rotation-and-retention)).
To remove recordings, see [Where data lives and how to delete it](#where-data-lives-and-how-to-delete-it).

**Does Hypsicare send anything over the network?**
No, unless you use the guided or throughput network tests, which you confirm, or the recorder's network probes,
which you enable. Sharing with an AI client happens only through a grant you create. It sends identifying details
as recorded, unless you ticked **Hide identifying details from AI clients** for that grant.

## Where data lives and how to delete it

Paths follow the XDG base directories. Set `HYPSICARE_HOME=<dir>` (or use `--home` for the GUI) to put everything
under one directory instead, with `data/`, `config/`, `runtime/` and `state/` inside it.

| Location | Contents |
|---|---|
| `~/.local/share/hypsicare/sessions/` | recordings: one directory per session, with segments |
| `~/.local/share/hypsicare/snapshots/` | hardware inventory snapshots |
| `~/.local/share/hypsicare/results/` | every finished test, saved whether or not a recording runs |
| `~/.config/hypsicare/config.toml` | settings: `[recorder]`, `[privacy]` and the GUI's own keys |
| `~/.config/hypsicare/sharing.json` | AI sharing grants, written only by the GUI |
| `~/.local/state/hypsicare/app.log` | reserved path; nothing writes it in this version |
| `~/.local/state/hypsicare/mcp-audit.jsonl` | audit log of AI tool calls |
| `~/.local/state/hypsicare/hypsicared.log` | output of a recorder started with `--detach` |
| `$XDG_RUNTIME_DIR/hypsicare/` | `recorder.sock` and `recorder.lock`, present while the recorder runs |

Directories are created with mode `0700`.

**To delete data:**

1. Revoke any AI grants in **AI access** (**Revoke all**).
2. Stop the recorder: `hypsicared stop`. If it starts at login, also run
   `systemctl --user disable --now hypsicared.service`.
3. Close the GUI.
4. Remove what you do not need, for example:

   ```sh
   rm -r ~/.local/share/hypsicare/sessions      # all recordings
   rm -r ~/.local/share/hypsicare/snapshots     # hardware snapshots
   rm -r ~/.local/state/hypsicare               # logs and the AI audit log
   rm -r ~/.config/hypsicare                    # settings and sharing grants
   ```

Deleting single sessions by hand is **not yet verified** as safe. Stop the recorder before you delete anything under `sessions/`.

Exports you wrote with **Export** are ordinary folders that Hypsicare does not track. Delete them in your file manager.

For security questions about what is stored and what leaves the machine, read [SECURITY.md](SECURITY.md).


