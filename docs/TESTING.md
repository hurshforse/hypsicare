# Testing Hypsicare

This guide explains how the Hypsicare test suite runs, which tests are routine, which tests are opt-in, and what each opt-in test does to your machine. It describes the code as it is now. Where something was not verified, this guide says so.

For the build itself, see [BUILD.md](BUILD.md). For the code layout, see [ARCHITECTURE.md](ARCHITECTURE.md) and [DEVELOPER_GUIDE.md](DEVELOPER_GUIDE.md). For security expectations that tests must protect, see [SECURITY.md](SECURITY.md).

## Principles

- **Headless.** Tests never open a window and never take keyboard focus. GUI tests run offscreen.
- **Routine tests are light.** A normal test run uses at most two worker threads and does not load the CPU, fill RAM or write large files.
- **Heavy tests are opt-in.** Hardware stress, long soaks and block-device tests are `#[ignore]`d. They run only when you set a variable and pass `--ignored`.
- **Missing data is a state, not a zero.** A test that cannot read a sensor expects "unavailable", never `0`.
- **No test sends anything anywhere.** The suite does not contact the network, except loopback sockets that tests open themselves.

## The headless rule

The GUI is built with `egui` and tested with `egui_kittest`. Rendering uses wgpu on a software Vulkan adapter (lavapipe or llvmpipe). The code never selects a hardware GPU for tests or screenshots.

- `hypsicare-app/src/headless.rs` states the rule: the harness is `egui_kittest`, the renderer is wgpu on a software adapter, and if no software adapter exists the error says so instead of falling back.
- `cargo xtask check` removes `DISPLAY` and `WAYLAND_DISPLAY` from every step it runs (`xtask/src/util.rs`, `no_gui`).
- Run the suite with no display variables set if you want the same conditions by hand.

### Software Vulkan packages

The GPU and GUI tests need a software Vulkan driver. The error message in `hypsicare-gpu/src/testutil.rs` names the packages:

The error message in code names `mesa-vulkan-drivers` (Debian and Ubuntu) and `vulkan-lvp` as the packages to install. Other distributions use other names; the package names for each distribution are in [BUILD.md](BUILD.md), and only those listed there were checked.

If the software adapter is missing:

- GPU tests **panic** with a message that names the missing driver.
- Set `HYPSICARE_ALLOW_NO_GPU_TESTS=1` to make those tests skip instead (see [Environment variables](#environment-variables)). A skipped GPU test is not evidence about the GPU code.

### Thread limit for lavapipe

Lavapipe uses one thread per core by default. Routine GPU tests must stay within two workers. The code cannot set this itself, because `hypsicare-gpu` forbids `unsafe` and `set_var` is unsafe. Set it on the command line:

```bash
LP_NUM_THREADS=2 cargo test -p hypsicare-gpu
```

If the variable is missing or larger than 2, `testutil` prints a warning once per test binary.

`.cargo/config.toml` holds only the `xtask` alias. It does not set `LP_NUM_THREADS`, so set the variable yourself; `xtask check` and `xtask evidence` set it for their own test steps.

Tip: a plain `cargo test --workspace` builds every crate with debug information. `CARGO_PROFILE_DEV_DEBUG=0` shortens the build and the disk use of `target/` and does not change what the tests check.

## Environment variables

Every variable below is read by the code shown. Variables marked *test only* are read only by tests.

| Variable | Read in | What it does |
| --- | --- | --- |
| `HYPSICARE_HOME` | `crates/hypsicare-core/src/paths.rs` | Moves all Hypsicare data, config and state under one absolute directory. An empty or relative value is refused. Every binary uses it. `xtask check` points it at a temporary directory for the test step. |
| `HYPSICARE_HW_TESTS=1` | `crates/hypsicare-engines/tests/hardware.rs`, `crates/hypsicare-engines/src/storage/target.rs` | Opens the hardware tests. Without it, each hardware test returns early. |
| `HYPSICARE_HW_DISK_DIR` | `crates/hypsicare-engines/tests/hardware.rs` | Directory for the storage write test's scratch file. The test refuses a memory-backed filesystem and tells you to point this variable at a real disk. |
| `HYPSICARE_SOAK=1` | `crates/hypsicare-recorder/tests/soak.rs`, `crates/hypsicare-e2e/tests/e2e_05_recorder_soak.rs` | Opens the long soak tests. Without it, the test prints a skip message and returns without running anything. |
| `HYPSICARE_ALLOW_FAULT_INJECTION=1` | `crates/hypsicare-core/src/testing.rs`, `crates/hypsicare-engines/src/common.rs`, `crates/hypsicare-gpu/src/vram.rs`, `crates/hypsicare-gpu/src/compute.rs`, `crates/hypsicare-sysmgmt/src/stability/probe.rs` | Opens the fault-injection gate outside the test harness. Injected results always carry the note `FAULT INJECTION ACTIVE`. |
| `HYPSICARE_ALLOW_NO_GPU_TESTS=1` | `crates/hypsicare-gpu/src/testutil.rs`, `crates/hypsicare-gpu/tests/device_faults.rs` | Turns "no software Vulkan adapter" from a panic into a skip. |
| `HYPSICARE_UPDATE_GOLDEN=1` | `crates/hypsicare-inventory/tests/golden.rs` | Rewrites the golden inventory files. Use it only after a deliberate schema change, then review the diff. |
| `HYPSICARE_SHOT_DIR=<dir>` | Several `crates/hypsicare-app/tests/view_*.rs` files | Directory for screenshots. Without it, the screenshot tests do nothing. |
| `HYPSICARE_SETTINGS_SECTION=<name>` | `crates/hypsicare-app/src/views/settings.rs` | Development aid for `--screenshot`. Opens the Settings view on the first section whose title starts with this text (case-insensitive). |
| `HYPSICARE_MCP_TOKEN` | `crates/hypsicare-mcp/src/cli.rs` | Bearer token for the HTTP MCP server. The server stores only a hash. The token is shown once, when you create it. The CLI prints command lines that refer to this variable, never the token itself. |
| `HYPSICARE_STORE_KILL_DIR` | `crates/hypsicare-store/tests/kill.rs` | *Test only.* Directory for the child process that the kill test SIGKILLs. Without it the test is a no-op. |
| `HYPSICARE_TEST_APPENDER_HOME` | `crates/hypsicare-recorder/tests/process.rs` | *Test only.* Home directory for the appender child in the recorder kill test. |
| `LP_NUM_THREADS` | Read by lavapipe, not by Hypsicare. Checked in `crates/hypsicare-gpu/src/testutil.rs` | Lavapipe thread count. Set to `2` for routine GPU tests. |
| `RUST_TEST_THREADS` | Read by cargo's test harness. Set to `2` by `xtask check`. | Test parallelism. |

Packaging and release variables are not test controls. They are documented in [BUILD.md](BUILD.md) and [RELEASE_VERIFICATION.md](RELEASE_VERIFICATION.md):

- `HYPSICARE_CARGO_ARGS`, `HYPSICARE_UNLOCKED`, `HYPSICARE_REMAP_EXTRA` (read by `packaging/build-release.sh`; `HYPSICARE_UNLOCKED` is also set by `xtask dist`)
- `HYPSICARE_PKG_VERSION` (read by `xtask`; builds a version-bumped snapshot without editing `Cargo.toml`)
- `HYPSICARE_UPGRADE_VERSION` (read by `xtask verify-install`)

## Running the tests

### The whole routine suite

The routine suite is the same set `xtask check` runs:

```bash
cargo test --workspace --locked --no-fail-fast
```

For the conditions `xtask check` uses, set the variables yourself:

```bash
HYPSICARE_HOME="$(mktemp -d)" RUST_TEST_THREADS=2 LP_NUM_THREADS=2 \
  cargo test --workspace --locked --no-fail-fast
```

Do not run the suite with `HYPSICARE_HOME` pointing at your real data directory.

### One crate

```bash
cargo test -p hypsicare-store
cargo test -p hypsicare-gpu
```

### One test file or one test

```bash
cargo test -p hypsicare-app --test view_settings
cargo test -p hypsicare-e2e --test e2e_07_mcp_security -- planted_secrets
```

### The release gate: `xtask check`

```bash
cargo xtask check
```

`cargo xtask` is an alias from the tracked `.cargo/config.toml` (`run --quiet -p xtask --`); `cargo xtask check` is the same command. (`packaging/BUILD.txt` and a comment at the top of `xtask/src/main.rs` still say that no alias exists; they are out of date.)

`check` runs these steps in order and never stops at the first failure:

1. `fmt`: `cargo fmt --all --check`
2. `clippy`: `cargo clippy --workspace --all-targets --locked -- -D warnings`
3. `test`: `cargo test --workspace --locked --no-fail-fast` with `HYPSICARE_HOME` set to a temporary directory, `RUST_TEST_THREADS=2`, `LP_NUM_THREADS=2` and `RUST_BACKTRACE=1`. The step times out after one hour.
4. `deny`: `cargo deny --offline check licenses bans`. Skipped with a note if `cargo-deny` is not installed.
5. `packaging files`: checks that the packaging files exist and agree with each other.
6. `release-build`: `cargo build --release --locked`.

Logs go to a directory that `check` prints. A step that failed is marked `FAIL`; a step that ended without failure is marked `ok`. The command exits non-zero if any step fails.

### Other xtask commands related to testing

- `cargo xtask evidence` runs `check`, then records versions, GPU adapters, per-crate test counts and screenshots. Output goes to `target/evidence/evidence.json` and `target/evidence/SUMMARY.md`.
- `cargo xtask shots [--all-themes]` writes one PNG per view using `hypsicare --demo --screenshot`, into `target/evidence/shots`.
- `cargo xtask unit --check` checks that `packaging/hypsicared.service` matches the recorder's unit text. Without `--check` it rewrites the file.
- `cargo xtask deny` runs the license and ban check on its own.
- `cargo xtask gpu-adapters` lists Vulkan adapters as JSON. It needs `--features gpu`.

Other xtask commands (`dist`, `repro`, `verify-install`, `notices`, `sample-report`) are release tools. See [RELEASE_VERIFICATION.md](RELEASE_VERIFICATION.md).

## Fixture trees and command runners

- **Fixture filesystem roots.** Collectors take a root directory. In production it is `/`. In tests it is a fixture tree that holds fake `/proc`, `/sys` and `/dev` files. The collectors are documented in `crates/hypsicare-collect/src/lib.rs`. A path missing from a fixture tree is reported as a missing item, for example "not in fixture tree" in `disk.rs`.
- **Scripted command runners.** Engines and collectors call external tools (for example `smartctl`, `nvme`, `dmidecode`, `nvidia-smi`) through a runner trait. Tests supply a runner that returns canned output. The end-to-end helper tests put fake tool scripts first on `PATH`.
- **Hermetic recorder tests.** The recorder tests use a fixture sysroot so the boot ID is under the test's control.

## Known-answer tests

Known-answer tests run a diagnostic whose correct result is known in advance, then check the verdict.

- Engine tests in `crates/hypsicare-engines` check clean runs and runs with a fault.
- The end-to-end known-answer matrix (`crates/hypsicare-e2e/tests/e2e_03_known_answer_matrix.rs`) covers every engine in both directions. A clean run must end as "completed, no errors detected". A run with an injected fault must detect the fault, with a plausible location and a time to first error. With the fault-injection gate closed, an injection request must be refused.
- The matrix prints `MATRIX |` lines. These are the rows a release report quotes.
- A network case with a lossy proxy must report "problems detected", not verified errors.

## Injected-fault tests

Fault injection makes an engine produce a wrong result on purpose. This tests the detector, not the hardware. Four fault kinds exist (`crates/hypsicare-core/src/testing.rs`): `BitFlip`, `WrongResult`, `ShortRead` and `ShortWrite`.

- The gate is closed by default. It opens inside the test harness, or when `HYPSICARE_ALLOW_FAULT_INJECTION=1` is set.
- Every result produced with injection active carries the note `FAULT INJECTION ACTIVE`.
- Do not enable injection on a machine whose results you want to keep as real evidence.

## End-to-end suite

`crates/hypsicare-e2e` runs the real binaries (`hypsicared`, `hypsicare-mcp`, `hypsicare-helper`) and checks each criterion stated in its test files. Most tests are routine. The test files and their first criterion are:

| File | What it checks |
| --- | --- |
| `e2e_01_core_workflow.rs` | Record, run tests, annotate, kill, reboot, then the previous-run view says where the recording stopped and does not claim a crash. |
| `e2e_02_forced_termination.rs` | 25 seeded SIGKILLs with torn tails always recover. A full or nearly full disk degrades visibly and recovers. |
| `e2e_03_known_answer_matrix.rs` | Known-answer runs for every engine, in both directions, with the fault gate closed and open. |
| `e2e_04_concurrency_failure.rs` | Combined load does not starve the recorder. A stopped test releases memory and temp files. A panicking test fails alone. A full disk is refused. A vanished sensor shows as unavailable. |
| `e2e_05_recorder_soak.rs` | Disk use stays within caps and memory does not grow. A 45-second run is routine. A 10-minute run is `#[ignore]` and needs `HYPSICARE_SOAK=1`. |
| `e2e_06_consistency.rs` | The GUI analysis layer, the MCP server and the Markdown export agree on the same scope. |
| `e2e_07_mcp_security.rs` | Without a grant nothing is shared. A grant is limited to its scope and ends when revoked or expired. Planted secrets never appear in responses or the audit log. HTTP requires the token and refuses foreign origins and hosts. |
| `e2e_08_helper_boundary.rs` | The privileged helper refuses every privileged verb without root and rejects hostile arguments before running anything. |
| `e2e_09_previous_boot.rs` | Previous-boot logs align by boot ID. A missing journal boot is reported as missing. A torn tail is described as possibly missing the newest data. |
| `e2e_10_crash_truth.rs` | A stopped recording is not called a crash unless the journal or a kernel log shows one. A stall followed by a clean shutdown is not "verified". MCP, the GUI analysis and the Markdown export agree on the wording and on the default incident anchor. |

Run one file:

```bash
cargo test -p hypsicare-e2e --test e2e_09_previous_boot
```

Run the opt-in ten-minute soak:

```bash
HYPSICARE_SOAK=1 cargo test -p hypsicare-e2e --test e2e_05_recorder_soak -- --ignored
```

Limitation: the tests use a journal supplied by the test (a static journal or the store's recorded events), not the real system journal of a previous boot, which a test cannot produce. What the real-journal reader does on a real machine is covered only by the host smoke run in `docs/evidence/host/`. See item 12 of [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md).

## Hardware tests (opt-in)

Hardware tests put real load on the machine. They are `#[ignore]`d and need `HYPSICARE_HW_TESTS=1`. They are never part of the routine run. Run them only when you mean to, on a machine where a short full-load test is acceptable.

Defined in `crates/hypsicare-engines/tests/hardware.rs`:

| Test | What it does to the machine |
| --- | --- |
| `hw_cpu_stress_all_cores_30s` | Loads every CPU thread for 30 seconds. |
| `hw_cpu_stress_per_core_cycle` | Cycles load across each core in turn. |
| `hw_cpu_benchmark_default_checksum` | Runs the full CPU benchmark on all cores. |
| `hw_ram_1gib_full_suite` | Allocates 1 GiB and runs the RAM suite. |
| `hw_storage_write_512mib_in_temp_dir` | Writes 512 MiB to a scratch file in `HYPSICARE_HW_DISK_DIR`, or in a temporary directory under the crate. Refuses a memory-backed filesystem. |

Also gated by `HYPSICARE_HW_TESTS=1`: `real_block_device_without_privilege_is_reported_not_escalated` in `crates/hypsicare-engines/src/storage/target.rs`. It tries to open (read-only) up to the first three devices in `/sys/block` and checks that a refusal is reported as "permission denied" and not worked around. It does not need root and does not write.

Run them deliberately, one at a time:

```bash
HYPSICARE_HW_TESTS=1 HYPSICARE_HW_DISK_DIR=/path/on/a/real/disk \
  cargo test -p hypsicare-engines --test hardware -- --ignored --test-threads=1
```

Real GPU load is not in this file. The bounded real-GPU smoke is the `hardware_smoke` example of `hypsicare-gpu` (Hypsi Bench 720p preset, at most 300 frames offscreen, a 64 MiB VRAM test and a short compute test, clamped so it cannot become a stress run):

```bash
cargo run --release -p hypsicare-gpu --example hardware_smoke -- --frames 300
```

It was run once on the development machine's NVIDIA GPU; the output is `docs/evidence/host/gpu-smoke.json` and is marked non-comparable. It is not part of the routine suite.

### The ignored tests

`docs/evidence/SUMMARY.md` lists the 15 ignored tests of the last evidence run and the reason for each: the screenshot writers (`shots` in three test binaries and `writes_selection_screenshots`), one illustrative doc example, two child-process entry points that their parent test starts, the two soaks, and the six hardware tests above. None failed; the hardware tests and the soaks were deliberately not run on that machine.

## Soak tests

- `crates/hypsicare-recorder/tests/soak.rs` runs three minutes of recording and checks that disk use stays within bounds. It is `#[ignore]`d and needs `HYPSICARE_SOAK=1`.
- `e2e_05_recorder_soak.rs` runs a 45-second soak routinely and a 10-minute soak only with `HYPSICARE_SOAK=1`.

The soak tests cap their store at small sizes so segments rotate often. Run them on a machine with free disk space.

## Screenshots of the views

Two paths exist:

- **Demo screenshots.** `hypsicare --demo --screenshot <view> <out.png> <WxH>` renders one view offscreen with demo data. `cargo xtask shots` runs this for every view. Add `--all-themes` to render each theme too. The app accepts `--theme` and `--view` as well. Run `hypsicare --help` or read `crates/hypsicare-app/src/cli.rs` for the exact accepted values.
- **Test screenshots.** Set `HYPSICARE_SHOT_DIR=<dir>` and run one view test with `--ignored` where the test says so:

```bash
HYPSICARE_SHOT_DIR=/tmp/shots cargo test -p hypsicare-app --test view_timeline -- --ignored
```

Use a directory you own. Screenshots are rendered on the software adapter and do not wake a hardware GPU.

## What the GUI test coverage does not show

- Only some views have test files. Check `crates/hypsicare-app/tests/` for the current list.
- No automated test opens a window. Windowed runs were made by hand-driven scripts on private KWin (Wayland) virtual desktops on one NVIDIA machine; other compositors, X11 and real monitors were not tested.
- Real-hardware behaviour of Hypsi Bench was checked by the bounded smoke run above (720p preset, 300 frames, offscreen, not comparable; it drew the earlier moose scene) and later, outside the test suite, on an RTX 3080 Ti: frame timings of all four presets and full-length offscreen runs of 1080p, 1440p and 4K. On an AMD Radeon integrated GPU, frame timings at 1080p and 1440p for revisions 3 and 4, and one 8K still; an 8K profiling run there ended in a GPU reset. Runs on lavapipe are marked `"comparable": false`. See [MOOSE_BENCH_CONCEPT.md](MOOSE_BENCH_CONCEPT.md) for the bench's intent.
- The live network view was not run against a real network in the review. See `docs/evidence/reviews/wave2b/views-network.md`.
- The polkit prompt of the privileged helper was never exercised; the helper's behaviour is tested as root-less refusals and with fake tools.
- The MCP server is tested with scripted clients over stdio and HTTP. No live AI client was connected (see [MCP_SETUP.md](MCP_SETUP.md)).

## Writing a new test

- Keep routine tests under two threads and without a display.
- Put any heavy test behind `#[ignore]` and an environment variable, and name the variable in the attribute.
- Use fixture roots instead of the real `/proc` and `/sys`.
- For a test that needs a fault, use the injection gate. Do not add a second way to inject faults.
- Missing data must be asserted as a state, not as zero.
- A finished test asserts "No errors detected" for a clean run. Do not write "pass" or "healthy" in a result, a message or a document.
- A test that checks redaction plants a secret and checks every byte of the output (see `planted_secrets_never_appear_in_any_response_byte_or_in_the_audit_log` in `e2e_07_mcp_security.rs`).
- A test that stops a recording must not claim that Linux crashed.

## Related documents

- [BUILD.md](BUILD.md): building and the release build
- [DEVELOPER_GUIDE.md](DEVELOPER_GUIDE.md): code layout and conventions
- [ARCHITECTURE.md](ARCHITECTURE.md): crates and data flow
- [SECURITY.md](SECURITY.md): what the tests guard
- [SHADERS.md](SHADERS.md): shader checks
- [RELEASE_VERIFICATION.md](RELEASE_VERIFICATION.md): release checks and reproducible builds
