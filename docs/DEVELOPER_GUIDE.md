# Developer guide

This guide is for people who change Hypsicare. It describes the code as it is in the
repository. The binding rules are in [ARCHITECTURE.md](ARCHITECTURE.md). Read that file
first. This guide does not repeat all of it.

Related documents:

- [README.md](../README.md): what the suite is.
- [USER_GUIDE.md](USER_GUIDE.md): how to use the GUI and recorder.
- [MCP_SETUP.md](MCP_SETUP.md): how to connect an AI assistant.
- [BUILD.md](BUILD.md): build and packaging.
- [TESTING.md](TESTING.md): test commands and the test layout.
- [SECURITY.md](SECURITY.md): threat model and reporting.
- [ARCHITECTURE.md](ARCHITECTURE.md): the contract between crates.
- [UI_DESIGN.md](UI_DESIGN.md): screens, states and theme tokens.
- [SHADERS.md](SHADERS.md): WGSL shaders for Hypsi Bench.
- [COMPATIBILITY.md](COMPATIBILITY.md): tested distributions and hardware.
- [RELEASE_VERIFICATION.md](RELEASE_VERIFICATION.md): release checks.

## 1. Repository layout

The repository is a Cargo workspace (resolver 3, edition 2024, Rust 1.98 or newer). The
root `Cargo.toml` lists the members and the shared `[workspace.dependencies]`. Every crate
inherits the workspace lints. Those lints set `unsafe_code = "deny"`, `missing_docs`,
`unreachable_pub`, and clippy warnings for `unwrap_used`, `todo`, `unimplemented` and
`dbg_macro`.

```
Cargo.toml          workspace, shared dependency versions, lints
clippy.toml, rustfmt.toml, rust-toolchain.toml, deny.toml
crates/             all Rust code (see section 2)
xtask/              release checks, packaging and evidence commands
assets/             logo, icons and artwork
packaging/          spec, PKGBUILD, install scripts, systemd user unit, desktop files
docs/               documentation and evidence
```

`xtask` is a workspace member. Run it as `cargo xtask <command>`: the tracked `.cargo/config.toml`
defines the alias `xtask = "run --quiet -p xtask --"`. (`packaging/BUILD.txt` and the comment at the
top of `xtask/src/main.rs` still say that there is no alias; they are out of date.) Run `cargo xtask help` for the list. The commands are
`check`, `evidence`, `dist`, `notices`, `shots`, `sample-report`, `verify-install`,
`repro`, `unit`, `deny` and `gpu-adapters`.

## 2. Crates and what they own

The table lists each crate, the binary it builds (if any) and its job. The descriptions
come from each crate's `Cargo.toml` and its module docs.

| Crate | Builds | Owns |
|---|---|---|
| `hypsicare-core` | library | The shared contract: `Reading`, `Missing`, time types, metric and event types, findings, test types and verdicts, `CancelToken`, `SysRoot`, `CommandRunner`, `Redactor`, queues, `Paths`. No I/O beyond `std` and two `rustix` calls. No `unsafe`. |
| `hypsicare-store` | library | The on-disk session store: segments, frames, checkpoints, recovery, retention, readers. |
| `hypsicare-collect` | library | Live metric collectors (CPU, memory, hwmon, disk, network, GPU, process tree). The NVML loader uses `libloading` and opens `libnvidia-ml.so.1` at run time. |
| `hypsicare-inventory` | library | Read-only hardware and OS inventory, snapshots and snapshot diffs. |
| `hypsicare-sysmgmt` | library | Devices and drivers, services, the unified event model, OS stability findings. |
| `hypsicare-health` | library | Block device map, SMART and NVMe health and self-tests, board sensors, EDAC, AER and MCE. |
| `hypsicare-engines` | library | CPU, RAM and storage test engines, presets, the test runner and the scheduler. |
| `hypsicare-gpu` | library | The wgpu Hypsi Bench renderer, the VRAM test and the GPU compute test. Shaders are in `shaders/`. |
| `hypsicare-net` | library | Network health, the guided network test, throughput and connection stages. |
| `hypsicare-recorder` | library and `hypsicared` | The recorder daemon library and its control IPC. |
| `hypsicare-analyze` | library | Timelines, previous-run reconstruction, incident reports, comparisons, and the query layer. |
| `hypsicare-report` | library | Markdown export, preview and redaction. |
| `hypsicare-mcp` | library and `hypsicare-mcp` | The MCP server: stdio bridge and optional local HTTP. |
| `hypsicare-helper` | library and `hypsicare-helper` | The small privileged helper, run through `pkexec`. |
| `hypsicare-app` | library and `hypsicare` | The egui/eframe GUI. |
| `hypsicare-e2e` | nothing (tests only) | End-to-end and cross-crate release evidence tests. Not published. |

The directory `crates/*/tests/fixtures/` holds fixture trees for the collectors and
inventory. `hypsicare-inventory` excludes its fixtures from cargo packaging because the
fixture trees contain symlink loops.

### 2.1 Dependency direction

Dependencies must not form cycles. The rules from ARCHITECTURE.md section 2 are:

- `hypsicare-core` is at the bottom. Every crate may depend on it.
- `hypsicare-store` is used by the recorder, analyze, report, mcp and app.
- `collect`, `inventory`, `sysmgmt`, `health` and `net` are used by the recorder and the app.
- `engines` and `gpu` are used by the app. The recorder sees them only through records.
- `analyze` is used by report, mcp and app.

Two rules go further than the crate graph.

