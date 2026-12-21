hypsicare-helper: implemented, with the gaps listed under "Not or only partly implemented". `cargo fmt -p hypsicare-helper --check` is clean. `cargo clippy -p hypsicare-helper --all-targets -- -D warnings` is clean. `cargo test -p hypsicare-helper` was green twice. I ran it with DISPLAY and WAYLAND_DISPLAY unset and HYPSICARE_HOME set to a tempdir. Nothing was committed. I edited only crates/hypsicare-helper/, but cargo may have added roxmltree to the root Cargo.lock (I didn't check).

## Public API (lib `hypsicare_helper`, bin `hypsicare-helper`)
- `args`
  - `parse_args(argv after the program name) -> Result<Invocation, ArgsError>`. `Invocation` is `Version | Capabilities | Run(Request)`.
  - `Request` is `SmartRead{dev} | SmartSelftest{dev,kind} | NvmeLog{dev} | DmiRead | Service{action,unit}`. It has `.verb()` and `.device()`.
  - Also `Verb` (with `ALL`, `as_str`, `class`), `SelfTestKind`, `ServiceAction`, `USAGE`, `MAX_ARGS` (3) and `MAX_ARG_LEN` (256).
  - `Class` is `DriveRead | DriveSelftest | Dmi | Service`. `Class::EXE_NAMES` lists the per-class installed names, and `Class::from_exe_name(name) -> Allowed` where `Allowed` is `All | Only(Class) | Nothing`.
- `names`: `DeviceName::parse` and `UnitName::parse` produce the only types that can reach argv.
  - `DeviceName` accepts `[a-z][a-z0-9]*`, at most 31 bytes. It rejects loop, ram, zram, nbd, md and dm. It requires `nvme<N>` or `nvme<N>n<M>` for names starting with `nvme`. It has `class()` returning `DeviceClass` and `dev_path()`.
  - `UnitName` accepts `[A-Za-z0-9_.@:-]`, at most 255 bytes. It must start alphanumeric, must not contain `..`, and must end in one of `.service`, `.socket`, `.timer`, `.target`, `.mount`, `.automount`, `.path` or `.swap`. It has `kind()` returning `UnitKind`.
- `probe`
  - `DeviceProbe` is the injectable trait with `sysfs_devnum` and `stat_node`. `HostProbe::system()` and `HostProbe::with_roots(sys, dev)` are the real implementations.
  - `HostProbe` opens `/dev/<name>` with `O_PATH|O_NOFOLLOW` and runs `fstat` on it.
  - `verify_device(probe, &DeviceName, Purpose::{Smart, NvmeLog}) -> VerifiedDevice` checks:
    - the name exists in `/sys/block` (or `/sys/class/nvme` for controllers);
    - the node is a block device (a char device for an NVMe controller) and not a symlink;
    - the node's rdev equals the sysfs `dev` number.
- `plan`
  - `validate_request(Request, &dyn DeviceProbe) -> ValidatedRequest`, with `.reverify(probe)`.
  - `plan_command(&ValidatedRequest, &dyn ToolLocator) -> CommandPlan{tool, program, argv, env, timeout, max_output, output}`.
  - `ToolLocator` is implemented by `SystemTools::system()`, which looks only in /usr/sbin, /usr/bin, /sbin and /bin. A tool must be a root-owned executable that is not group- or world-writable. `PATH` is never read.
  - `FIXED_ENV` is `LC_ALL=C` plus a fixed `PATH`.
- `exec`: `Executor` trait and `ProcessExecutor` (the real one).
  - It runs with `env_clear`, stdin on null, cwd `/` and its own process group. It enforces a timeout and an output cap and kills the whole group when either is exceeded.
  - It returns `ChildOutput`.
- `output`: `Envelope{ok, verb, data?, error?{code,message,usage?}, tool, exit_status, helper_version}`.
  - It derives Serialize and Deserialize, so consumers can decode it directly.
  - `conclude(verb, plan, child)` turns a finished child into an envelope plus an exit code.
- `audit`: `AuditSink`, `SyslogAudit` (/dev/log datagram, authpriv, falls back to stderr), `StderrAudit`, `invoking_uid(PKEXEC_UID)` and `audit_line`.
- `harden::harden_process()` replaces stdin with /dev/null, sets umask 077, sets RLIMIT_CORE to 0 and sets no_new_privs.
- `error`: `ArgsError`, `DeviceNameError`, `UnitNameError`, `ProbeError`, `HelperError` and `escape_for_log`. `HelperError` has `.code()` and `.exit_code()`.
- Top level: `Runtime{euid, allowed, invoking_uid, probe, tools, exec, audit}` and `run(&Runtime, args) -> Outcome{json, exit_code, diagnostic}`. Every external effect in `run` is injectable.
- Data file: `data/org.hypsicare.helper.policy`.

## Behaviour (contract for callers)
- stdout is exactly one JSON line. Diagnostics go to stderr.
- Exit codes:

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | tool failed or printed bad output |
| 2 | usage |
| 3 | invalid device or unit name |
| 4 | not root ("must be run as root via pkexec") |
| 5 | device rejected |
| 6 | tool missing |
| 7 | timeout |
| 8 | output too large |
| 9 | verb not allowed for this installation |
| 10 | internal or spawn failure |

- Verbs and what they run:
  - `smart-read <dev>` runs `smartctl --json -a -n standby /dev/<dev>`. `data` is the smartctl JSON.
  - `smart-selftest <dev> short|extended|abort` runs `smartctl --json -t short`, `-t long` or `-X`. `data` is JSON.
  - `nvme-log <dev>` runs `nvme smart-log /dev/<dev> -o json`. `data` is JSON.
  - `dmi-read` runs `dmidecode -t memory`. `data` is the stdout string.
  - `service <action> <unit>` runs `systemctl --no-ask-password --no-pager <action> -- <unit>`. `data` is `{stdout, stderr}`.
- On `ok:false`, `data` is kept when smartctl printed valid JSON anyway, for example a standby message with exit status 2.
- For smartctl, `ok` means exit bits 0 and 1 are clear. The higher bits describe the drive and are reported in `exit_status`, not treated as helper failure.
- `smart-read` and `smart-selftest` take block devices only. An NVMe controller name is rejected for them with `ControllerNotAllowed`.
- `nvme-log` takes only `nvmeN` or `nvmeNnM`.
- `capabilities` returns `{version, root, installation, tool_dirs, tools, verbs{<verb>:{usable, tool, tool_found, permitted, reason}}}`. It works without root.
- Order of checks: parse, class restriction, root check, device verification, plan, audit, device re-check right before spawn, exec.
- Class restriction comes from the basename of `/proc/self/exe`, not argv[0].
  - Plain `hypsicare-helper` allows all verbs.
  - `hypsicare-helper-{drive-read,drive-selftest,dmi-read,service}` allow only that class.
  - Any other name allows no privileged verb.

## Tests
44 tests across 9 binaries, all passing.

| Binary | Tests |
|---|---|
| cli (real binary, unprivileged) | 6 |
| exec_real (real child processes) | 6 |
| fixture_probe | 5 |
| policy | 1 |
| props (proptest, 2000 cases each) | 4 |
| source_guard | 3 |
| validation | 19 |

The lib and bin unit-test targets contain 0 tests.
- **Hostile input:** tables cover path traversal, `../`, absolute paths, spaces, newlines, NUL, Cyrillic and fullwidth lookalikes, RTL override, leading dashes, `-o`, `--now`, `a/b.service`, `foo.service;reboot`, over-length input, empty input, virtual devices and malformed nvme names. Every case is asserted against a specific error variant.
- **Device cases:** symlinked and regular-file `/dev` entries (fixture trees), a swapped device number, partitions, devices not in `/sys/block`, and a controller name given to a block-only verb.
- **Argv and environment:** exact argv is asserted for every verb, and the child environment is asserted to be exactly `LC_ALL=C` plus the fixed `PATH`.
- **Real child behaviour:** `/usr/bin/env` shows the child sees only the fixed environment; `echo` shows metacharacters are not interpreted; `sleep` shows timeout kills; `yes` shows the output cap kills.
- **Re-check before exec:** a probe whose node flips on the second check proves `exec` is never called.
- **Source guard:** no shell strings, no `-c`, no `PATH` reads, no file writes, no stdin reads, no `unsafe`, no `.unwrap()` in library code, and exactly one `Command::new`, which takes the plan's program.
- **Policy:** well-formed XML, four unique exec paths, `auth_admin` in all three defaults, and `allow_gui` absent.
- **CLI as non-root:** privileged verbs return exit 4 with the "must be run as root via pkexec" JSON error; `--version` and `capabilities` work. The privileged-verb test is skipped if the tests run as root.

## Not or only partly implemented
- **Device is passed by path, not by fd.** smartctl and nvme-cli pick the device type from the path, so `/proc/self/fd/N` would break autodetection. The full device verification is repeated immediately before the spawn instead. A root-owned `/dev` leaves only a tiny window.
- **Class restriction needs packaging.** It only works if packaging installs hard links or copies under `/usr/libexec/hypsicare/hypsicare-helper-<class>`. The plain binary falls under the generic `org.freedesktop.policykit.exec` prompt, which is also auth_admin. I could not test pkexec or polkit here, and the policy is validated only as XML.
- **Supplementary groups are not dropped.** The helper must stay root, and pkexec has already reset credentials.
- **Only accepted requests are audited.** Rejected attempts get a diagnostic on stderr only, so `escape_for_log` has no caller in the binary.
- **Syslog is a bare datagram to /dev/log.** It has no timestamp, which the journal adds. If the socket is missing it goes to stderr.
- **No unit deny-list.** Any validated unit name is accepted, as instructed. Backslash-escaped unit names (`\x2d`) are rejected, so escaped mount units cannot be controlled. The GUI must show the exact action and unit before invoking pkexec.
- **Tool lookup is limited to the four standard directories.** Tools elsewhere (for example NixOS paths) report "tool not found".
- **`smart-read` uses `-n standby`.** A sleeping drive is reported (smartctl exit status 2 with a standby message) rather than woken.
- **Not run with real devices or tools.** Nothing ran as root. The real smartctl, nvme, dmidecode and systemctl were never executed, so their output shapes are untested.
- **hypsicare-core is not a dependency**, because nothing in it is needed.

## Change requests for other crates
- **hypsicare-health (`smart/access.rs`):** `parse_helper_output` currently expects raw smartctl or nvme JSON. It must decode `hypsicare_helper::output::Envelope`, or plain `serde_json`, and read `data`. It must still read `data` when `ok:false` — a standby message with exit status 2 should map to `Unavailable::Asleep`. Use `error.code == "not_privileged"` and `"tool_missing"` to choose the `Unavailable` reason.
- **hypsicare-health (`HelperInvocation`), the app and packaging:** to get the per-class polkit prompts, invoke `pkexec /usr/libexec/hypsicare/hypsicare-helper-<class>` with absolute paths instead of the bare `hypsicare-helper`. Packaging must install the policy file and the four hard links.
- **hypsicare-inventory:** `dmidecode_command` pointed at the helper would yield JSON. Callers should use `dmi-read`, take `data` (a string) and pass it through `dmidecode_output`.
- **docs/ARCHITECTURE.md §5:** document the envelope, the exit codes, the per-class exe names and the `smart-selftest extended` to `smartctl -t long` mapping. I did not touch the docs.

## Dependencies
- `serde` (MIT or Apache-2.0)
- `serde_json` (MIT or Apache-2.0)
- `rustix` 1.1.6 with features fs, process, thread and stdio (Apache-2.0 WITH LLVM-exception, Apache-2.0 or MIT). It uses raw syscalls, with no libc and no unsafe in this crate. `#![forbid(unsafe_code)]` is set.
- Dev-only: `tempfile`, `proptest`, and `roxmltree` 0.21.2 (MIT or Apache-2.0), used only for the XML check.
- The stub's `hypsicare-core` and `thiserror` dependencies were removed.

## Files
- <repo>/crates/hypsicare-helper/Cargo.toml
- <repo>/crates/hypsicare-helper/src/ (lib, main, args, names, probe, plan, exec, output, audit, harden, error)
- <repo>/crates/hypsicare-helper/data/org.hypsicare.helper.policy
- <repo>/crates/hypsicare-helper/tests/