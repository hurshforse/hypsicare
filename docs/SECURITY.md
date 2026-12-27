# Security and privacy

This document describes what Hypsicare protects, against whom, and how. It states the limits too. It is written from the code in `crates/`. Where a limit is known, it is listed in [Known limitations and residual risks](#known-limitations-and-residual-risks).

Related documents: [README.md](../README.md), [USER_GUIDE.md](USER_GUIDE.md), [MCP_SETUP.md](MCP_SETUP.md), [ARCHITECTURE.md](ARCHITECTURE.md), [DEVELOPER_GUIDE.md](DEVELOPER_GUIDE.md), [TESTING.md](TESTING.md), [RELEASE_VERIFICATION.md](RELEASE_VERIFICATION.md), [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md).

## Short version

- Normal use does not need root. The GUI, the recorder and the MCP server run as your user.
- Root code exists in one place only: `hypsicare-helper`, started through `pkexec`. It accepts a fixed set of verbs, validates every argument, and runs a fixed set of tools.
- Nothing is sent anywhere unless you turn on sharing. Sharing only lets an AI client on this computer read what you chose. Network tests contact only hosts you name or your own gateway and resolvers.
- AI access is read-only, opt-in, revocable at any time, and every call is written to an audit log.
- Exports are redacted before they are written. Redaction can be turned off, and the export then says so.
- Redaction is best effort, not a guarantee. It removes identifiers it knows and identifiers that match known patterns.
  Review the preview before you share an export or create an AI grant, and check the grant's redaction setting (see [Redaction](#redaction-the-model-and-its-limits)).
- Log text, test output and notes from the diagnosed machine are untrusted data. They are never instructions.

## Threat model

Hypsicare reads logs, kernel data and hardware state from the machine it runs on. It hands some of that to people and tools. The main threats are:

| Threat | Where it comes from | Main defences |
|---|---|---|
| Hostile log content | Anyone who can write to the journal, kernel log, files or a crash dump can put text in them. That text can try to look like commands or instructions. | Text is treated as data. It is neutralised, redacted and fenced in exports. In MCP results it is wrapped as `{"untrusted_content": true, "text": ...}`; device strings in inventory snapshots (product, manufacturer, model) are treated the same way. No shell is ever built from it. |
| A curious or compromised AI client | An assistant connected through MCP can ask questions. It may also be manipulated by content in the data it reads. | Read-only tools only. Access needs an active grant the user made. Grants are re-read before and after every call. Output is capped. Recognised secrets are always replaced; other identifying details only if the grant hides them, which is not the default. Every call is audited (the number of rows, bytes and redactions, not the content). |
| Other local users | Other accounts on the same machine. | Data and config directories are mode 0700 and files are 0600. The recorder socket accepts only its owner's uid. The export destination must belong to you and must not be writable by others. |
| Same-user processes | Any program you run can act as you. | Not defended. Files are protected from other users only. See [residual risks](#known-limitations-and-residual-risks). |
| Remote network access | A machine on your network, or the internet, reaching the MCP HTTP server. | The HTTP server is off by default and binds to `127.0.0.1`. Every request needs a bearer token. Host and Origin headers are checked. |
| The privileged helper as root code | `hypsicare-helper` runs as root through `pkexec`. Any bug in it is a root bug. | Small code base, fixed verbs, strict argument grammar, allow-listed tools, no shell, cleared environment, polkit authentication on every call, syslog audit. |

Out of scope: a malicious kernel, firmware or hardware. Hypsicare reports what the kernel and sensors say. It cannot check that they are honest.

## Trust boundaries and what runs with what privilege

| Component | Binary | Runs as | Can reach |
|---|---|---|---|
| GUI | `hypsicare` | your user | Local store, config, `sharing.json`, recorder socket. Starts `pkexec` for the helper verbs listed below. |
| Recorder | `hypsicared` | your user | Kernel and `/proc`/`/sys` readings, its own session store, its control socket. |
| MCP server | `hypsicare-mcp` | the user who starts it (the AI client for `stdio`; you, from a terminal, for `serve-http`) | Read-only on the store (recordings and saved test results) and `sharing.json`. Writes the audit log. Never links the test engines, service control or the helper. |
| Helper | `hypsicare-helper` | root, only for one invocation | Fixed tools listed below. |

The MCP crate's manifest does not depend on the engine, GPU, sysmgmt, helper, recorder, collect, health, net, inventory or app crates (it depends on core, store and analyze; the report crate is a dev-dependency of its consistency test only). A structural test (`crates/hypsicare-mcp/tests/structural.rs`) checks this and checks that the MCP sources never name command runners, `std::process` or `Command::new`.

## The privileged helper (`hypsicare-helper`)

### What it is

The helper is the only code in Hypsicare that runs as root. Normal use never starts it. It is started only for the actions below, and each action asks for administrator authentication through polkit.

Packaging installs one binary at `/usr/libexec/hypsicare/hypsicare-helper` and one hard link (a copy in the deb) per polkit class. The prefix is always `/usr`, because polkit selects the action from the exact path:

| Installed name | Polkit action | Verbs allowed |
|---|---|---|
| `hypsicare-helper-drive-read` | `org.hypsicare.helper.drive-read` | `smart-read`, `nvme-log` |
| `hypsicare-helper-drive-selftest` | `org.hypsicare.helper.drive-selftest` | `smart-selftest` |
| `hypsicare-helper-dmi-read` | `org.hypsicare.helper.dmi-read` | `dmi-read` |

The policy file is `crates/hypsicare-helper/data/org.hypsicare.helper.policy`, installed as `/usr/share/polkit-1/actions/org.hypsicare.helper.policy`. Every action requires `auth_admin` for "any", "inactive" and "active" sessions. The helper decides what it may do from its own file name (`/proc/self/exe`, which the caller cannot change through `argv[0]`). A plain `hypsicare-helper` name allows every verb. An unknown name allows nothing. Each polkit action therefore authorises only its own class.

The authentication message shows the exact command with `$(command_line)`, so the prompt names the verb and arguments that will run as root.

Invoke it with the per-class path, for example:

```bash
pkexec /usr/libexec/hypsicare/hypsicare-helper-drive-read smart-read sda
```

`--version` and `capabilities` work without root and without any class restriction. They print information only.

### Verbs

| Command | Tool run (absolute path, fixed argv) | Timeout | Output cap |
|---|---|---|---|
| `smart-read <dev>` | `smartctl --json -a -n standby <device>` | 60 s | 4 MiB |
| `smart-selftest <dev> short` | `smartctl --json -t short <device>` | 30 s | 1 MiB |
| `smart-selftest <dev> extended` | `smartctl --json -t long <device>` | 30 s | 1 MiB |
| `smart-selftest <dev> abort` | `smartctl --json -X <device>` | 30 s | 1 MiB |
| `nvme-log <dev>` | `nvme smart-log <device> -o json` | 30 s | 1 MiB |
| `dmi-read` | `dmidecode -t memory` | 20 s | 4 MiB |

`-n standby` in `smart-read` asks smartctl not to wake a drive that is in standby.

The self-test verbs start or abort a drive self-test. The test keeps the drive busy while it runs. The polkit message says so.

### Argument validation

Validation runs in this order. Every refusal is audited and returns a distinct exit code.

1. **Argument grammar** (`args.rs`). At most 3 arguments after the program name. Each argument at most 256 bytes, no NUL byte, valid UTF-8. The verb must match exactly. The argument count must match the verb. The self-test kind must be `short`, `extended` or `abort`. Nothing is trimmed or normalised.
2. **Device names** (`names.rs`). `[a-z][a-z0-9]*`, at most 31 bytes. Names starting with `loop`, `ram`, `zram`, `nbd`, `md` or `dm` are refused as virtual devices. A name that starts with `nvme` must be a well-formed controller (`nvme<N>`) or namespace (`nvme<N>n<M>`).
3. **Class check.** The verb must belong to the class this executable was installed for.
4. **Root check.** Privileged verbs need effective uid 0.
5. **Device verification** (`probe.rs`). The name must exist in `/sys/block` (or `/sys/class/nvme` for controllers). `/dev/<name>` is opened with `O_PATH | O_NOFOLLOW`, so a symlink is never followed. It must be a block or character node of the expected kind. Its device number must equal the number sysfs reports. `smart-read` and `smart-selftest` refuse NVMe controllers.
6. **Plan.** The tool is looked up only in `/usr/sbin`, `/usr/bin`, `/sbin` and `/bin`. The file must be a regular executable file, not writable by group or others, and owned by root (in production). `PATH` is never read.
7. **Audit line** for the accepted request. It contains only constants and validated tokens.
8. **Re-verification** of the device, immediately before the spawn. Name, path, node kind and device number must all still match. Any change aborts the request.

### Execution

- No shell. The program is an absolute path and the arguments are a fixed argv vector.
- The child environment is cleared. It contains only `LC_ALL=C` and `PATH=/usr/sbin:/usr/bin:/sbin:/bin`.
- stdin is `/dev/null`. The working directory is `/`.
- The child runs in its own process group. After the tool exits, the whole group is killed, so nothing the tool left behind keeps running as root.
- The timeout and the output cap are enforced while the child runs. Either one kills the child.

### Process hardening

Applied first in `main`, best effort, failures reported on stderr:

- stdin replaced with `/dev/null`.
- umask `022`.
- core dumps disabled (`RLIMIT_CORE = 0`).
- `no_new_privs` set.
- when running as root, the supplementary group list is emptied.

The helper keeps uid 0. It has to, to open the device nodes. Capabilities are not dropped. Dropping the supplementary groups is best effort and was not tested.

### Audit

Every invocation except `--version` and `capabilities` is audited. Accepted requests are logged with the invoking uid (`PKEXEC_UID`, sanitised, informational only) and the validated arguments. Refused requests are logged with their error code and an escaped, bounded copy of the raw arguments. Logging goes to `/dev/log` with facility `authpriv` and priority `notice`. If that socket is unavailable, the line goes to stderr.

### Exit codes and output

stdout is one JSON envelope. Exit codes equal `error.code`:

| Code | Meaning |
|---|---|
| 0 | ok |
| 1 | `tool_failed` |
| 2 | `usage` |
| 3 | `invalid_device_name` |
| 4 | `not_privileged` |
| 5 | `device_rejected` |
| 6 | `tool_missing` |
| 7 | `timeout` |
| 8 | `output_too_large` |
| 9 | `verb_not_allowed` |
| 10 | `spawn_failed` |
| 11 | `internal` |
| 12 | `bad_tool_output` |

For `smart-selftest`, smartctl status bits 0 to 2 mean the action did not happen. For `smart-read`, only bits 0 and 1 mean failure.

The helper never writes files and never reads stdin. It does not accept paths from the caller.

## Recorder control socket

- The control socket is `$XDG_RUNTIME_DIR/hypsicare/recorder.sock`. It has mode 0600 inside a 0700 runtime directory.
- Every connection's peer uid (`SO_PEERCRED`) must equal the recorder's own effective uid. Other users are refused.
- Frames are a 4-byte little-endian length followed by JSON. The maximum frame is 1 MiB.
- A frame read that is too slow (5 s) or a connection that stays idle (60 s) is closed.
- At most 16 connections are served at once. Extra connections are told "busy" and closed.
- Malformed input closes that connection only. A panic in a request handler is caught and returned as an internal error.
- The recorder holds an instance lock file (`recorder.lock` in the runtime directory), so a second recorder cannot start.

## MCP server (`hypsicare-mcp`)

### Two transports

| Transport | Start | Authentication | Network |
|---|---|---|---|
| `stdio` (default) | An AI client starts `hypsicare-mcp stdio` as your user. | None needed. It is your process. | None. Messages go over stdin and stdout. |
| Streamable HTTP | You run `hypsicare-mcp serve-http` in a terminal. The GUI never starts it. | Bearer token. | Listens on `127.0.0.1:7421` by default. |

`serve-http` options: `--port N`, `--bind ADDR`, `--allow-host H` (repeatable), `--allow-origin O` (repeatable). If you bind to any address other than loopback, the server prints a warning. There is no TLS. For remote use, put a tunnel or reverse proxy in front, and pass `--allow-host` for the name clients use.

### Grants: what the user has shared

- The grant file is `<config>/sharing.json` (usually `~/.config/hypsicare/sharing.json`).
- **The GUI is the only writer.** The MCP server only reads the file, and it reads it again on every tool call. Revoking or expiry therefore takes effect on the next call.
- A missing file means sharing is off. A corrupt, unreadable, oversized (over 4 MiB), foreign-owned or group- or world-writable file is treated as sharing off. Unknown fields are rejected, so a newer grant that this build cannot fully read is ignored rather than read as something wider.
- Each grant has a scope: the current view (a session, time range, filter and metrics), one whole session, or everything retained.
- Expiry choices in the sharing wizard: 15 minutes, 1 hour, 24 hours, or until you revoke it. A revoked grant never works again.
- Before you confirm, the wizard runs a redaction dry run on a sample of the data you would share, so you can see what will be replaced.
- Each grant records whether identifying details are hidden. The wizard's box for it is unticked by default, which shows them as recorded. Passwords, tokens and keys that Hypsicare recognises stay hidden either way (see [Redaction](#redaction-the-model-and-its-limits)).
- Revocation and expiry are checked before and after a call. A call that used a grant revoked in the meantime returns nothing, but a long read is not interrupted in the middle.
- Several grants are combined as a union, per session. Where several current-view grants cannot be written as one view without showing more than the user approved, the newest view is used and the others are listed as unmerged. That fails closed: the client sees less, never more.
- Data that does not exist and data that is not shared give the same answer, so a client cannot probe for hidden data.

### Tools

Thirteen read-only tools: `get_sharing_scope`, `list_sessions`, `list_boots`, `list_metrics`, `get_metric_series`, `get_inventory`, `search_events`, `list_test_results`, `get_test_result`, `compare_runs`, `get_incident_timeline`, `get_incident_report`, `get_previous_run`.

There is no shell, no file read by path, no service control and no test start. Every tool requires an active grant.

### HTTP defences

Checked in this order. Each refusal returns the status shown.

1. Connection cap of 16 (`503` when full). Socket read and write timeouts of 10 s, and an overall deadline of twice that for the request head. This limits slow clients.
2. Request head at most 16 KiB (`431`). Exactly one `Host` header (`400`/`403`).
3. **Host check.** The `Host` value must match the address the server is reachable under. On loopback that is `127.0.0.1:<port>`, `localhost:<port>` or `[::1]:<port>`, plus any `--allow-host`. Otherwise `403`. This defends against DNS rebinding.
4. **Origin check.** A request with an `Origin` header is refused (`403`) unless that origin was allowed with `--allow-origin`. Browsers always send `Origin`. MCP clients do not. These two checks are not charged to any rate budget.
5. **Bearer token**, compared in constant time (`401`). After 20 failed attempts in a minute, further failures return `429`. Failed attempts have their own budget, so they cannot use up the budget of a legitimate client.
6. **Rate limit**: 50 authenticated requests per second in total (`429`).
7. Only `POST /mcp` (and `DELETE /mcp` to end a session) is served. `GET` returns `405`. Other paths return `404`.
8. The content type is checked (`415`). A body larger than 1 MiB is refused (`413`) before any body byte is read. Chunked bodies are accepted only as a single `chunked` coding, and only within the same limit.

Other HTTP limits: at most 64 live sessions, each dropped after one hour idle. Session ids are 128 random bits. `MCP-Protocol-Version` must be supported and must equal the version negotiated for the session. The server never sends CORS headers. The server never logs the token or echoes it in an error.

### Token

- The token file is `<config>/mcp-http-token` (usually `~/.config/hypsicare/mcp-http-token`).
- The token is 32 bytes from the OS random source, shown as 64 hex characters. **Only its SHA-256 is stored**, as `sha256:<hex>`, in a file with mode 0600.
- `hypsicare-mcp token show` prints the token the first time, and only then. A second `show` fails. `hypsicare-mcp token rotate` creates a new token, and the old one stops working on the next request. The server re-reads the file on every request.
- `serve-http` refuses to start until a token has been issued. It never creates one.
- A token file that is group- or world-readable, owned by someone else, or malformed makes every request fail.

Keep the token in the environment variable `HYPSICARE_MCP_TOKEN`. `hypsicare-mcp print-config` writes client configuration that refers to the variable and never contains the token.

```bash
hypsicare-mcp token show
hypsicare-mcp serve-http --port 7421
hypsicare-mcp print-config generic-http --port 7421
```

### Output limits

- At most 200 rows per list. The `limit` argument is capped to that.
- At most 192 KiB of structured result per call.
- 30 seconds of wall-clock time per call. The call is cancelled after that.
- At most 8 calls in flight per connection. A reused in-flight request id is refused.
- Strings in results are cut to a display length (event messages to 2000 characters at most), and the row says so. A result that is still too large after strings are cut to 120 characters is refused with `TooLarge` and a request to narrow the query.
- Stdio lines are capped at 1 MiB.

### Redaction

See [Redaction: the model and its limits](#redaction-the-model-and-its-limits) for how the redactor works. In the MCP server:

- The setting is per grant, and the grant is the only place it lives. A grant with the field absent or `on` redacts as before. A grant with `off` (the default in the wizard, which then shows identifying details as recorded) replaces only recognised passwords, tokens and keys. The client cannot change it, and it is the same over stdio and HTTP. The rules and the steps to switch are in [MCP_SETUP.md](MCP_SETUP.md#4-redaction).
- Every result passes through one redactor at the output boundary, which lives as long as one MCP session, so a placeholder names the same value for the whole session and no tool can forget to apply it. With redaction on, placeholders look like `<host-1>`, `<mac-2>`; names found late get `<host-late-N>`, so numbers can skip. With it off, secret placeholders look like `<secret-1>`.
- With redaction on, the server builds its own redactor from this machine's names and the patterns every redactor knows. It does **not** read the Settings > Privacy policy (a grant has no field for one; its only per-grant setting is the redaction choice), and it always masks every address except loopback. Names learned from the recorded inventories and recording start records (host names, serials, Wi-Fi names) are added while it runs.
- If several grants are active and any one of them has redaction on, everything is redacted, whichever grant makes the data readable.
- Boot ids are kept usable as handles: they are swapped for per-session tokens and restored, and log text cannot forge such a token. A session whose hostname record cannot be read is **unredactable**, and calls that would return its text are refused.
- Free text that comes from logs, test output or notes (event messages, mismatch details, finding summaries, annotations, source locators) is wrapped as untrusted content.

### Audit log

- File: `<state>/mcp-audit.jsonl` (usually `~/.local/state/hypsicare/mcp-audit.jsonl`), mode 0600.
- One JSON line per tool call, including refusals. Each line records the time, transport, client name and version from `initialize` (sanitised), tool name, argument **names and shapes** (never values), grant ids used, rows and bytes returned, redaction count and outcome.
- Argument values and returned data are never logged.
- The log rotates at 4 MiB, and three rotated files are kept.
- If a line cannot be written, the call is refused. The server does not disclose data it could not record.
- You can read the log from the AI access view in the GUI. The audit trail cannot say what was disclosed, only how many rows, bytes and redactions a call returned.
- There is no retention by age (only the size rotation) and no rate limit on stdio. Requests that the HTTP layer refuses before a tool runs are written as aggregate lines (the first at once, then at most one per interval), not one line each.

## Export

### Redaction comes first

Export and "copy as Markdown" run text through the same redaction pipeline before anything is written.

- The export screen has a checkbox "Redact identifiers (recommended)". Turning it off asks for confirmation ("Export without redaction?"). The preview then lists a warning, and the index file of the export says that redaction is off.
- Identifiers that are replaced are the same categories as for MCP. The machine's own hostname, user name, serials and SSIDs are read from the machine and used as literal values.
- Export and Copy as Markdown apply the policy saved in Settings > Privacy at the moment they run: the IP policy and the extra host, user and Wi-Fi names. The IP policy defaults to `MaskAll`: every address except loopback, unspecified, multicast and broadcast is masked, and private addresses get class-tagged placeholders such as `<ip4-private-1>`. `KeepNonPublic` keeps RFC 1918, CGNAT, ULA and link-local addresses readable. (MCP does not read this policy.)
- Hostnames recorded in the exported sessions' own start records are also removed, and the serials and Wi-Fi names of the recorded inventories are redaction literals.
- Saved test results (the results store) are part of "everything retained" in both exports and MCP.
- The preview is a real dry run. It writes nothing and shows the exact files, sizes, redaction counts by category, missing data and warnings.
- Redaction is applied to staged files before they are written. No unredacted temporary file is created.

### Text is made inert

- Control and ANSI characters are removed from untrusted text. Text is made single-line, truncated, then escaped or placed in a code span whose delimiter is longer than any backtick run in the text.
- Long values are placed in fenced blocks.
- Export files contain no raw HTML.
- Redaction does not depend on how hidden characters (zero-width, bidi, control) or escape sequences are placed inside a value.

### Destination safety

- The destination must be a real directory (not a symlink) that belongs to the current user and is not writable by group or others (`chmod go-w` is the fix if it is refused). A new destination is created with mode 0700.
- The destination must be empty, or hold a previous Hypsicare export, or you must allow a non-empty folder.
- Everything is staged in a private hidden directory (mode 0700) inside the destination. Files are created exclusively with mode 0600, without following symlinks. Directories are mode 0700.
- Nothing in the destination changes until rendering has finished and was not cancelled. A cancelled or failed export leaves nothing behind, and an earlier export is left intact.
- The marker file of a previous export is treated as untrusted. It lists each file with its size and SHA-256. A listed file is deleted only if it is still a regular file with the same size and digest, reached through real directories only (`openat` with `O_NOFOLLOW`). A symlink on the way stops the export before anything changes.
- Paths inside an export are relative and made of plain components.
- The export code has no network code.

### Copy as Markdown

"Copy as Markdown" (incident report, finding, test result) uses the same renderers as the export. When a redactor is supplied, identifiers are replaced. Without one, the text is copied as recorded but still made inert.

## Redaction: the model and its limits

Redaction is **best effort**. It is a safety net that removes identifying values on their way out of the store. It does not
make an export or an AI grant safe to hand to anyone. Review the redaction preview, and the exported files, before you share.

### The model

- **At the output boundary.** The store keeps what the machine reported, including host names, account names, serials and
  addresses. Nothing is removed from recordings. Identifiers are replaced when text leaves the store: in exports, in Copy
  as Markdown, in the AI access preview, and in MCP results (for a grant with redaction on, or for the secrets alone
  when it is off). A consumer redacts first and cuts to a display length afterwards.
- **Known values.** The redactor is built from this machine (host name, accounts, home paths, serials and WWNs, Wi-Fi names)
  and learns more while it runs: names in the recorded inventories, names in recording start records, and account names
  that appear in log patterns it recognises. Exports and copies add the names from Settings > Privacy. The MCP server does not.
- **Patterns.** Credentials and secrets (marker words, URL credentials, basic auth), addresses (IPv4, IPv6, MAC, UUID), e-mail
  addresses, and the account-name forms of many daemons: sudo, polkit, su, login (including shadow-utils `FAILED LOGIN`), PAM
  key forms, sshd, logind, cron, chage, usermod, userdel, groupadd, gpasswd, passwd, newgrp, accounts-daemon, OpenDoas,
  proftpd, dovecot, postfix, cupsd, systemd-homed, auditd, pkexec. A corpus test of 94 real-format authentication lines
  pins them (`crates/hypsicare-core/tests/auth_corpus.rs`).
- **Identifier layer and opaque ids.** Metric ids are never built from identifying names. Filesystems, network interfaces,
  disks and hwmon devices get opaque segments (`fs.m<hash>`, `net.if<hash>`, `disk.d<hash>`, `hwmon.h<hash>`), and the
  label shown to people goes through the redactor. The hash is an unsalted 32-bit FNV-1a and is part of the recording format,
  so someone who already guesses a mount point (`/home/<user>`) can confirm the guess against an id; the id alone reveals
  nothing. Ids written by earlier builds are rewritten on output (the `fs`, `net`, `disk`, `hwmon` and `cpu.hwmon` families,
  also inside finding ids); a legacy id whose leaf is outside these lists, or with more than six dotted segments, is left to
  the text rules and the known values. Sensor labels are hidden when they look like identifiers (hex runs, long digit runs,
  long letter-digit mixes, MAC-like pairs, over 40 characters).
- **Over-redaction is accepted.** With redaction on, the MCP server redacts every dotted four-number string as an address, so some firmware and
  Vulkan versions appear as `<ip4-N>`.

### What is known to get through

The complete list is [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md) (items 20 to 34). In short:

- **Account names in unhandled log forms (mostly Info level).** These forms are caught only after the name was learned from
  another line or from Settings > Privacy (exports only): systemd-logind `Failed to start session scope: user X`,
  `Created slice User Slice of X`, account names inside `sudo` COMMAND arguments (`--user=X`, `sudo -u X`: the arguments are
  free text), and any daemon that prints a bare account name outside the forms above. The person running Hypsicare is always
  known, so their own name is caught; the exposure is another local account that has not been learned. The recorder keeps only
  `notice` and more severe events by default (an event with a diagnostic tag is kept at any level), so with default settings
  most Info lines are not in a recording; the Events view of the window reads the live journal at any level. If you lower the
  recorder's event severity to `info`, these lines can be recorded and then appear in exports or under a grant.
- **Free-form secrets.** A secret in an unseen format with no marker word and no known value (a random token in prose).
- **Volume names.** A volume label under `/run/media/<account>/` or `/media/<account>/` is removed with the path, but a label
  with a space keeps the part after the first space, and a volume at another mount point (`/mnt/data`) keeps its label in
  metric labels and log lines unless the label is a known value.
- **User-named interfaces and renamed devices** that Hypsicare does not know stay visible in labels, finding titles and summaries
  (the ids are opaque, the text is not rewritten). Interface names that embed a MAC (`enx<mac>`, `wlx<mac>`) are redacted.
- **Late host names in MCP** use MCP-side literals, so placeholder numbers can skip. One drive serial keeps one placeholder
  across spellings; two different serials that share their last six-character token would share a placeholder.
- **Long strings.** The analysis keeps up to 32 KiB of any one log message. Beyond that the text is cut before redaction.
- **Sensor labels with a short identifying word** stay, and a hwmon id with a MAC written with colons between underscores is not
  redacted by the id layer.
- **Settings > Privacy names** are not read by the MCP server; names reach MCP through inventories and learning.
- In a debug build the redactor takes about 90 ms on a 16 KiB address-dense field.

## What is stored, and where

| Data | Location (default) | Mode |
|---|---|---|
| Recorded sessions: events, metrics, tests, checkpoints, start records with hostname | `~/.local/share/hypsicare/sessions/` | directories 0700, files 0600 |
| Hardware snapshots; every finished test result (saved with or without a recording) | `~/.local/share/hypsicare/snapshots/`, `~/.local/share/hypsicare/results/` | 0700 / 0600 |
| Configuration, including the `[privacy]` table | `~/.config/hypsicare/config.toml` | 0600 |
| AI sharing grants | `~/.config/hypsicare/sharing.json` | 0600 |
| HTTP token hash | `~/.config/hypsicare/mcp-http-token` | 0600 |
| MCP audit log | `~/.local/state/hypsicare/mcp-audit.jsonl` (rotated) | 0600 |
| Output of a recorder started with `--detach` | `~/.local/state/hypsicare/hypsicared.log` | 0600 |
| Recorder socket and lock | `$XDG_RUNTIME_DIR/hypsicare/` | socket 0600 in 0700 directory |

`HYPSICARE_HOME=<dir>` moves all of these under `<dir>`. The directory must be an absolute path. The app refuses to fall back to your real home directory when the value is malformed.

Hypsicare does not create a directory that another user owns. It refuses to use one.

### Retention and limits (defaults in code)

| Setting | Default |
|---|---|
| Metrics interval | 1 s |
| Checkpoint interval | 5 s |
| Maximum size of one session | 512 MiB |
| Maximum size of all sessions | 4 GiB |
| Keep at least | 1 GiB free on disk |
| Retention | 30 days |

These are the defaults. You can change them in Settings or in the `[recorder]` table of `config.toml`. Some limits apply from the next session only (see limitations).

Power loss can lose the newest data. Data written after the last checkpoint (5 s by default) may not be on disk. Older data is kept.

A recording that stops is not proof that Linux crashed. Check the cause before you conclude anything.

## What is never collected

- **Packet contents.** The network crate never captures packet contents. It reads socket and interface statistics and runs the probes described in the network section.
- Hostnames, user names, serials, addresses and secrets are not removed from the store. They are removed from anything that leaves the store: exports, copied Markdown and AI results. Serials are root-only on many systems, and the inventory records only what the kernel gives it.

## Network behaviour

Nothing is sent to any server by default. The rules, from the code:

- The network crate has no built-in public endpoint. The only hosts it contacts are your default gateway, the DNS resolvers in your configuration, and destinations you type.
- The guided network test uses DNS through the configured resolvers and TCP and TLS to the target you name. It starts only when you start it.
- The throughput test contacts only the download or upload URLs you configure. With no endpoint set, it contacts nothing and says so. Redirects are not followed.
- The network monitor for the recorder is off by default and passive. A separate `net_monitor_probes` setting, also off by default, lets it probe the default gateway and the first DNS resolver (at most one probe per sample).
- Sharing with an AI client is local. The stdio server is started by the client on this computer. The HTTP server exists only while you run it, and it binds to `127.0.0.1` unless you choose otherwise. Hypsicare has no public address, and it does not send data to any service.
- Export writes files only. It has no network code.

## Known limitations and residual risks

The complete, current list is [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md); the reports in `docs/evidence/reviews/` hold the history. Items that a later commit fixed are not listed. Verification gaps that matter for security: the polkit prompt was never exercised, and no live AI client was connected to the MCP server (the server was tested with scripted clients).

### Privileged helper

- Supplementary groups are dropped on a best-effort basis, and that is untested. Capabilities are not dropped.
- A tool that detaches itself with `setsid` escapes the group kill. It is reported as `internal` after at most 2 seconds, and it keeps running.
- The helper has no verb that controls services or units. An earlier `service` verb, with its polkit action and its `hypsicare-helper-service` name, was removed because nothing used it and it would have given root a way to stop or start any unit.
- The device path is re-verified just before the spawn, not handed over as a file descriptor. A small window remains in which only root could swap a device node.
- Packaging must install the binary and the three per-class links exactly as the policy names them. Otherwise the class split does not apply.

### MCP server

- The HTTP transport has no Server-Sent Events stream. `GET` returns `405`, which the specification allows. Clients cannot open a server-initiated stream.
- Several current-view grants are merged exactly only where one view can express the union. Otherwise the newest view is used and the others are listed as unmerged.
- Late hostnames (names found after the connection's redactor was built) are handled by an MCP-side pre-pass. Placeholder numbers may skip. Stability is tested, numbering is not.
- `get_previous_run` reads the store's journal, not the system journal. It sees only what the recorder stored.
- The consistency test compares counts with the export, not the text.
- The server is not TLS. Remote use needs a tunnel you set up.

### Export

- A directory created with a group-writable umask (0775) is refused, and the message names `chmod go-w`.
- A part can exceed `max_part_bytes` by at most one line (about 32 KiB). A line is never cut.
- `index.md` and single-file exports are not split. The index is bounded by the missing-data cut.
- The "non-empty folder" exemption trusts the names a valid marker lists. Nothing unverified is deleted or overwritten, but a forged listed name does not need the exemption.
- Serial redaction inside change paths covers `drives[...]` only. Other list keys do not carry serials today.
- Within one directory, a swap by another user who can write to it is not defended beyond the owner and mode check.

### Settings and privacy

- The names you add in Settings > Privacy and the choice to keep private addresses readable apply to exports and Copy as Markdown, **not** to AI access. `hypsicare-mcp` does not read the policy (the Settings page and the AI access preview say so). The MCP server always masks every address except loopback.
- The recorder writes no GUI log in this version: `app.log` has a reserved path but no code writes it.

### Residual risks

- **Same-user processes.** Any program running as you can read the store, the config and the audit log, and can start `hypsicare-mcp stdio` itself. File modes protect against other users. They do not protect against code you run. Grants limit what the MCP server returns. They are not an operating-system access control.
- **Redaction is best effort.** Identifiers that are not in the known set and do not look like a known category are not removed. Review the preview, and the exports, before you share them.
- **Hostile content can still mislead a reader.** Untrusted text is marked and made inert. A model or a person can still be persuaded by it. Treat diagnostic conclusions as evidence worth investigating, not as a verdict.
- **Redaction off is a user choice.** It is allowed, it is confirmed, and the output says so. Do not share those files. For an AI grant, the choice means the assistant reads identifying details as recorded, and what it reads may be sent to the assistant's provider.
- **No certification.** Hypsicare results are evidence worth investigating. They are not a certification that hardware or software is safe or in good condition. A finished test with no errors says "No errors detected".

## Reporting a vulnerability

Please report security problems privately. Open a private security advisory with the maintainers through the project's repository host. The repository's advisory page is the place to start. Do not include exploit details in a public issue.

<!-- Placeholder: replace with the project's security contact once one is published. Do not use a personal address here. -->

Include:

- The version (`hypsicare --version`, `hypsicare-mcp --version`, `hypsicare-helper --version`).
- The steps to reproduce, and what you expected.
- Whether the problem needs a local user, a grant, or the HTTP token.

The maintainers aim to confirm receipt, to assess severity, and to agree a fix and a disclosure date with you.