- The MCP server must never link the test engines, the GPU crate, sysmgmt, health, net,
  inventory, collect, the recorder, the helper or the app. The structural test
  `crates/hypsicare-mcp/tests/structural.rs` checks the manifest and the sources. It also
  checks that the sources do not name `RealCommandRunner`, `CommandRunner`, `SysRoot`,
  `std::process` or `Command::new`. The crate graph alone cannot enforce this, because
  `hypsicare-core` exports those types. Features are unified across the workspace, so a
  cargo feature would not hide them either.
- The helper depends on `serde`, `serde_json` and `rustix` only. It does not depend on
  `hypsicare-core`. Its dependency set is kept minimal on purpose.

Note: ARCHITECTURE.md section 2 says `report` is used by `mcp`. In the manifest,
`hypsicare-report` is only a dev-dependency of `hypsicare-mcp` (for the consistency tests). The MCP crate
depends on core, store and analyze. This guide follows the manifests. See section 15.

## 3. Core contract types

The rules are in ARCHITECTURE.md section 1. This section shows the real signatures that
enforce them.

### 3.1 `Reading<T>` and `Missing`

A measurement is a `Reading<T>`. It is either a value or a reason why there is no value.

```rust
pub enum Reading<T> {
    Value(T),
    Unavailable(Missing),
}

pub enum Unavailable {
    NotPresent, Unsupported, PermissionDenied, ServiceAbsent,
    NotSampled, Asleep, Error,
    // plus an Unknown variant for forward compatibility
}

pub struct Missing { pub kind: Unavailable, pub detail: String }
```

`Reading` has no `Default`, no `unwrap_or` and no conversion to `f64`. A missing value
must not become zero. Use the helpers instead:

```rust
use hypsicare_core::{Missing, Reading};

fn read_speed(raw: Reading<String>) -> Reading<f64> {
    raw.and_then(|text| match text.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => Reading::Value(v),
        _ => Reading::missing_with(hypsicare_core::Unavailable::Error, "not a number"),
    })
}

// Show the reading in the UI with the widget helpers, never as 0.
let shown = match &reading {
    Reading::Value(v) => format!("{v:.1}"),
    Reading::Unavailable(m) => m.kind.label().to_string(),
};
```

Some `Unavailable` kinds are used like this:

- `NotPresent`: the hardware or sensor does not exist.
- `Unsupported`: it exists, but the kernel, driver or tool does not expose it.
- `PermissionDenied`: it exists, but the current user may not read it.
- `ServiceAbsent`: a daemon or tool is missing or not running. The detail names it.
- `NotSampled`: no value has been produced yet.
- `Asleep`: reading the device would wake it.

The GUI must show each of these states as a separate state (ARCHITECTURE.md section 8).

### 3.2 `Verdict`

Every test ends in a `Verdict`. The variants are listed here as the core defines them.

```rust
pub enum Verdict {
    CompletedNoErrors,                 // shown as "No errors detected"
    VerifiedErrors { count: u64 },     // deterministic known-answer mismatch
    Interrupted { reason: String },    // stopped by the user, a stop condition, shutdown or a crash
    Failed { reason: String },         // the test itself could not run correctly
    Unsupported { reason: String },    // prerequisites missing
    ProblemsDetected { count: u64 },   // completed, with findings that are not known-answer mismatches
    // plus Unknown { .. } for forward compatibility
}
```

Product wording rules apply here. A finished test says "No errors detected". It never
says "pass", "healthy" or "hardware OK". A result is "evidence worth investigating", not a
certification.

### 3.3 `Record`

The store persists `Record` values. The main variants are:

```rust
pub enum Record {
    SessionStart { /* session, boot_id, ts, app_version, host, recorder_config */ },
    Metrics { ts: Timestamp, values: Vec<(u32, Reading<f64>)> },
    MetricTable { index: u32, desc: MetricDesc },
    Event(Event),
    Inventory(/* Opaque { schema, json } */),
    TestStarted { /* run, spec, ts */ },
    TestProgress(TestProgress),
    TestMismatch { /* run, m */ },
    TestFinished(TestResult),
    ServiceChange { /* ts, unit, from, to */ },
    Checkpoint { /* ts, seq */ },
    Gap { /* from, to, reason */ },
    SessionEnd { /* ts, reason: CleanStop | Signal | Shutdown */ },
}
```

A session with no `SessionEnd` is "unterminated". That fact alone does not show that Linux
crashed. Power loss, a killed recorder or a crash all look the same from the store.

### 3.4 `CancelToken`

Every long operation takes a `CancelToken` and checks it at least every 100 ms.

```rust
use std::time::Duration;
use hypsicare_core::CancelToken;

fn long_job(cancel: &CancelToken) -> Result<(), hypsicare_core::Cancelled> {
    for chunk in 0..1000 {
        cancel.check()?;                  // returns Err(Cancelled) once cancelled
        do_chunk(chunk);
    }
    Ok(())
}

let token = CancelToken::with_timeout(Duration::from_secs(30));
let child = token.child();                 // cancelled when the parent is
// In a wait loop: `sleep` wakes early and returns true if cancelled.
if child.sleep(Duration::from_millis(100)) {
    // stop
}
```

Use `child()` for work that can be stopped on its own, such as one test run inside a
combined run.

### 3.5 `SysRoot`

Kernel files are read through `SysRoot`. A `SysRoot` maps logical absolute paths such as
`/proc/stat` onto a root directory. `SysRoot::real()` is `/`. `SysRoot::new(dir)` points at
a fixture tree.

```rust
use hypsicare_core::SysRoot;

let root = SysRoot::new(fixture_dir);      // tests: <fixture_dir>/proc/stat is "/proc/stat"
let stat = root.read_to_string("/proc/stat");   // Reading<String>
let online = root.read_trimmed("/sys/devices/system/cpu/online");
```

