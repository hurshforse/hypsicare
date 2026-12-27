# Hypsicare — architecture contract

Hypsicare is the name of the suite (the 3D GPU benchmark is **Hypsi Bench**).
This file is the binding contract between crates. If code and this file disagree,
fix one of them in the same change.

## 1. Non-negotiable rules

1. **Rust only.** Shaders are WGSL, live in `crates/hypsicare-gpu/shaders/`, and are documented in `docs/SHADERS.md`.
2. **Missing data is never a zero and never a pass.** Every measurement is a `Reading<T>`; every test ends in a `Verdict`. No `unwrap_or(0.0)` on sensor paths. No `Default` that yields a plausible number.
3. **No root in normal operation.** Privileged work goes only through `hypsicare-helper` (fixed subcommands, argument validation, invoked with `pkexec`) or through systemd's own polkit prompts. Nothing changes clocks, firmware, drivers, services or disk contents unless the user explicitly approved that single action in the GUI.
4. **Runtime feature detection.** systemd, journald, NVML, smartctl, nvme-cli, iw, polkit, D-Bus may each be absent. Absence yields `Unavailable::ServiceAbsent` / `Unsupported`, never a panic, never an empty-success.
5. **Threads never block the GUI.** All cross-thread traffic uses bounded channels (`crossbeam-channel`). On a full queue a producer drops the *oldest live-view* item and counts the drop; recorder-bound data applies back-pressure instead and counts lag.
6. **Every long operation takes a `CancelToken`** and polls it at least every 100 ms. Cancellation and panics release memory, files, GPU objects and threads (RAII + `catch_unwind` at worker boundary) and never lose the session.
7. **Log content is untrusted data.** Never interpolate it into shell commands, paths, format strings executed later, or Markdown without escaping. No `sh -c`. External tools are spawned with explicit argv arrays.
8. **Headless development.** Automated tests must never open a window on the developer's desktop, take focus, or run unbounded load. See §9.
9. **Licensing.** GPL-3.0-or-later. Dependencies must be GPL-3-compatible (MIT, Apache-2.0, BSD, ISC, Zlib, MPL-2.0, Unicode, CC0 fine). No proprietary SDK linkage: NVML is `dlopen`ed at runtime only. Enforced by `deny.toml` (`cargo run -p xtask -- deny`, i.e. `cargo deny check licenses bans`): the licence allowlist above, a ban on duplicate versions of egui, eframe, wgpu and related crates (section 2), and one scoped exception for `epaint_default_fonts` (OFL-1.1, Ubuntu-font-1.0) that is **pending a maintainer decision**.
10. Unsafe code needs a `// SAFETY:` comment. `#![forbid(unsafe_code)]` in every crate that does not need it.

## 2. Workspace

```
Cargo.toml                 workspace, [workspace.dependencies], lints
crates/
  hypsicare-core            shared types (this contract in code). No I/O beyond std.
  hypsicare-store           on-disk session store: append, checkpoint, rotate, recover, read
  hypsicare-collect         live metric collectors + process tree
  hypsicare-inventory       read-only hardware/OS inventory, snapshots, snapshot diff
  hypsicare-sysmgmt         devices↔drivers, services, unified events, OS-stability findings
  hypsicare-health          block-device map, SMART/NVMe health + self-tests, board sensors, EDAC/AER/MCE
  hypsicare-engines         CPU / RAM / storage test engines, presets, test runner/scheduler
  hypsicare-gpu             wgpu: Hypsi Bench renderer, VRAM test, GPU compute test
  hypsicare-net             network health, guided test, throughput, connection stages
  hypsicare-recorder        recorder daemon library + control IPC (bin: hypsicared)
  hypsicare-analyze         timelines, previous-run reconstruction, incident reports, comparisons
  hypsicare-report          Markdown export (selected / everything), preview
  hypsicare-mcp             MCP server (bin: hypsicare-mcp): stdio bridge + optional authenticated HTTP
  hypsicare-helper          tiny privileged helper (bin: hypsicare-helper)
  hypsicare-app             egui/eframe GUI (bin: hypsicare)
xtask/                     release checks, packaging, evidence collection
assets/                    logo, icons, artwork (original, CC-BY-SA-4.0 or GPL)
packaging/                 rpm spec, deb metadata, PKGBUILD, systemd user unit, polkit policy, .desktop
docs/                      user guide, developer guide, MCP setup, compatibility matrix, release report
```

