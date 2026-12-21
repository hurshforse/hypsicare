hypsicare-recorder is implemented: the library plus the `hypsicared` binary. fmt --check and clippy `--all-targets -D warnings` are clean, and `cargo test -p hypsicare-recorder` passed twice. I edited only `crates/hypsicare-recorder/` and committed nothing.

## Public API (crate `hypsicare_recorder`, all items documented)
- `recorder`: `Recorder::{start, dispatch, status, ipc_stats, request_shutdown, shutdown_requested, wait, run, stop}`, `RecorderOptions::{new, hermetic}`, `ShutdownReport`, `ServiceSpec`, `InventorySpec`, `MAX_ANNOTATION_BYTES`. Every data source is injectable: sysroot, command runner, store, clock, collector factory, event sources, services, inventory, IPC limits, gap thresholds.
- `session`: `EventSourceSpec {System, None, Custom}`.
- `config`: `Settings`, `CollectorKind`, `EventRate`, `ConfigPatch` (live changes, with `applied` and `deferred` fields), TOML load and validation.
- `proto`: `Request`, `Response`, `ConfigReport`, frame codec (u32 length plus JSON, 1 MiB cap, per-frame deadlines), `read_frame`/`write_frame`, `read_message`/`write_message`.
- `ipc`: `IpcServer`, `IpcLimits`, `IpcStats`, `Handler`, `peer_allowed`. The socket is 0600, checks the peer's uid via SO_PEERCRED, bounds connections, and refuses paths over 107 bytes.
- `client`: `RecorderClient` (`status`, `start_recording`, `stop_recording`, `set_config`, `test_record`, `annotate`, `shutdown`), `ReconnectingClient`, `DaemonProbe`, `probe`, `probe_with_timeout`, `is_daemon_running`, `ClientError`.
- `spawn`: `spawn_detached`, `SpawnOptions`, `SpawnOutcome`, `systemd_user_unit(exe)`, `DAEMON_BINARY`, `LOG_FILE`.
- `status`: `Status`, `DaemonState`, `SessionStatus`, `PreviousSession`, `OverheadStatus`, `QueueStatus`, `CollectorStatus`, `EventSourceStatus`, `InventoryStatus`.
- `clock`: `Clock`, `SystemClock`, `ManualClock` (injectable suspend and wall-step), `GapDetector`, `GapConfig`.
- `lock`: `InstanceLock` (flock). `selfmeter`: `ProcessMeter`, `RateMeter`. `signals`: `SignalWatcher`.
- `once` (`run_once`, `OnceReport`), `cli` (`Cli`, `main_with_args`).
- Producers: `events` (`EventLimiter`, `KmsgFollower`), `services`, `inventory` (`InventoryProvider`), `collectors` (`CollectorFactory`, `default_factory`).
- `error`: `RecorderError`, `ErrorCode`, `ControlError`.

## Fully implemented
- **Daemon:**
  - One `SessionWriter`; collector threads feed a lag channel into the writer. Event followers cover journal and kmsg (I wrote `KmsgFollower` because `KmsgReader` has no follow). Storms are summarised, not silently dropped.
  - The inventory is taken at start and again when its fingerprint changes. Service-state changes are tracked, with the first poll as baseline. `NetMonitor` is opt-in, wrapped as a collector.
  - Checkpoint cadence defaults to 5 s and can be changed live. SessionStart and SessionEnd carry CleanStop, Signal or Shutdown.
  - A previous unterminated session is reported via Status, worded as "does not show that the system crashed".
  - The recorder trims old sessions to the store cap minus room for one session. It sweeps synchronously at session start, on session stop and cap changes, every 60 s, and within seconds when the writer reports it hit the store cap.
  - Low disk degrades visibly (events-only, then stopped) and recovers. Gap records are written for suspend, stall and overload. A wall-clock step is an event, not a gap.
  - Self-measurement (CPU % including waited-for child processes, RSS, bytes/s, records/s, queue depth and loss, per-collector durations) appears in Status and as `recorder.*` metrics.
  - Missing data is always `Reading::Unavailable` with a reason.
- **Control IPC:** all seven requests behave as in ARCHITECTURE §5. `TestRecord` accepts only the Test* variants; anything else gets `Forbidden`. Annotations are capped at 8 KiB.
- **CLI:** `hypsicared` supports run, `--detach`, status, stop, `--config`, `--interval`, `--checkpoint`, `--collectors`, `--no-events`, `--no-services`, `--no-inventory`, `--net-monitor`, `--net-probes`, `--no-record`, `--once`, `--sysroot`, `--json`, `--version`. Exit code 3 means another instance is running; 2 means a usage error. The daemon runs without systemd.

## Test counts (`cargo test -p hypsicare-recorder`, identical on both runs)
| Binary | Passed |
|---|---|
| lib unit tests | 45 |
| `tests/daemon.rs` | 7 |
| `tests/ipc_hardening.rs` | 5 |
| `tests/process.rs` | 11 |
| `tests/sources.rs` | 11 |
| `tests/soak.rs` | 1 ignored |

That is 79 passed and 0 failed. `appender_child` in `process.rs` is among the 11. It is the child half of the kill-loop test and does nothing when run on its own, so the real count is 10.

- **Child-process e2e:**
  - Clean stop through the CLI.
  - SIGTERM gives reason `Signal`.
  - SIGKILL mid-recording leaves an unterminated session whose last sample is within 2.5 s of the kill (checkpoint 1 s, interval 250 ms).
  - Restart reports the previous session and starts a new one.
  - `--detach` runs the daemon as its own session leader (verified from /proc).
  - Second instance exits 3.
  - `--once`, `--version` and bad arguments behave as specified.