Missing files, permission errors and absent directories come back as `Reading` values.
They never panic.

### 3.6 `CommandRunner`

External tools run through the `CommandRunner` trait. The trait takes argv only. Nothing is
run through a shell.

```rust
pub trait CommandRunner: Send + Sync {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, Missing>;
}

use std::time::Duration;
use hypsicare_core::CommandSpec;

let spec = CommandSpec::new("smartctl", ["--json", "--info", "/dev/sda"])
    .timeout(Duration::from_secs(10))
    .output_cap(1 << 20);
```

`RealCommandRunner` spawns the process. `ScriptedCommandRunner` is the fake. Tests script
the responses for each argv, so a missing tool, a timeout or bad output can be simulated.
Collectors and engines take a `&dyn CommandRunner` or a generic runner, never a concrete
runner.

Note: the trait comment says a missing binary is `ServiceAbsent`, a permission problem is
`PermissionDenied`, and any other spawn failure is `Error`. (See `availability.rs` for the kinds.)

### 3.7 `Redactor`

Anything text-like that came from the system or from logs is untrusted. Run it through a
`Redactor` before it leaves the machine. Report export and MCP results both use it.

```rust
use hypsicare_core::{Redactor, RedactionContext, SysRoot};

let ctx = RedactionContext::detect(&SysRoot::real());   // hostname, user, home, serial, SSID
let redactor = Redactor::with_context(&ctx);
let safe = redactor.redact("login from 192.168.1.20 by robin");
let counts = redactor.counts();          // per-category occurrences and unique values
```

Replacements are stable inside one export, for example `<host-1>` and `<mac-2>`. The same
host name always gets the same placeholder, so correlation survives.

## 4. Threading model and bounded queues

ARCHITECTURE.md section 5 lists the processes. Inside a process, threads talk through
bounded channels. `hypsicare-core::queue` provides the two policies from rule 5.

| Helper | Policy | Use |
|---|---|---|
| `live_channel(capacity)` | Drop oldest. A full queue never blocks the sender. The oldest queued item is discarded and a drop counter goes up. | Live-view data for the GUI. |
| `lag_channel(capacity)` | Back-pressure. A full queue makes the sender wait. The wait polls the cancel token every 50 ms and is counted as lag. | Data bound for the recorder. |

```rust
use hypsicare_core::{CancelToken, live_channel, lag_channel};

let (live_tx, live_rx) = live_channel::<Sample>(256);
live_tx.send(sample)?;                  // never blocks; may drop the oldest
let dropped = live_rx.dropped();        // counted, shown in the diagnostics

let (rec_tx, rec_rx) = lag_channel::<Record>(4096);
rec_tx.send(record, &cancel)?;          // waits, cancellable
```

Rules that follow from this:

- Use a bounded channel for every cross-thread path. Do not use an unbounded one.
- Do not block the UI thread. The UI thread reads in-memory queues only.
- A worker thread that panics must not take the session down. Workers run behind
  `catch_unwind` at the worker boundary (rule 6).

Known limitation (from the wave1 and wave2a review reports; not re-checked for this guide): a chatty test engine blocks on a
full event queue until the consumer drains it or the run stops. Only the result publication
was decoupled from that back-pressure.

## 5. Writing a collector

A collector is a struct built from a `SysRoot`. It returns samples or a typed snapshot.
ARCHITECTURE.md section 6 sets the shape:

```rust
pub struct CpuCollector { /* previous counters, cached paths */ }

impl CpuCollector {
    pub fn new(root: &SysRoot) -> Self { /* ... */ }
    pub fn sample(&mut self) -> Vec<Sample> { /* ... */ }
}
```

Rules for a collector:

1. Read only through `SysRoot`. Never call `std::fs` on an absolute path directly.
2. Return `Reading` for every value. An unreadable file is `PermissionDenied`. A missing
   file is `NotPresent` or `Unsupported`, depending on the case.
3. Never default a missing counter to zero. A rate needs two valid samples. Until then the
   value is `NotSampled`.
4. Run external tools only through `CommandRunner`, with explicit argv and a timeout.
5. Put the source path in `MetricDesc::source`, so the GUI can say where a value came from.

### 5.1 Tests with fixture trees

Each collector that reads system files has a fixture tree under
`crates/<crate>/tests/fixtures/<machine>/`. Each machine is a directory that mimics `/proc`,
`/sys` and `/etc`. A test points a `SysRoot` at it:

```rust
let root = SysRoot::new(fixture("machines/laptop-amd"));
let mut c = CpuCollector::new(&root);
let samples = c.sample();
assert!(matches!(
    find(&samples, "cpu.total.util"),
    Reading::Unavailable(m) if m.kind == Unavailable::NotSampled
));
```

Fixtures are how sensor loss, permission errors and exotic hardware are simulated. Add a
new fixture machine when a bug depends on a layout you cannot test on the developer
machine. Fixture trees must not depend on the developer's real hardware.

Collectors that run tools get a `ScriptedCommandRunner` fake with the expected argv. Test
the missing-tool path (`ServiceAbsent`), the timeout path and the malformed-output path.

Some crates have `machines.rs` test files that run every fixture machine through the
collector. `hypsicare-collect/tests/machines.rs` and `hypsicare-inventory/tests/machines.rs`
are examples.

## 6. Adding a diagnostic engine

A diagnostic test is a `DiagnosticTest`:

```rust
pub trait DiagnosticTest: Send {
    fn spec(&self) -> &TestSpec;
    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult;
}

pub trait TestSink: Send + Sync {
    fn progress(&self, p: TestProgress);
    fn mismatch(&self, m: TestMismatch);
    fn note(&self, s: String);
}
```