Dependency direction (no cycles): `core` ← everything. `store` ← recorder, analyze, report, mcp, app.
`collect, inventory, sysmgmt, health, net` ← recorder, app. `engines, gpu` ← app (and recorder only via records).
`analyze` ← report, mcp, app. `report` ← app (mcp uses it only as a dev-dependency for consistency tests).

Rendering stack decision: **eframe (egui + wgpu)** for the application, and a **custom wgpu renderer**
for Hypsi Bench. Bevy was evaluated and not used: a fixed, repeatable benchmark needs exact control of
the frame loop, draw counts and timing, and a second ECS/runtime would add a large dependency surface for
one scene. `hypsicare-gpu` takes a `&wgpu::Device`/`&wgpu::Queue` so the same code renders into an egui
texture in the app and into an offscreen target under lavapipe in CI. `hypsicare-gpu` must use the *same
wgpu version eframe resolves to* (use `egui_wgpu::wgpu` re-export or an identical version pin).

## 3. Core types (`hypsicare-core`)

All public types derive `Debug, Clone, PartialEq, Serialize, Deserialize` unless noted. Enums that are
persisted are `#[non_exhaustive]`-free but carry `#[serde(other)] Unknown` where forward compatibility matters.

```rust
// availability ---------------------------------------------------------------
pub enum Reading<T> { Value(T), Unavailable(Unavailable) }
pub enum Unavailable {
    NotPresent,          // hardware/sensor does not exist on this machine
    Unsupported,         // exists, but kernel/driver/tool exposes no interface
    PermissionDenied,    // interface exists, current user may not read it
    ServiceAbsent,       // needs a daemon/tool that is not installed or not running (name in detail)
    NotSampled,          // collector has not produced a value yet / sample missing in recording
    Asleep,              // device is runtime-suspended / in standby; reading it would wake it
    Error,               // read failed unexpectedly
}
pub struct Missing { pub kind: Unavailable, pub detail: String }   // detail is human text, may be empty
// Reading<T> = Value(T) | Unavailable(Missing). Helpers: value(), map(), is_value(), label().
// There is deliberately NO Default, NO unwrap_or, NO From<Reading<f64>> for f64.

// time ------------------------------------------------------------------------
pub struct Timestamp { pub wall_ms: i64 /* unix ms UTC */, pub boot_ns: u64 /* CLOCK_BOOTTIME */ }
pub struct BootId(pub String);       // /proc/sys/kernel/random/boot_id, lowercase hex no dashes
pub struct SessionId(pub String);    // "YYYYMMDDTHHMMSSZ-xxxxxxxx" (sortable + 8 hex random)
pub struct TimeRange { pub start_ms: i64, pub end_ms: i64 }   // wall, inclusive start, exclusive end

// metrics ---------------------------------------------------------------------
pub struct MetricId(pub String);     // dotted, stable: "cpu.total.util", "cpu.core.7.freq", "gpu.0.temp",
                                     // "mem.used", "gpu.0.vram.used", "disk.nvme0n1.read_bps", "net.enp5s0.rx_bps",
                                     // "hwmon.<chip>.<label>", "psi.cpu.some.avg10", "thermal.throttle.core.count"
pub enum Unit { Percent, Hertz, Celsius, Watts, Volts, Amps, Rpm, Bytes, BytesPerSec, BitsPerSec,
                Count, CountPerSec, Seconds, Millis, Ratio, None }
pub struct MetricDesc { pub id: MetricId, pub unit: Unit, pub label: String, pub source: String /* e.g. "/sys/class/hwmon/hwmon2/temp1_input" or "nvml" */, pub mapping_confidence: Confidence }
pub struct Sample { pub ts: Timestamp, pub metric: MetricId, pub value: Reading<f64> }
pub struct Stats { pub current: f64, pub min: f64, pub max: f64, pub avg: f64, pub n: u64, pub missing: u64 }  // only over Value samples; None when n==0

// events ----------------------------------------------------------------------
pub enum Severity { Emergency, Alert, Critical, Error, Warning, Notice, Info, Debug }   // syslog 0..7
pub enum EventSource { Kernel, Journal, Service, File, Recorder, Test, Network, Hardware }
pub struct EventOrigin { pub kind: String /* "journal" | "kmsg" | "file" | "recorder" | ... */, pub locator: String /* journal cursor, "path:byte_offset", record id */ }
pub struct Event {
    pub ts: Timestamp, pub boot_id: Option<BootId>, pub severity: Severity, pub source: EventSource,
    pub component: Option<String>, pub unit: Option<String>, pub pid: Option<u32>, pub process: Option<String>,
    pub message: String,                 // UNTRUSTED
    pub origin: EventOrigin,             // every finding must be traceable back to this
    pub tags: Vec<EventTag>,             // classifier output: Oom, GpuReset, StorageTimeout, Thermal, Mce, PcieAer, Edac, Lockup, KernelWarn, Crash, UnitFailed, NetLinkDown, DriverReset, ...
}
pub struct EventFilter { boot, range, min_severity, sources, component, process, unit, text (case-insensitive substring), tags }

// confidence / findings -------------------------------------------------------
pub enum Confidence { Verified, Suspected, Uncertain }
pub struct Evidence { pub description: String, pub events: Vec<EventOrigin>, pub metrics: Vec<(MetricId, TimeRange)>, pub test: Option<TestRunId> }
pub struct Finding { pub id: String, pub title: String, pub confidence: Confidence, pub severity: Severity,
                     pub summary: String, pub evidence: Vec<Evidence>, pub missing: Vec<String>, pub next_tests: Vec<String>,
                     pub novelty: Novelty /* Routine | New | Repeated | NearIncident */ }

// tests -----------------------------------------------------------------------
pub enum TestKind { CpuBench, CpuStress, Ram, GpuMooseBench, GpuStress, GpuCompute, Vram, StorageRead, StorageIo, StorageWrite, NetGuided, NetThroughput, OsResponsiveness, Combined }
pub struct TestRunId(pub String);
pub struct TestSpec { pub kind: TestKind, pub name: String, pub params: serde_json::Value, pub duration_limit: Option<Duration>, pub stop: StopConditions, pub budget: ResourceBudget }
pub struct StopConditions { pub on_first_error: bool, pub max_errors: Option<u64>, pub max_temp_c: Option<f64>, pub max_duration: Option<Duration> }
pub struct ResourceBudget { pub workers: Option<usize>, pub memory_bytes: Option<u64>, pub disk_bytes: Option<u64>, pub intensity: f32 /* 0..=1 */ }
pub enum Verdict {
    CompletedNoErrors,                    // ran to completion; "no errors detected", never "hardware OK"
    VerifiedErrors { count: u64 },        // deterministic mismatch against a known answer
    Interrupted { reason: String },       // user stop, stop condition, shutdown, crash (recovered as Interrupted)
    Failed { reason: String },            // the test itself could not run correctly (worker panic, alloc failure)
    Unsupported { reason: String },       // prerequisites missing
    ProblemsDetected { count: u64 },      // completed; found problems that are not deterministic known-answer mismatches (loss, outages, suspected findings)
}
pub struct Coverage { pub requested_bytes: u64, pub covered_bytes: u64, pub inaccessible_bytes: Reading<u64>, pub note: String }
pub struct TestMismatch { pub ts: Timestamp, pub worker: u32, pub location: String, pub expected: String, pub actual: String, pub detail: String }
pub struct TestProgress { pub run: TestRunId, pub ts: Timestamp, pub fraction: Option<f32>, pub phase: String, pub errors: u64, pub metrics: Vec<(String, f64)> }
pub struct TestResult { pub run: TestRunId, pub spec: TestSpec, pub started: Timestamp, pub ended: Timestamp, pub verdict: Verdict,
                        pub time_to_first_error: Option<Duration>, pub mismatches: Vec<TestMismatch> /* capped, total in verdict */,
                        pub coverage: Option<Coverage>, pub scores: Vec<Score>, pub notes: Vec<String> }
pub struct Score { pub name: String, pub value: f64, pub unit: String, pub higher_is_better: bool }

// cancellation ----------------------------------------------------------------
pub struct CancelToken;   // Clone; cancel(), is_cancelled(), child(), sleep(dur)->bool(cancelled), deadline support

// test engine trait -----------------------------------------------------------
pub trait TestSink: Send + Sync { fn progress(&self, p: TestProgress); fn mismatch(&self, m: TestMismatch); fn note(&self, s: String); }
pub trait DiagnosticTest: Send { fn spec(&self) -> &TestSpec; fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult; }
// Fault injection for self-verification: every engine accepts an optional `FaultInjection { after_ops: u64, kind: BitFlip|WrongResult|ShortRead|... }`
// inside params under the key "inject_fault". It is rejected unless the env var HYPSICARE_ALLOW_FAULT_INJECTION=1 or the test harness flag is set,
// and any result produced with injection carries the note "FAULT INJECTION ACTIVE".

// records persisted by the store ---------------------------------------------
pub enum Record {
    SessionStart { session: SessionId, boot_id: BootId, ts, app_version, host: HostIdent, recorder_config },
    Metrics { ts: Timestamp, values: Vec<(u32 /* metric index */, Reading<f64>)> },   // compact batch
    MetricTable { index: u32, desc: MetricDesc },                                     // emitted before first use and re-emitted at each segment start
    Event(Event),
    Inventory(InventorySnapshot),            // serde_json::Value wrapper defined by hypsicare-inventory; core keeps it opaque: `Opaque { schema: String, json: Value }`
    TestStarted { run, spec, ts }, TestProgress(TestProgress), TestMismatch { run, m }, TestFinished(TestResult),
    ServiceChange { ts, unit, from, to }, Checkpoint { ts, seq }, Gap { from: Timestamp, to: Timestamp, reason },
    SessionEnd { ts, reason: EndReason /* CleanStop | Signal | Shutdown */ },
}
// A session without SessionEnd is "unterminated": that alone does NOT establish that Linux crashed.

// redaction (shared by report + mcp) -----------------------------------------
pub struct Redactor;  // redact(&str)->Cow<str>; counts by category. Categories: Hostname, Username, HomePath, MacAddress, IpAddress(v4 public + v6 global; keep RFC1918/loopback/link-local class but mask host bits per policy),
                      // SerialNumber, Uuid(dmi/product/machine-id/fs uuids), Ssid/Bssid, Email, Secret(tokens, bearer, password=..., private keys, AWS-style keys, URLs with credentials).
                      // Replacement is stable inside one export: "<host-1>", "<mac-2>" so correlation survives.
```

