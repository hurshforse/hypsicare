All seven items are done. `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` are all green. I ran the workspace test suite twice with `HYPSICARE_HOME` set to a tempdir and DISPLAY/WAYLAND_DISPLAY unset. `cargo test -p hypsicare-core` is also green twice. Nothing is committed.

## New core API

**1. `Verdict::ProblemsDetected { count: u64 }`** (`crates/hypsicare-core/src/testing.rs`)
- It means the test ran to completion and found problems that are not deterministic known-answer mismatches.
- It is conclusive: `is_conclusive()` returns true for it.
- It serializes as `{"ProblemsDetected":{"count":N}}`, and the forward-compat tag list now includes it.
- New helpers:
  - `Verdict::has_problems()`
  - `Verdict::found_anything()` is true for `VerifiedErrors` or `ProblemsDetected`.
  - `Verdict::headline() -> String` gives wording like "Problems detected — 3", "Errors detected — 2", "Completed, no errors detected", "Interrupted", and so on.
- `label()` returns "problems detected".
- Verdict tests cover all of this.

**2. `TestResult.findings: Vec<Finding>`** with `#[serde(default)]`.
- `with_verdict` initialises it empty.
- A test checks that old JSON without the field still decodes.
- `hypsicare-core` re-exports `Finding`; the import in `testing.rs` is `crate::finding::Finding`.

**3. `TestSink::errors_total(&self, _n: u64) {}`** (defaulted).
- `NullSink` ignores it.
- `CollectingSink` records the values; read them with `errors_totals() -> Vec<u64>`.

**4. `Unavailable::Asleep`**
- `label()` returns "asleep".
- `Missing::asleep(detail)` is new.
- It is in `Unavailable::ALL`, which is now 8 entries, between `NotSampled` and `Error`.

**5. `SysRoot` retry on EINTR/EAGAIN**
- A private `retry_transient` helper makes up to 5 attempts, with a 1 ms to 4 ms pause on EAGAIN.
- It wraps `read_bytes` and everything built on it, plus `list_dir` and `read_link`.
- A unit test covers EINTR, EAGAIN, persistent EAGAIN and a non-retryable error.

**6. Crate-root re-exports and the scripted runner**
- `hypsicare-core` now re-exports `FAULT_INJECTION_NOTE`, `FAULT_INJECTION_ENV`, `FAULT_INJECTION_PARAM` and `FaultInjectionError`.
- It also re-exports `ScriptedCallback` and `CallObserver`.
- `ScriptedResponse::Callback(Arc<dyn Fn(&CommandSpec) -> Result<CommandOutput, Missing> + Send + Sync>)` is new. `ScriptedResponse` now has a manual `Debug` impl.
- `ScriptedCommandRunner::callback(program, args, f)` queues a closure that answers that argv on every call.
- `ScriptedCommandRunner::on_call(f)` installs an observer that runs on every call, scripted or not.
- Neither closure runs while a runner lock is held, and a test shows one cancelling a `CancelToken` mid-run.

## Crates adapted

- **hypsicare-net:**
  - Guided and throughput now return `ProblemsDetected` instead of `VerifiedErrors`.
  - They no longer emit mismatches, no longer set `time_to_first_error`, and report progress `errors` as 0.
  - Guided puts `report.findings` into `res.findings` and drops the `net.guided.report=` note. It adds a note "first outage began N ms into the test" when there was an outage.
  - Throughput builds a `Finding` with id `net.throughput.<download|upload>` for each problem, plus a compact note.
  - Tests are updated.
- **hypsicare-engines:**
  - `RunCtx::report_lazy` calls `sink.errors_total(n+1)` for every error, including those past the 1000-mismatch cap.
  - `RunnerSink` implements `errors_total`. Its error count is now the larger of mismatches forwarded and the engine's running total, so the two are not double-counted. This replaces the old `fetch_add` in `mismatch`.
  - The global `max_errors` stop is enforced through that count immediately.
  - `aggregate` precedence is: `VerifiedErrors`, then `ProblemsDetected`, then `Failed`, then `Interrupted`.
  - A combined run where only some members were unsupported now reports the real outcome of what ran. It adds a note "N of M member tests could not run…", and a `Finding` with id `engines.combined.members_not_run`, severity Notice, with the reasons in `missing`.
  - Only when no member could run is the combined run `Unsupported`.
  - Member findings are merged into the combined result.
  - New tests cover `errors_total` enforcement, no double-counting, and the partial-unsupported cases.
- **hypsicare-collect:** the runtime-suspended dGPU readings now use `Asleep`, and the test and module docs are updated.
- **hypsicare-health:** drive in standby now returns `Asleep`. The NVMe fallback in `access.rs` and `tests/smart_corpus.rs` are adjusted.
- **No other engine needed switching.** GPU compute, GPU VRAM and the sysmgmt fsync read-back all produce deterministic mismatches, so `VerifiedErrors` is correct there.
- **hypsicare-gpu, hypsicare-sysmgmt, hypsicare-store and hypsicare-inventory:** no source changes.

## Requests for other owners (not touched)

- `docs/ARCHITECTURE.md` section 3 should list `ProblemsDetected`, `TestResult.findings`, `TestSink::errors_total` and `Unavailable::Asleep`. A doc comment in `hypsicare-engines` presets or the UI may also need the new wording.
- `docs/UI_DESIGN.md`: use `Verdict::headline()` for the "Problems detected — N" wording. Views must render `Asleep` as its own data state.
- Whoever builds the GUI or analyze code should handle `ProblemsDetected` explicitly. The existing code only uses wildcard matches.

## Flaky GPU test

I did not see the flaky hypsicare-gpu lib test in either full workspace run. The lib suite passed (58 tests), as did the bench, device_faults, moose_geometry and moose_render integration tests.