`run` must always return a `TestResult`. It may not panic out of the function. It must end
with one `Verdict`.

The engines live in `crates/hypsicare-engines/` (CPU, RAM, storage) and
`crates/hypsicare-gpu/` (Hypsi Bench, VRAM, GPU compute). The runner is
`hypsicare-engines::runner`. It starts workers with a `ResourceBudget` and gives each run its
own `CancelToken`.

Steps to add an engine:

1. Add a `TestKind` variant only if no existing kind fits. Check `core::testing`.
2. Build the work from a `TestSpec`. Parameters go in `params` as JSON. Use
   `deny_unknown_fields` on the parameter struct so a renamed key fails at once.
3. Report progress through `TestSink::progress`. Report each deterministic mismatch through
   `TestSink::mismatch`. Keep the total count, because the verdict carries it.
4. Respect the stop conditions in `StopConditions`. Check `temp_exceeded` and
   `errors_exceeded` as the engines do now.
5. Return `CompletedNoErrors` only after the whole workload ran and nothing failed. Return
   `VerifiedErrors` for a known-answer mismatch. Use `ProblemsDetected` for findings that
   are not known-answer mismatches.
6. Write tests (section 6.2).

### 6.1 Fault injection gate

Engines can inject a fault to prove that they report errors. The fault is set in `params`
under the key `inject_fault`, which is `FAULT_INJECTION_PARAM`. The injector is off unless
one of these is true:

- the environment variable `HYPSICARE_ALLOW_FAULT_INJECTION=1` is set (`FAULT_INJECTION_ENV`), or
- the test harness flag is set.

Any result produced with injection carries the note `FAULT INJECTION ACTIVE`
(`FAULT_INJECTION_NOTE`). The gate is in `core::testing` and `hypsicare-engines::common`.

Do not ship a code path that injects faults without this gate.

### 6.2 Required tests for an engine

ARCHITECTURE.md section 9 requires two kinds of test for every engine:

- A known-answer test. The engine runs against a workload with a known correct result. The
  Lucas-Lehmer tests use an independent big-integer reference (`num-bigint`, dev dependency
  of `hypsicare-engines`).
- An injected-mismatch test. With fault injection enabled, the engine must report
  `VerifiedErrors`. A test that only checks the clean path proves nothing about detection.

Routine tests stay bounded: at most 2 worker threads, at most 64 MiB of RAM, at most 16 MiB
of temporary files in `tempfile` directories, and about 2 seconds per test. Hardware-heavy
tests are marked `#[ignore]` and also need `HYPSICARE_HW_TESTS=1`.

Do not write engine tests that run unbounded load on the developer machine.

## 7. The store

The store lives in `hypsicare-store`. The format is summarized here. The full description is
in [ARCHITECTURE.md](ARCHITECTURE.md) section 4.

### 7.1 Layout

```
sessions/<SessionId>/
    meta.json
    seg-000001.hyc
    seg-000002.hyc
    ...
```

A session id has the form `YYYYMMDDTHHMMSSZ-xxxxxxxx`. It sorts by time and has eight random
hex characters.

### 7.2 Segment and frame format

From `hypsicare-store/src/format.rs`:

- Magic: `HYPSSEG1` (8 bytes).
- Format version: `u32`, currently `1`. A reader refuses a newer version.
- Flags: `u32`. Bit 0 (`FLAG_JSON`) means the payload is JSON.
- Segment header: 16 bytes.
- Frame header: 8 bytes, `len: u32 LE` then `crc32c: u32 LE`, then the payload.
- Largest payload: `(1 << 24) - 1` bytes.

The CRC is CRC-32C (Castagnoli), from the `crc32c` crate. The payload is a `Record`. The
encoding is self-describing JSON. A positional format such as bincode cannot be used for
`Record` without explicit versioning (see the `hypsicare-core` crate docs).

### 7.3 Writer, checkpoints and recovery

- One writer per session, guarded by an advisory lock. Any number of readers can read a
  session while it is written, and after the writer died.
- A checkpoint record is written every N seconds. The default is 5 seconds. The range is
  1 to 3600 seconds (`CHECKPOINT_RANGE_SECS`). Each checkpoint flushes and calls `fdatasync`.
- The data after the last checkpoint can be lost on power loss. Readers must say so.
  Sudden power loss can lose the newest unsaved data.
- A reader scans to the last frame with a valid length and CRC. It ignores a torn tail and
  reports `torn_bytes`.
- Opening a session for append truncates the torn tail and writes a `Gap` record.
- A frame that decodes wrongly is skipped and counted. It does not abort the read.

Segments can have an index sidecar file. `segment.rs` caps its size. This guide did not
read the index code in detail. See section 15.

### 7.4 Bounded disk

The store has per-session and global byte caps, rotation by segment size, and retention by
age and total size. Retention removes the oldest finished sessions first. It never removes the
active session or a pinned one. When the disk is low (`ENOSPC` or free space below the
reserve), the recorder drops to events only and writes a `Gap`. It must not crash.

Known limitations, from the wave2a recorder review (not re-checked for this guide):

- Runtime changes to `max_total_bytes`, `min_free_bytes` and a raised `max_session_bytes`
  take effect from the next session. The store has no runtime setter for these limits.
- Reopening the writer with `open_append` was rejected. It takes the writer lock again and
  writes an extra `Gap`.

### 7.5 Reading

`SessionReader` is the read path. Its main methods are:

```rust
let reader = SessionReader::open_dir(session_id, &dir)?;          // or open_dir_cancellable
let series = reader.metric_series(/* ... */);                      // downsampled buckets
let page = reader.events(&EventQuery { /* ... */ }, &cancel)?;     // paged, with a cursor
let tests = reader.tests(&cancel)?;
let gaps = reader.gaps(Some(range), &cancel)?;
let clean = reader.clean_end();                                    // None means unterminated
```

