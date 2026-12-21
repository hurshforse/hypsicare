Every finding and spec gap is fixed except three that need work in other crates or in packaging. Those three are the missing user-visible polkit name, the dropped-groups limitation and the consumer change requests, covered at the end. fmt and clippy (`-D warnings`) are clean, and `cargo test -p hypsicare-helper` passed twice with 56 tests each time. I did not revert any fix to prove its test fails without it. I only reasoned that the new tests would fail on the old code.

## Findings

1. **smart-selftest ok:true on a refused test: fixed.** `tool_succeeded` now takes the verb. For `smart-selftest`, smartctl status bits 0-2 mean failure, so a status of 4, 6 or 12 gives `ok:false`, exit 1 and `error.code` `tool_failed`, with `data` kept. `smart-read` still treats only bits 0-1 as failure. Test: `selftest_refused_by_the_drive_is_a_failure` covers short, extended and abort with statuses 4, 6 and 12, the success case, and `smart-read` with status 4.
2. **Grandchild holding a pipe gives a false Timeout and keeps running: fixed.**
   - The executor now waits for the tool to exit without reaping it (`waitid` with `WNOWAIT`).
   - It then SIGKILLs the whole process group, so the pgid cannot be recycled, and only then reaps.
   - The two pipe reads share one 2 s deadline. A process that escaped the group (via `setsid`) now gives `Internal("... pipe open")`, not `Timeout`.
   - Tests: `a_finished_tool_leaves_nothing_running_in_its_group` (the bash `sleep & echo hi` case returns in under 1 s with `hi` and the sleep is dead) and `a_process_that_escaped_the_group_is_an_internal_error_not_a_timeout`.
3. **reverify cannot detect a consistent device swap: fixed.** `VerifiedDevice` now carries `devnum`, so `==` compares it. A swap caught by the re-check reports a new `ProbeError::DeviceChanged`, and `DevNumMismatch` is left to the sysfs-versus-node check. Test: `consistent_device_swap_is_detected_by_the_recheck` changes sysfs and the node together between the two checks.
4. **Argv proptest almost never reaches a device plan: fixed.**
   - The tests now use an `AcceptAll` probe, which accepts every syntactically valid name with the right node type, so any parsed device reaches `plan_command`.
   - New property test `device_verbs_reach_a_plan_with_exactly_the_expected_argv` generates device-shaped names for all three device verbs and asserts the exact argv.
   - Also added `typical_device_names_always_reach_a_plan` and a variant that feeds arbitrary text.
5. **umask 077 inherited by root children: fixed.** Hardening now sets `CHILD_UMASK = 0o022`, with a doc comment saying why; the helper itself never creates files. Test: `children_inherit_the_conventional_root_umask_from_hardening` sets 077, runs hardening, and has the real executor run `mkdir`. It asserts mode 0755, where the old code gives 0700.

## Spec gaps

- **Polkit prompt names the action: partly fixed.** All four `<message>` texts now end with `Command: $(command_line)`. A policy test requires that variable in every message. I did not run pkexec, so the prompt itself is untested. The service message no longer claims the GUI window shows the action.
- **Every invocation audited: fixed.**
  - Refusals at every stage (usage, name, class, privilege, device, tool lookup, re-check) now go to the audit sink as `pkexec_uid=N REJECTED code=... verb=... euid=... args=[escaped, capped]`.
  - `--version` and `capabilities` are deliberately not logged. They are read-only and run without root.
  - Tests: `every_refusal_is_audited_with_escaped_arguments` (newline injection, a 300-byte argument, tool missing, class refusal) and the updated `privilege_and_class_enforcement`.