Paths (`hypsicare_core::paths`, honours XDG and the override env `HYPSICARE_HOME` used by every test):
data `~/.local/share/hypsicare/` (sessions/, snapshots/, results/), config `~/.config/hypsicare/` (config.toml, sharing.json),
runtime `$XDG_RUNTIME_DIR/hypsicare/` (recorder.sock, recorder.lock), state/audit `~/.local/state/hypsicare/` (mcp-audit.jsonl, app.log).

## 4. Store (`hypsicare-store`)

- Layout: `sessions/<SessionId>/{meta.json, seg-000001.hyc, seg-000002.hyc, ...}`.
- Segment = 16-byte header (magic `HYPSSEG1`, version u32, flags u32) then frames: `len u32 LE | crc32c u32 LE | payload` (payload = `Record`, encoding chosen by the store, versioned).
- Single writer per session guarded by an advisory lock; any number of concurrent readers, including while writing and after the writer died.
- `Checkpoint` every N seconds (default 5 s, configurable): flush + `fdatasync`. Unsaved tail may be lost on power cut — readers must say so.
- Recovery: a reader/opener scans to the last frame with valid length+CRC, ignores the torn tail, reports `torn_bytes`. Re-opening for append truncates the torn tail and writes a `Gap`.
- Bounded disk: per-session and global byte caps, segment rotation by size, retention by age and total size (oldest finished sessions first, never the active one, never a pinned one). Low disk (ENOSPC or free < reserve) → drop to events-only, emit `Gap`, never crash. Every step down from `Normal` (and `EventsOnly` → `Stopped`) first writes a durable note (a recorder event plus a checkpoint) naming the reason, before records are refused; the pending `Gap` is written when recording resumes, on `finish`, and (best effort) on drop. A recording that dies while degraded therefore still says so.
- Reads: `list_sessions()`, `open(session)`, iterators filtered by `TimeRange`, metric series with downsampling (min/max/avg buckets, explicit missing buckets), event query by `EventFilter` with pagination cursor, tests list, last sample time, boot ids.
- Overhead counters: bytes/s written, records/s, write latency p50/p99, fsync time.