Methods that take a `CancelToken` can be cancelled. Some older helpers do not yet take one,
so they are not cancellable. `list_sessions`, `session_info`
and `metric_table()` (without `_with`) are not cancellable.

Known limitation: `list_sessions` and `SessionInfo.recovery` are derived from the index for
sidecar-covered data. The field `unverified_bytes` says so. Bit rot in old covered bytes
shows up only after a read touches it, or after `reverify` or `verify_full`.

## 8. Recorder IPC

The recorder control socket is a Unix stream socket with mode `0600`. The server checks the
peer uid. Each frame is `u32 LE length` followed by JSON. The maximum frame is 1 MiB
(`MAX_FRAME`). A malformed frame closes that connection. It never stops the daemon.

The request enum, in `hypsicare-recorder/src/proto.rs`:

```rust
pub enum Request {
    Status,
    StartRecording { config: RecorderConfig },
    StopRecording,                       // ends the session; the daemon stays up, idle
    SetConfig { patch: ConfigPatch },    // changes the open session without restart
    TestRecord(Record),                  // only TestStarted, TestProgress, TestMismatch, TestFinished
    Annotate { text: String },           // capped at 8 KiB
    Shutdown,                            // ends the session and exits
}
```

The GUI forwards test records through `TestRecord`, so a test shows up in the same timeline
as the samples. Because the GUI sends `TestStarted` before load begins, a crash in the middle
of a test leaves an unfinished test in the recording. The previous-run view then reports it
as `Interrupted` with the reason `recording ended while test was running`.

The recorder command line is documented in its own help text. The subcommands are
`run` (the default), `status [--json]` and `stop`. Run `hypsicared --help` to see the flags.

Exit codes for `run`: `0` stopped as asked, `1` failed, `2` usage error, `3` another recorder
is running, `4` stopped with problems.

The `hypsicare-recorder` tests include a fake recorder log that is bounded. Keep recorder
tests bounded too.

## 9. Analysis and the query layer

`hypsicare-analyze` builds the views of a recording. It does not read the store directly
from the GUI or the MCP server. It uses the same query layer for all three consumers.

- `analyze::query` backs the GUI, the MCP tools and the Markdown export. The three must
  agree, and a test checks this.
- `analyze::scope` defines `Scope`. A scope selects what a query reads: a session, a time
  range, a view descriptor or all retained data. `Scope` is the single data path for the
  GUI, MCP and export. Do not add a second way to read the store for one of them.
- `analyze::previous_run` reconstructs the last unterminated recording.
- `analyze::incident` builds an `IncidentReport` that answers four questions: what changed
  before the failure, which measurements and events support it, what is missing or
  inconclusive, and which targeted test narrows it down.
- `analyze::compare` compares a baseline with a run.

Rules from ARCHITECTURE.md section 7:

- Clock variation alone is never evidence of instability.
- An unterminated session alone is never evidence of a crash.
- Routine warnings seen at a similar rate in earlier boots are classed `Routine`.
  First-seen or rate-changed warnings near an incident are `New`, `Repeated` or `NearIncident`.

Known limitations from the wave2a analyze review (not re-checked for this guide):

- Without an injected system journal, previous-run classification stays at `Uncertain` at best. The GUI and MCP use the journal reader for the previous boot when one is available; see item 12 of `docs/evidence/KNOWN_LIMITATIONS.md`.
- Crash recognisers trust the collector's `EventSource` attribution. A file that sysmgmt
  cannot attribute to the kernel (source `File`) never counts as a crash signal.
- Earlier-boot metric comparison reads only the last 2 hours of up to 4 boots. It needs at
  least 3 boots that have the metric.

## 10. How to add a GUI view

The GUI is `hypsicare-app`. The shell is `app.rs`, the navigation is `nav.rs`, and the views
are in `src/views/`. The full screen list and layout are in [UI_DESIGN.md](UI_DESIGN.md).

### 10.1 The `View` contract

The trait is in `crates/hypsicare-app/src/views/mod.rs`:

```rust
pub trait View {
    fn id(&self) -> ViewId;                              // constant; matches the file
    fn title(&self) -> &str { self.id().title() }        // default from ViewId
    fn ui(&mut self, ui: &mut egui::Ui, ctx: &mut ViewCtx<'_>);   // every frame; no I/O
    fn on_show(&mut self, _ctx: &mut ViewCtx<'_>) {}     // user navigated here
    fn on_hide(&mut self, _ctx: &mut ViewCtx<'_>) {}     // user navigated away
}
```

The shell calls `on_show` once when the view opens, `ui` every frame while it is visible,
and `on_hide` once when the user leaves. `ViewCtx` gives the view the shared `AppState` and
the `Services`.

Rules every view follows (from the `views/mod.rs` module docs):

- No I/O on the UI thread. Anything that reads a file, runs a tool or queries the store is
  a job. Keep a `jobs::Async` in the view, start it with
  `Async::start(&ctx.services.jobs, "name", |cancel| ...)`, and poll it each frame.
- Show a `Reading` with `widgets::reading_value` or `widgets::reading_label`. Never print
  `0`, `n/a` or an empty graph for missing data.
- Link evidence with `ViewCtx::evidence_link`.
- Route any action that changes the system through `ViewCtx::confirm`.
- Change only the view's own file. Do not edit `mod.rs`, the shell or the widgets for one
  view. If the shell lacks something, write it in the change request.

To add a view:

1. Add a `ViewId` variant in `nav.rs`. Give it a title and a slug. Keep the rail order.
2. Add the file `src/views/<name>.rs` with a struct that implements `View` and derives or
   implements `Default`. `all_views` builds each view with `Box::<YourView>::default()`.
3. Register it in `views/mod.rs` (the `pub use` and `all_views`).
4. Feed its data through a data provider (section 10.2).
5. Add a headless test (section 10.3) and a screenshot entry.

### 10.2 Data provider and demo provider

All data the UI shows comes through `services::source::DataSource`. Two implementations
exist:

- `LiveSource` reads the real machine with the `hypsicare-collect` sampler.
- `services::demo::DemoSource` is the synthetic data source used by `--demo`, by tests and by
  screenshots.

Test fakes implement the same traits. A view therefore never knows whether it runs on real
or synthetic data. The demo machine is clearly synthetic. Every metric's source says
`demo (synthetic)`. Its values depend only on the sample index, not on wall-clock jitter.
The demo exercises every data state: a value, a metric that needs permission, one the
kernel does not expose, one that does not exist, and more.

Each `DataSource` method may block. The GUI only calls it from job threads.

### 10.3 Headless tests with egui_kittest

UI tests use `egui_kittest`. These run without a window and without taking focus on the
developer desktop. The `crates/hypsicare-app/tests/` directory has one `view_<name>.rs` file
per view, plus `shell.rs`, `hostile.rs`, `handoffs.rs` and `screenshot.rs`.

Rules for UI tests (ARCHITECTURE.md section 9):

- Never run the GUI binary against the real desktop.
- Do not rely on `WAYLAND_DISPLAY` or `DISPLAY`.
- If a test really needs an X server, use `xvfb-run -a` with `WAYLAND_DISPLAY` unset.
- Use the software adapter for GPU rendering.

### 10.4 `--demo`, `--view`, `--screenshot`

The `hypsicare` binary has these flags, from `crates/hypsicare-app/src/cli.rs`:

```
hypsicare [--demo] [--home DIR] [--session ID] [--view VIEW] [--theme system|dark|light|black] [--scale PERCENT|auto]
hypsicare --screenshot VIEW OUT.png WxH [--demo] [--theme system|dark|light|black] [--scale PERCENT|auto]
hypsicare --version | --help
```

- `--demo` uses synthetic data.
- `--home DIR` sets the data and settings directory. It overrides `HYPSICARE_HOME`.
- `--session ID` selects a session.
- `--view VIEW` starts on a view. The slugs are `overview`, `processes`, `hardware`,
  `stability`, `moose_bench`, `results`, `storage`, `board`, `devices`, `services`, `events`,
  `os_stability`, `network`, `timeline`, `previous_run`, `incident`, `ai_access`, `export`
  and `settings`. Titles such as `Hypsi Bench` (and the old `Moose Bench`) are also accepted. Case is ignored, and `-`,
  `_` and space are treated alike.
- `--theme` sets the theme: `system`, `dark`, `light` or `black` (`darker` is also accepted for black). In screenshot and
  demo mode `system` is dark and the desktop is not asked.
- `--scale` sets the interface scale (50 to 300 percent, or `auto`). A screenshot without it is drawn at 100 %;
  `WxH` is always the size of the picture in pixels.
- `--screenshot VIEW OUT.png WxH` renders one view offscreen to a PNG and exits. The size
  edges must be between 200 and 4096 pixels. No window is opened. No GPU adapter is chosen.
  The screenshot never writes the user's configuration.

`cargo xtask shots` writes one screenshot per view with `--demo --screenshot`
into `target/evidence/shots`. Add `--all-themes` for all three themes (dark, light and black).

## 11. The MCP server

`hypsicare-mcp` is a read-only server. Its design is in ARCHITECTURE.md section 7. The
binary has these subcommands, from `crates/hypsicare-mcp/src/cli.rs`:

```
hypsicare-mcp [--home DIR] [stdio]                         serve MCP on stdin and stdout (default)
hypsicare-mcp [--home DIR] serve-http [--port N] [--bind ADDR] [--allow-host HOST]... [--allow-origin ORIGIN]...
hypsicare-mcp [--home DIR] token show|rotate               show (once) or replace the HTTP bearer token
hypsicare-mcp [--home DIR] print-config claude-desktop|claude-code|generic-http [--port N]
hypsicare-mcp --version | --help
```

Structure:

- `stdio.rs` and `http.rs` are the two transports. HTTP uses the Streamable HTTP style and
  listens on `127.0.0.1` by default. `httparse` parses the request head. The limits and the
  routing are in `http.rs`.
- `jsonrpc.rs` and `server.rs` handle protocol messages. The server speaks four protocol
  versions (2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05). It answers the version the client
  requests when it supports it, and 2025-11-25 otherwise.
- `token.rs` holds the bearer token. It is stored with mode `0600`, compared in constant time
  (`subtle`), and never logged.
- `grants.rs` reads `sharing.json`. Only the GUI writes that file. Each grant has a scope:
  `CurrentView`, `Session` or `All`. It has a creation time, an optional expiry and a
  revocation flag. The server re-reads the grants on every call, so revocation takes effect
  at once. With no active grant, every tool returns a "sharing is off" error.
- `audit.rs` appends each call to `mcp-audit.jsonl`.
- `access.rs`, `hosts.rs`, `shield.rs` and `params.rs` hold the access checks, host checks,
  input shielding and parameter parsing.
- `tools/` holds the tool implementations: `sessions.rs`, `events.rs`, `analysis.rs` and
  `mod.rs`.

The tools, as the code registers them:

- `sessions.rs`: `get_sharing_scope`, `list_sessions`, `list_boots`, `list_metrics`,
  `get_metric_series`, `get_inventory`.