- **Supplementary groups: partly fixed.** `harden_process` now calls `set_thread_groups(&[])` when euid is 0. It runs first in `main`, before other threads exist, so the setting is inherited. It cannot be unit-tested without root, and a failure only prints a warning. The helper stays uid 0, so no bounding-set or capability dropping was done.
- **Exit codes distinct per class: fixed.** `internal` is now 11 and `bad_tool_output` 12; `spawn_failed` stays 10 and `tool_failed` stays 1. Test: `exit_codes_are_distinct_per_failure_class`.
- **exec_real tests skipping silently: fixed.** A missing test tool (env, cat, bash and so on) now panics with a clear message instead of passing.
- **Not usable by consumers yet: protocol documented, consumer side deferred.**
  - The envelope, exit codes, per-class executable names, the `extended` to `-t long` mapping and the exact pkexec invocation are documented in the `lib.rs` crate docs.
  - I added `Class::exe_name()` and `Class::LIBEXEC_DIR`.
  - The `hypsicare-health` side is in the change requests below.
- **vendor_url placeholder: fixed by removing it.** The element is optional in polkit and no real project URL exists in the repo, so I did not invent one. A test checks that `example.invalid` is not in the file.

## Public API

- `args`: `parse_args`, `Invocation`, `Request`, `Verb`, `Class` (`EXE_NAMES`, `from_exe_name`, new `exe_name` and `LIBEXEC_DIR`), `Allowed`, `SelfTestKind`, `ServiceAction`, `USAGE`.
- `names`: `DeviceName` and `UnitName` strict validators.
- `probe`: `DeviceProbe` trait, `HostProbe`, `DevNum`, `NodeStat`, `NodeKind`, `SysScope`, `Purpose`, `VerifiedDevice` (new `devnum`), `verify_device`.
- `plan`: `validate_request`, `ValidatedRequest` (`reverify`), `plan_command`, `CommandPlan`, `OutputKind`, `Tool`, `ToolLocator`, `SystemTools`, `TOOL_DIRS`, `FIXED_ENV`.
- `exec`: `Executor` trait, `ProcessExecutor`, `ChildOutput`.
- `output`: `Envelope`, `ErrorBody`, `conclude`.
- `audit`: `AuditSink`, `SyslogAudit`, `StderrAudit`, `audit_line`, `invoking_uid`.
- `harden`: `harden_process`, new `CHILD_UMASK`.
- `error`: `HelperError`, `ProbeError`, `ArgsError`, `DeviceNameError`, `UnitNameError`, `escape_for_log`.
- crate root: `Runtime`, `Outcome`, `run`, `escape`.

API changes:
- `ProbeError::DeviceChanged` is a new variant.
- `VerifiedDevice.devnum` is a new field.
- `HelperError::exit_code` returns 11 for internal and 12 for bad tool output; internal used to return 10 and bad tool output 1.
- `harden::CHILD_UMASK`, `Class::exe_name` and `Class::LIBEXEC_DIR` are new.
- `run` now also audits refusals.

## Remaining limitations

- Supplementary groups are dropped on a best-effort basis and untested; capabilities are not dropped.
- A tool that detaches itself with `setsid` still escapes the kill. It is reported as `internal` after at most 2 s and keeps running.
- The service verb accepts any validated unit; the `$(command_line)` prompt and the GUI are the only guard.
- The device path is re-verified immediately before the spawn, not passed as an fd, so a tiny window remains in which only root could swap a node.

## Change requests for other crates

- **hypsicare-health** (`smart/access.rs`): the helper must be invoked as `pkexec /usr/libexec/hypsicare/hypsicare-helper-<class> <verb> ...`, not as the bare name `hypsicare-helper`. `parse_helper_output` must read `Envelope.data` and handle `ok:false` with `data` present. It must also use `error.code`, not the raw exit status, for the distinct failure classes.
- **ARCHITECTURE §5:** document the envelope, the exit codes 0-12, the per-class executable names and the `extended` to `-t long` mapping. The `lib.rs` crate docs in `crates/hypsicare-helper/src/lib.rs` are the source text.
- **Packaging:** install the binary at `/usr/libexec/hypsicare/hypsicare-helper`, plus the four per-class hard links named in the policy.
- **Root `Cargo.toml`:** `repository` is still the placeholder `https://example.invalid/hypsicare`.

All changes are in `<repo>/crates/hypsicare-helper/`.