- **Kill loop:** 24 iterations of SIGKILL during heavy appends with segment rotation.
  - Records are a gap-free prefix, with no corrupt regions and at most one torn frame.
  - Everything up to the last reported checkpoint survives, and odd iterations resume and finish cleanly.
- **Other tests:**
  - IPC hardening: garbage, oversize, truncated, slow-loris, flood, forged records.
  - Event storm summary, unavailable event source, service changes, inventory change and failure, `NetMonitor`.
  - Suspend gap with the injected `ManualClock`.
  - Low disk and ENOSPC through `LimitedIo`.
  - Retention making room at session start, and `ReconnectingClient` not replaying writes.
- **Soak (`tests/soak.rs`, `#[ignore]`, `HYPSICARE_SOAK=1`):** run once to completion, 180 s, passing.
  - 12 sessions wrote 28.6 MB against an 8 MiB cap; 2 sessions and 4.8 MB remained on disk.
  - The writer was never degraded in 180 status polls, and RSS stayed at 14.4 to 14.7 MiB.
  - It first failed and exposed a real bug: retention ran only at start and every 300 s, so the writer sat at the store cap. That is now fixed.
- **Overhead (`examples/overhead.rs`, release build, DISPLAY unset, 10 s each, collectors cpu, memory, hwmon, disk, net, gpu). CPU is percent of one core on a 32-thread machine.**

| Interval | Independent CPU (/proc/self/stat) | Recorder-reported CPU | RSS | Write rate | Records |
|---|---|---|---|---|---|
| 1 s | 1.9 % | 1.3 % | 32 MiB | 10.7 kB/s | 7/s |
| 0.25 s | 5.3 % | 4.9 % | 32 MiB | 41 kB/s | 25/s |

  - Write latency p99 is 0.03 ms, with no queue loss.
  - At 0.25 s the `gpu` collector dominates the per-cycle cost (mean 8 to 12 ms, max about 60 ms).
  - Adding the `process` collector at 0.25 s raised CPU to 9.4 % (mean 10.8 ms per cycle).

## NOT or only partially implemented
- **Capacity changes:** the store has no setter for capacity limits, so some live `SetConfig` changes are deferred to the next session and reported in `ConfigReport.deferred`. Checkpoint cadence and lowering the session cap take effect live. Raising the session cap, `max_total_bytes` and `min_free_bytes` apply from the next session.
- **Stall gaps:** these have unit tests in `clock.rs` only. The integration test injects a suspend and a wall step, not a monotonic stall.
- **`--once` inventory:** the process test runs it with `--no-inventory`, so the real inventory tools are not run on this machine. The inventory path is covered with a fake provider.
- **Hard-kill test coverage:** SIGKILL is a process kill. Power-loss durability depends on the store's `fdatasync` and is not testable here.
- **Segment rotation:** it is not exercised through the daemon, because `RecorderConfig` cannot set the segment size. It is covered by the kill-loop test, which uses 256 KiB segments directly on the store.
- **SIGTERM reason:** it is `Shutdown` only if `systemctl is-system-running` says "stopping", and otherwise `Signal`.
- **Not run:** the systemd user unit text was never loaded into systemd (I started no services).
- **Cap-hit sweep:** the sweep triggered when the writer reports the store cap has no fast test. The soak covers it, and the policy arithmetic has a unit test.
- **GPU cost:** the `gpu` collector (up to 60 ms) is the main cost at short intervals.

## Slips and quirks to know
- Several early cargo commands ran without `CARGO_TARGET_DIR` and built into the shared `target/debug`. All later commands used `target/agents/hypsicare-recorder`.
- An early failing test run left one stray `hypsicared` process and two temp dirs. I killed the process and removed the dirs.
- tracing has no subscriber in the workspace, so I wrote a minimal stderr one in the private `logging` module.

## Change requests for other crates
- `hypsicare-store`: expose a runtime setter for `max_total_bytes`, `min_free_bytes` and the session cap on `SessionWriter`, and make the segment size configurable via `RecorderConfig` or `WriterConfig::from_recorder`.
- `hypsicare-sysmgmt`: give `KmsgReader` a native follow mode, so `KmsgFollower` can go.
- `hypsicare-core`: re-export `format_rfc3339_ms` at the crate root (it is reachable via `time::`), and add a `Timestamp::unix_ms()` accessor. Tests had to use `wall_delta_ms`.

## Dependencies added (own Cargo.toml)
- `signal-hook-registry 1.4.9` (MIT OR Apache-2.0; already in Cargo.lock).
- `rustix` features `fs`, `process`, `net`, `time` (Apache-2.0 OR MIT).
- `libc` (MIT OR Apache-2.0), `toml` (MIT OR Apache-2.0), `crossbeam-channel` (MIT OR Apache-2.0), `parking_lot` (MIT OR Apache-2.0).
- `serde`, `serde_json`, `thiserror` and `tracing` are workspace deps, and `hypsicare-core`, `-store`, `-collect`, `-inventory`, `-sysmgmt` and `-net` are workspace crates.
- Dev-deps: `tempfile` and `proptest`.
- The only `unsafe` is in `src/signals.rs`, with a SAFETY comment. Everything else is under `deny(unsafe_code)`.

Final summary: fmt --check clean, clippy -D warnings clean on all targets, and `cargo test -p hypsicare-recorder` passed twice with 79 passed, 0 failed, 1 ignored (soak, which passed separately).