## 5. Processes and threads

| Process | Role |
|---|---|
| `hypsicare` (GUI) | UI thread (egui), collector threads for live view, test workers, GPU thread. Reads the store directly. Talks to `hypsicared` over the control socket; if no daemon is running, recording is simply "off" and live view still works. |
| `hypsicared` | Background recorder. Survives GUI exit. Owns the session writer. Collector threads → bounded queue → writer thread. Follows journal/kmsg. Started by the GUI (detached, `setsid`) or by the shipped systemd *user* unit; neither is required. |
| `hypsicare-mcp` | MCP server. Read-only on the store + grants file. Never links test engines, service control or the helper. |
| `hypsicare-helper` | Privileged, via `pkexec`, fixed verbs only: `smart-read <dev>`, `smart-selftest <dev> short|extended|abort`, `nvme-log <dev>`, `dmi-read`, `service <start|stop|restart|enable|disable> <unit>` (only when systemd's own polkit path is unavailable). Validates `<dev>` against `/sys/block`, `<unit>` against a strict charset. Prints JSON. |

Control IPC (`hypsicare-recorder::ipc`): Unix stream socket, mode 0600, peer-uid check, frames = `u32 LE length | JSON`.
Requests: `Status`, `StartRecording{config}`, `StopRecording`, `SetConfig`, `TestRecord(Record)` (GUI forwards TestStarted/Progress/Mismatch/Finished so tests
are in the same timeline), `Annotate{text}`, `Shutdown`. Max frame 1 MiB; malformed input closes the connection, never the daemon.

Tests run in the GUI process on worker threads managed by `hypsicare-engines::runner` (configurable worker counts, per-run `ResourceBudget`,
independent or combined runs, each with its own `CancelToken`). Because the GUI forwards `TestStarted` before load begins and progress periodically,
a crash mid-test leaves an unfinished test in the recording; the previous-run view reports it as `Interrupted{reason:"recording ended while test was running"}`.

## 6. Collectors (`collect`, `inventory`, `sysmgmt`, `health`, `net`)

Every collector is a struct with `fn new(root: &SysRoot) -> Self` and `fn sample(&mut self) -> Vec<Sample>` (or a typed snapshot).
`SysRoot` (in core) is the filesystem root prefix for `/proc`, `/sys`, `/run`, `/etc`, `/dev`, `/var/log` so tests run against
**fixture trees** in `tests/fixtures/<machine>/` — that is how sensor loss, permission errors and exotic hardware are simulated.
External commands go through a `CommandRunner` trait (in core) with a real implementation (argv only, timeout, output cap) and a scripted fake.

Sources (prefer kernel interfaces, then D-Bus, then optional tools):
- CPU: `/proc/stat`, cpufreq sysfs, `thermal_throttle` counters, RAPL powercap (often root-only → `PermissionDenied`), hwmon (coretemp/k10temp/zenpower).
- Memory: `/proc/meminfo`, PSI `/proc/pressure/*`, zram, EDAC sysfs.
- GPU: NVML via `dlopen` (`libnvidia-ml.so.1`), amdgpu sysfs (`gpu_busy_percent`, `mem_info_vram_*`, hwmon), i915/xe sysfs + hwmon; DRM fdinfo for per-process usage.
- Disk: `/proc/diskstats`, `/sys/block`, `/proc/self/mountinfo`, `statvfs`. Health: `smartctl --json`, `nvme ... -o json` (optional tools), NVMe hwmon temp without any tool.
- Net: `/sys/class/net/*/statistics`, `/proc/net/dev`, netlink where simple, nl80211 via `iw` (optional) or `/proc/net/wireless`, `/proc/net/route` + ipv6_route, sock_diag or `/proc/<pid>/net` for connections; per-process bandwidth only where available (documented as limited without eBPF/root).
- Processes: `/proc/<pid>/{stat,status,cmdline,cgroup,io}`; cgroup → systemd unit mapping.
- Services: systemd over D-Bus if present; otherwise detect OpenRC/runit/s6 read-only and say what is unsupported.
- Events: journald (via `journalctl --output=json` follow/query, argv-only; optional direct libsystemd is NOT required), `/dev/kmsg` (often restricted → state it), file logs (`/var/log/{messages,syslog,kern.log,dmesg}`), pstore (`/sys/fs/pstore`) for previous-crash dumps.
- GPU driver info (inventory + shown on the GPU card and Hypsi Bench results, recorded in every snapshot so driver changes show up in snapshot diffs):
  kernel driver + module name, module version / `srcversion`, in-tree vs out-of-tree (DKMS/akmods) and taint flags, NVIDIA proprietary vs open kernel module
  (`/proc/driver/nvidia/version`, `/sys/module/nvidia/version`, NVML driver + VBIOS version), Mesa version, Vulkan driver name / driver version / API version /
  conformance version (from the wgpu adapter info and `VkPhysicalDeviceDriverProperties`), OpenGL renderer string where cheaply available, loaded GPU firmware files,
  kernel command-line GPU parameters, the distro package providing the driver and whether a repository update exists (where reliably detectable), and the last driver load/reset events.
- Inventory: DMI sysfs (`/sys/class/dmi/id`, serials are root-only → `PermissionDenied`), `/sys/devices/system/cpu` topology+cache, PCI sysfs incl. `current_link_speed/width` vs `max_link_*`, SPD/timings via `dmidecode` JSON through helper (optional), `/sys/firmware/efi`, `os-release`, modules, firmware (`fwupd` D-Bus if present, read-only).

## 7. Analysis, reporting, MCP

`hypsicare-analyze` produces, from a store session (+ live collectors when available): unified timeline windows, **Previous run**
(last saved sample, final N minutes aligned with previous-boot journal by boot id, unfinished tests, missing samples, unavailable logs),
baseline-vs-run comparison, and `IncidentReport` answering exactly:
1. What changed before the failure? 2. Which measurements/events support it? 3. What is missing or inconclusive? 4. Which targeted test narrows it down?
Rules: clock variation alone is never evidence of instability. An unterminated session alone is never evidence of a crash.
Crash evidence is ranked against what later records show: a boot that verifiably kept running (the same boot recorded again or running now, its own system journal continuing past the report, an orderly shutdown logged afterwards) overrides a *survivable* kernel report. Lockups, RCU stalls and a plain oops are at most `Suspected`; only a panic, a reset watchdog, a fatal machine check or a pstore dump is `Verified` crash evidence, and only if the boot did not log on afterwards. Crash evidence is looked for from shortly before the last saved sample to shortly after the last saved record, not for the rest of the boot.
`Confidence::Verified` belongs to findings (deterministic facts). A hypothesis (candidate cause) and an assessment are never more than `Suspected`; a routine report (seen in earlier boots at a similar rate) never drives the `VerifiedFaultReport` headline.
The default incident point is the last saved *data* (the later of the last metric sample and the newest event), because a recording can keep writing events after metrics stop (events-only mode, metrics switched off); when the two differ by more than a few sampling intervals the report lists that metrics stopped early. Records are ordered by write order within a boot, not by wall time: the recorder stores a note when the wall clock is stepped, and every analysis lists steps (and degradation notes of the store) under *missing*.
Routine background warnings (seen in earlier boots at similar rate) are classed `Routine`; first-seen or rate-changed near an incident are `New`/`Repeated`/`NearIncident`.

One query layer (`hypsicare-analyze::query`) backs the GUI, MCP and Markdown export so the three always agree (this is tested).

`hypsicare-report`: Markdown export — (a) exactly the selected entries/filters/time range, (b) everything retained. Large exports → directory with `index.md` + parts.
`preview()` returns scope, redaction counts by category and a missing-data list before anything is written. Local only. Untrusted text is escaped and fenced.

`hypsicare-mcp`: MCP (protocol 2025-06-18 or newer) over stdio (local bridge) and optional Streamable HTTP bound to 127.0.0.1 with a bearer token
(constant-time compare, token stored 0600, never logged); remote use = user-run tunnel, documented. No public listener by default.
Tools (all read-only, paginated, each result carries `source`, timestamps and `redactions`): `get_inventory`, `list_sessions`, `list_boots`,
`search_events`, `get_metric_series`, `list_metrics`, `list_test_results`, `get_test_result`, `compare_runs`, `get_incident_timeline`, `get_incident_report`, `get_previous_run`, `get_sharing_scope`.
Authorization = `sharing.json` written only by the GUI: grants `{id, scope: CurrentView{descriptor} | Session{id} | All, created, expires, revoked, redaction?}`. `redaction` is written only as `"off"` (the wizard default for a new grant, which shows identifying details); absent (or `"on"`) means on. Any other value makes the grant invalid, so it shares nothing. The output boundary runs the full `Redactor` if any active grant has redaction on, and replaces only recognised secrets when every active grant has it off.
No grant → every tool returns a clear "sharing is off" error. The server re-reads grants on every call (revocation is immediate). Every call is appended to `mcp-audit.jsonl`.
There is no shell, no file read by path, no service control, no test start. This is enforced by `crates/hypsicare-mcp/tests/structural.rs`: the manifest lists none of the engine, gpu, sysmgmt, helper, recorder, collect, health, net, inventory or app crates, and the sources never name `RealCommandRunner`, `CommandRunner`, `SysRoot`, `std::process` or `Command::new`. (`hypsicare-core` itself still exports those types, so the dependency graph alone cannot hide them, and a cargo feature would not either: features are unified across the workspace.) The same test runs in CI via `cargo test --workspace`.
Tool results wrap log text as data with an explicit untrusted-content marker.

## 8. GUI (`hypsicare-app`)

See `docs/UI_DESIGN.md` (navigation, layout, states, theme tokens) — authored by the project coordinator, binding for implementation.
All views take a `ViewModel` snapshot produced off-thread; the UI thread does no I/O. Every view must render the five data states distinctly:
value, not present, unsupported, permission denied, service absent (+ "not sampled yet").

## 9. Testing rules (apply to every contributor, human or model)

- Never run the GUI binary against the real desktop. Never set or rely on `WAYLAND_DISPLAY`/`DISPLAY` of the session. UI tests use `egui_kittest` (no window) and offscreen wgpu.
  If an X server is truly required use `xvfb-run -a` with `WAYLAND_DISPLAY` unset.
- Routine GPU tests select the software adapter (lavapipe/llvmpipe) explicitly and render small targets. Hardware GPU, full-thread CPU, large RAM and real-disk tests are `#[ignore]`d and additionally gated by `HYPSICARE_HW_TESTS=1`.
- Routine workloads are bounded: ≤ 2 worker threads, ≤ 64 MiB RAM tests, ≤ 16 MiB temp files in `tempfile` dirs, ≤ ~2 s per test.
- All state goes under `HYPSICARE_HOME=<tempdir>`. Tests never read the developer's real journal/SMART data except in explicitly ignored hardware tests.
- Every engine has known-answer tests **and** injected-mismatch tests proving it reports `VerifiedErrors`.
- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` must pass.