- `analysis.rs`: `compare_runs`, `get_incident_timeline`, `get_incident_report`,
  `get_previous_run`.
- `events.rs`: `search_events`, `list_test_results`, `get_test_result`.

That is 13 tools. ARCHITECTURE.md section 7 lists 12 and does not list `get_previous_run`. See section 15.
`print-config` and the parameter tables for each tool are in [MCP_SETUP.md](MCP_SETUP.md).

All tools are read-only and paginated. Each result carries `source`, timestamps and
`redactions`. Log text is wrapped as data with an untrusted-content notice.

The server has no shell, no file read by path, no service control and no test start. The
structural test in `crates/hypsicare-mcp/tests/structural.rs` checks this. Other MCP tests are
`authz.rs`, `consistency.rs`, `fuzz.rs`, `http.rs`, `process.rs`, `protocol.rs`, `review.rs`
and `tools.rs`.

Known limitations (the full list is `docs/evidence/KNOWN_LIMITATIONS.md`, items 23 to 41):

- There is no SSE or GET stream (a GET returns 405).
- A multi-view union is exact only where one view can express it.
- With redaction on, late host names use MCP-side literals, so placeholder numbers can skip.
- Redaction is best effort (see [SECURITY.md](SECURITY.md)). Per grant, the output boundary applies the
  `Redactor` in full when redaction is on, and only the secrets (`shield::HIDDEN_WHEN_OFF`) when every active grant
  is off. The identifier layer gives filesystems, interfaces, disks and hwmon devices opaque
  metric ids (`fs.m<hash>`, `net.if<hash>`, `disk.d<hash>`, `hwmon.h<hash>`); a new collector must
  not build a metric id from a name, a path or a serial.

Do not add a tool that starts a test, changes a service, reads a file by path or runs a
command. If a feature needs one of those, it does not belong in the MCP server.

Setup for users is in [MCP_SETUP.md](MCP_SETUP.md).

## 12. The privileged helper

`hypsicare-helper` is the only code in the suite that runs as root. It runs through
`pkexec`. Its design is in its crate docs (`crates/hypsicare-helper/src/lib.rs`).

Verbs (from `args.rs`):

- `smart-read <dev>`: read SMART data (`smartctl`). The GUI tries `smartctl` without privilege first.
- `smart-selftest <dev> short|extended|abort`: start or abort a drive self-test.
- `nvme-log <dev>`: read an NVMe log.
- `dmi-read`: read the SMBIOS memory table.
- `--version` and `capabilities` need no root.

Validation rules:

- `args::parse_args` reads raw argv into a typed `Invocation`. The grammar is strict. The
  argument count and length are capped. Every argument is treated as attacker-controlled.
- A device name must pass `DeviceName::parse`. It must match `[a-z][a-z0-9]*`, be at most 31
  bytes, not be a virtual device family, and be a well-formed NVMe name when it starts with
  `nvme`. The device is then checked against `/sys` and `/dev` through the injectable
  `DeviceProbe`.
- `plan::plan_command` builds the command from a fixed list of directories. It uses an
  absolute program path, an explicit argv and a fixed environment. No shell, no `PATH` lookup
  and no caller-supplied path.
- `exec::Executor` runs the plan with a timeout and an output cap.
- `output::Envelope` is the one JSON document on stdout. Diagnostics go to stderr.
- Exit codes match the JSON `error.code`: `0` ok, `1` tool_failed, `2` usage, `3` invalid_device_name,
  `4` not_privileged, `5` device_rejected, `6` tool_missing, `7` timeout, `8` output_too_large,
  `9` verb_not_allowed, `10` spawn_failed, `11` internal, `12` bad_tool_output.
- The helper hardens itself at start (`harden.rs`) and writes an audit trail (`audit.rs`).
- The polkit policy action is chosen from the exact executable path. The helper ships one
  executable per class. The class names are `DriveRead`, `DriveSelftest` and `Dmi`
  (there is no service class; the `service` verb was removed). The executables are
  `hypsicare-helper-drive-read`, `hypsicare-helper-drive-selftest` and `hypsicare-helper-dmi-read` in
  `/usr/libexec/hypsicare`, as `Class::LIBEXEC_DIR` sets. They are hard links of `hypsicare-helper`
  (copies in the deb). The policy file is `crates/hypsicare-helper/data/org.hypsicare.helper.policy`,
  installed to `/usr/share/polkit-1/actions/`; it has three actions. The polkit prompt itself was never exercised.

Rules for changes to the helper:

- Add a verb only when no unprivileged path exists. Each new verb needs a parser test, a
  validation test and a failure-path test, all run through the `Runtime` fake without root.
- Keep the dependency set minimal. Each dependency is justified in `Cargo.toml`.
- Do not add a verb that changes clocks, firmware, drivers or disk contents unless the user
  approved that one action in the GUI (rule 3).

The GUI calls the helper by its per-class executable, for example
`pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda`, as the crate docs
show. Callers parse `data` in the envelope, not raw tool output.

## 13. Coding rules

ARCHITECTURE.md section 1 is binding. The rules that most often matter when you write code:

1. Rust only. Shaders are WGSL under `crates/hypsicare-gpu/shaders/`. See [SHADERS.md](SHADERS.md).
2. Missing data is never zero and never a pass. Use `Reading<T>` and `Verdict`. No
   `unwrap_or(0.0)` on a sensor path. No `Default` that gives a plausible number.
3. No root in normal use. Privileged work goes through the helper or systemd's own polkit prompts.
4. Detect features at run time. A missing tool or service is a state, never a panic and never
   an empty success.
5. Threads never block the GUI. Use bounded queues (section 4).
6. Every long operation takes a `CancelToken` and checks it at least every 100 ms. Cancellation
   and panics release memory, files, GPU objects and threads, and never lose the session.
7. Log content is untrusted data. Never put it in a shell command, a path or unescaped Markdown.
   Never use `sh -c`. Spawn external tools with explicit argv.
8. Headless development. Tests never open a window on the developer desktop.
9. Licensing. The project is GPL-3.0-or-later. Dependencies must be GPL-3-compatible. NVML is
   loaded with `dlopen` at run time only. `deny.toml` enforces the licence list and bans
   duplicate egui, eframe and wgpu versions. Its one exception for the bundled UI font is
   pending a maintainer decision.
10. Unsafe code needs a `// SAFETY:` comment. Crates that do not need unsafe use
    `#![forbid(unsafe_code)]`. The workspace lints deny `unsafe_code`.

Lint settings from the workspace `Cargo.toml`: `unwrap_used` is a warning. This is rule 2 in
code, so use explicit handling on sensor paths. `mem_forget` and `todo` are warnings too.
`print_stderr` is allowed.

## 14. Contributing

### 14.1 Before you open a change

Run these in the repository root:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

These three commands must finish without failure (ARCHITECTURE.md section 9). `cargo xtask check`
runs the same checks, plus `cargo deny`, a packaging-files check and a release build. Use it before a release.
Check [BUILD.md](BUILD.md) and [TESTING.md](TESTING.md) for the full list, the environment
variables and the ignored hardware tests. Do not run the release build or the hardware tests
on a shared machine without a reason.

Keep the test workload small (section 6.2). Do not run full-thread CPU, large RAM or real-disk
tests in the routine suite.

### 14.2 Commit style

The repository history uses short imperative subjects. Examples from the recent history:

- `Add the AI access and Export views, shared scope collection, Copy as Markdown hooks`
- `Make the hardware view tests independent of when the root ui gets its style`
- `Shell hand-offs, one result path, shared widgets, honest helper argv`

Keep the subject line short and describe the change in plain words.

### 14.3 Where the design lives

- Contract and rules: [ARCHITECTURE.md](ARCHITECTURE.md).
- Screens and states: [UI_DESIGN.md](UI_DESIGN.md).
- Hypsi Bench design: [MOOSE_BENCH_CONCEPT.md](MOOSE_BENCH_CONCEPT.md).
- Engineering review reports: `docs/evidence/reviews/` (section 16).

## 15. Known contradictions and gaps

Differences between this guide, the code and the older design documents. The code and the manifests are the truth.

- ARCHITECTURE.md section 2 says `report` is used by `mcp`. It is only a dev-dependency of the MCP crate.
- ARCHITECTURE.md section 7 lists 12 MCP tools and the older protocol range. The code registers 13 tools
  (the extra one is `get_previous_run`) and speaks four protocol versions.
- ARCHITECTURE.md and UI_DESIGN.md have an older verdict vocabulary (no "Problems detected") and describe
  Ctrl+1 to Ctrl+9. The code has Ctrl+1 to Ctrl+8.
- `packaging/BUILD.txt` and the header of `xtask/src/main.rs` say there is no cargo alias. There is one.
- `paths.rs` defines `app.log`, and no code writes it.
- The workspace `repository` URL (and the same URL in the spec, the PKGBUILD and the metainfo) is a placeholder.
- `docs/evidence/KNOWN_LIMITATIONS.md` item 63 describes the top-bar search of 0.1.0. That box is gone: each
  view that filters by text has its own field.
- The GUI's `--demo` and `--screenshot` flags are documented from `cli.rs`. Screenshots are rendered on a
  software adapter and the host evidence shows 19 views. That evidence covers no windowed launch; later
  runs used private KWin (Wayland) virtual desktops only.

## 16. How the project was developed

Review reports and evidence are kept in `docs/evidence/reviews/`, in waves:

- `wave1/` covers the lower crates: collect, engines, gpu, health, inventory, net, store and
  sysmgmt. It has `impl-*.md` (what was built), `review-*.json` (review findings) and
  `fix-*.md` (what was fixed and what remains).
- `wave2a/` covers analyze, app, helper, recorder and the core update, with the same file kinds.
- `wave2b/` covers mcp and report, and the GUI view reviews `views-*.md`.
- `wave2c/` covers the Moose Bench, the app merge, sharing and export, and the end-to-end suite.
- `wave3/` holds the packaging work and the release gates (crash truth, engine truth, GUI safety, security and
  the rechecks).
- `docs/` holds the notes of the documentation writers that list claims they could not confirm.

The `fix-*.md`, `gate-*.json` and `views-*.md` files list what was implemented and the known limitations.
They are history: some later commits changed behaviour, so check the code and
`docs/evidence/KNOWN_LIMITATIONS.md` for the current state. If you fix a limitation, update that file.

## 17. Quick reference

| Task | Where to look |
|---|---|
| Add a sensor | `crates/hypsicare-collect/src/`, fixture under `tests/fixtures/` |
| Add a test engine | `crates/hypsicare-engines/src/` (section 6) |
| Add a GUI view | `crates/hypsicare-app/src/views/` (section 10) |
| Add an MCP tool | `crates/hypsicare-mcp/src/tools/` and the structural test (section 11) |
| Change the store format | `crates/hypsicare-store/src/format.rs`, plus compatibility tests |
| Add a helper verb | `crates/hypsicare-helper/src/args.rs` and `plan.rs` (section 12) |
| Run the checks | `cargo fmt --all --check`, clippy with `-D warnings`, `cargo test --workspace`, or `cargo xtask check` |
