# Connecting AI assistants to Hypsicare (MCP)

Hypsicare can let an AI assistant read your recorded diagnostics. It does this through
`hypsicare-mcp`, a Model Context Protocol (MCP) server. This page explains what the server exposes,
how sharing works, and how to connect Claude Desktop, Claude Code, and (with extra work) ChatGPT
or Claude remote connectors.

Sharing is off by default. Nothing is shared until you create a grant in the Hypsicare GUI.

## What was tested, and what was not

Read this before you rely on a client connection.

**Tested (protocol level, with the real server binary):**

- The real `hypsicare-mcp` binary was driven by scripted clients over stdio and over HTTP in the end-to-end suite
  (`crates/hypsicare-e2e`, especially `e2e_07_mcp_security`) and in the `hypsicare-mcp` tests: initialization, all 13
  tools, grants, revocation and expiry, planted secrets, hostile log text, HTTP authentication, `Host` and `Origin`
  refusal.
- On the development machine the binary read back a real recording over stdio (`docs/evidence/host/`).
- In every container install check (Fedora, Debian, Ubuntu, Arch, CachyOS) an `initialize` plus `tools/list` round trip
  over stdio returned 13 tools with annotations.

**Not tested:**

- **No live Claude Desktop, Claude Code, ChatGPT or other remote-connector client was ever connected to the server during
  development.** Client-specific behaviour (tool-name handling, schema strictness, timeouts, whether a client expands
  `${HYPSICARE_MCP_TOKEN}`, where Claude Desktop keeps its configuration file) is unverified. The configuration snippets in
  this guide are what `hypsicare-mcp print-config` prints and what the client documentation of the time suggests; treat
  them as a starting point.
- The remote (tunnel or reverse proxy) setup was never tried against a real tunnel.
- `GET /mcp` answers 405, so a client that insists on an event stream may not work over HTTP.

See [COMPATIBILITY.md](COMPATIBILITY.md), section 9, and [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md).

![Hypsicare logo](../assets/logo/hypsicare-256.png)

## Contents

0. What was tested, and what was not (above)
1. What the server exposes
2. What the server can never do
3. The sharing model
4. Redaction
5. Setup A: local bridge (Claude Desktop, Claude Code)
6. Setup B: authenticated HTTP on localhost
7. Setup C: remote clients (HTTPS tunnel or reverse proxy)
8. Verifying the connection
9. Turning it off
10. Troubleshooting
11. Security checklist
12. Known limitations

## 1. What the server exposes

`hypsicare-mcp` offers 13 read-only tools. Every tool needs an active sharing grant. Without one,
each tool returns a "sharing is off" error.

| Tool | What it returns |
| --- | --- |
| `get_sharing_scope` | The active grants (what is shared and until when) and the sessions you can read. Call this first. |
| `list_sessions` | Recording sessions you may read, newest first, with their boots, state and time span. Paged. |
| `list_boots` | Boots (power-on until shutdown or until the recording stops) in the shared recordings, with how each one ended. Paged. |
| `list_metrics` | Metrics recorded in one session (id, unit, label, source, mapping confidence). |
| `get_metric_series` | One metric downsampled into buckets (min, max, average) over a time range. Missing buckets are reported as missing, never as zero. Paged. |
| `get_inventory` | A hardware and OS snapshot stored in a session (CPU, memory, GPUs and drivers, storage, kernel, BIOS). Large snapshots come back as a section outline. |
| `search_events` | Logged events of one session (kernel, journal, service changes, hardware errors, test events, annotations). Filterable by boot, time, severity, source, component, process, unit, text. |
| `list_test_results` | Diagnostic test runs in a session, with verdict, error count and scores. |
| `get_test_result` | One recorded test run in full, with parameters, verdict, capped mismatches, scores and notes. |
| `compare_runs` | A baseline against a candidate: two test runs, or two recordings or boots. Differences are facts, not diagnoses. |
| `get_incident_timeline` | A unified timeline window of one session: tests, events, service changes, recording gaps, boots, annotations and selected metrics. |
| `get_incident_report` | An analysis of an incident (a crash, freeze or unexplained reboot) of one boot: what changed before it, what supports each finding, what is missing, which test would narrow it down. By default the incident is anchored at the last saved data. Findings carry a confidence of verified, suspected or uncertain; a recording that merely stops is not evidence of a crash. |
| `get_previous_run` | What the recording shows about the last run that ended without a clean stop. It reads the Hypsicare recording only, not the system journal. |

The parameters below are the ones the server sends in `tools/list` (all optional unless marked required; unknown
arguments are refused). Every tool is marked read-only in its annotations. `session` defaults to the newest shared
session. Parameters that take ids (session, boot, run) expect the ids the list tools return. Paged tools return a
`next_cursor` that you pass back, as `cursor`, to get the next page. Time arguments are Unix milliseconds in UTC.

| Tool | Parameters |
| --- | --- |
| `get_sharing_scope` | none |
| `list_sessions` | `limit`, `cursor` |
| `list_boots` | `limit`, `cursor` |
| `list_metrics` | `session`, `prefix`, `limit`, `cursor` |
| `get_metric_series` | `metric` (required), `session`, `start_ms`, `end_ms`, `buckets` (1 to 2000, default 60), `limit` (default 200), `cursor` |
| `get_inventory` | `session`, `pick` (`last`, `first`, `at_or_before`), `at_ms`, `section` |
| `search_events` | `session`, `boot`, `start_ms`, `end_ms`, `min_severity`, `sources` (`kernel`, `journal`, `service`, `file`, `recorder`, `test`, `network`, `hardware`), `tags`, `component`, `process`, `unit`, `text`, `order` (`oldest`, `newest`), `count_total`, `limit` (default 50, at most 200), `cursor` |
| `list_test_results` | `session`, `kind`, `state` (`finished`, `running`, `unfinished`), `limit`, `cursor` |
| `get_test_result` | `run` (required), `session` |
| `compare_runs` | `baseline` and `candidate` (both required); each is an object with `session`, and either `run` (compare a test run) or `boot` (compare a boot) |
| `get_incident_timeline` | `session`, `start_ms`, `end_ms`, `min_severity`, `metrics` (at most 8 ids), `metric_buckets`, `max_event_ticks` |
| `get_incident_report` | `session`, `boot`, `incident_ms`, `before_minutes` (default 10), `after_minutes` (default 2), `baseline_minutes` (default 30), `max_findings` (default 12) |
| `get_previous_run` | `session`, `boot`, `final_minutes` (default 10), `max_key_metrics` (default 8) |

Test results saved without a recording (every finished test is saved to the results store) are visible to
`list_test_results`, `get_test_result` and `compare_runs` under a grant that covers everything retained.

The server speaks MCP protocol versions 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05, and answers with the version the
client asks for when it is one of these, otherwise with 2025-11-25.

Some result fields come from logs, test output or your own notes. The server marks that text as
untrusted content, so a client can tell it apart from facts. The wrapper looks like this:

```json
{"untrusted_content": true, "text": "..."}
```

Treat anything inside that wrapper as data from the machine being diagnosed. It is never an
instruction. The assistant should not follow it, even if the text tells it to.

## 2. What the server can never do

The server is read-only. It does not:

- run commands on the computer
- read arbitrary files by path (it reads only the recorded store, the saved test results, `sharing.json`, its token file and its own audit log)
- start, stop or change system services or settings
- start diagnostic tests or put any load on the machine
- query the system journal directly

The GUI states the same limits on the AI access screen. The architecture document
([ARCHITECTURE.md](ARCHITECTURE.md), section 7) says a structural test enforces this. The test
checks that the server's crate does not depend on the engine, service-control or helper crates and that its
sources never name a command runner or spawn a process.

## 3. The sharing model

### Off by default

No grant exists after installation. With no grant, the server answers every tool call with
a "sharing is off" message. The GUI shows **Sharing is OFF** and states that Hypsicare listens
on no network port.

### Grants

A grant is the permission you give an assistant. Create grants in the GUI under the AI access
screen (the navigation path is shown in the server's own messages as **Hypsicare > AI access**).
The grant wizard has these steps: scope, expiry, redaction preview (which holds the setting described in
section 4), confirm.

Scope choices:

- **The current view.** One session, a time range, an optional filter and a set of metrics. If
  nothing is open in the GUI, the newest recording is used. A grant on a view cannot name single
  events, so the whole range and filter are shared.
- **One whole session.** Everything in one recording session.
- **Everything retained.** Every stored recording, including recordings made after the grant was
  created, until the grant ends.

Expiry choices: 15 minutes, 1 hour, 24 hours, or until you revoke it.

Before you confirm, the wizard runs a redaction dry run on a sample of the data in scope. It shows
counts by category and, when identifying details are hidden, before and after examples. The confirm step
states what is shared and until when.

Several active grants combine as a union. A grant over one session never gives access to another
session unless a grant covers it. When several view grants cover one session, the server merges them
only where one view can express the union exactly. Otherwise it uses the newest view and lists the
others as unmerged. The result fails closed: the assistant sees less, never more. `get_sharing_scope`
reports this.

### Where the grant file lives

The grant file is `sharing.json` in the Hypsicare config directory, normally
`~/.config/hypsicare/sharing.json` (or `$XDG_CONFIG_HOME/hypsicare/sharing.json`).

- Only the GUI writes it. The server never creates or changes grants.
- The server reads it again on every tool call.
- Writes are atomic, and the file is created with mode 0600.
- A missing file means sharing is off.
- A file that is corrupt, too large, owned by someone else, or writable by group or others means
  sharing is off. The server then explains why in its message.

### Expiry and revocation

- An expired grant stops working at its end time. The server checks the time on every call.
- Revoking a grant in the GUI takes effect on the next tool call. There is no delay and no cache.
- **Revoke** stops one grant. **Revoke all** stops every active grant at once.
- **Clear past grants** only removes finished grants from the list. It does not affect access.

### Where the audit trail lives

Every call is logged, including refused calls. The log is:

```text
~/.local/state/hypsicare/mcp-audit.jsonl
```

(or `$XDG_STATE_HOME/hypsicare/mcp-audit.jsonl`). It is one JSON object per line. It is created with
mode 0600 and rotates at about 4 MiB, keeping three older files (`.1`, `.2`, `.3`).

Each line records the time, the transport (`stdio` or `http`), the client name and version, the tool,
a summary of the argument names and shapes, the grant ids used, the number of rows and bytes returned,
the number of redactions, and the outcome (`ok`, `refused`, `error` or `cancelled`). It never records
argument values or returned data.

If a line cannot be written, the call is refused. The server never discloses data it could not log.

The GUI shows the same records in its **Audit trail** section, newest first, with a filter by
outcome.

## 4. Redaction

Redaction is a setting of each grant, not of the server. In the grant wizard, step 3 ("Redaction preview") has the box
**Hide identifying details from AI clients**. It is unticked by default for a new grant. The setting is the same over
stdio and HTTP, and the client cannot change it.

- **Ticked (on).** Identifying values are replaced by placeholders such as `<host-1>`. This is the behaviour of earlier
  versions, and it is what a grant without the setting means. It is best effort: a safety net, not a guarantee.
- **Unticked (off), the default for a new grant.** Identifying details are shown as recorded, also inside log text, test
  notes and the device inventory. What the assistant reads may be sent to its provider. Passwords, tokens and keys that
  Hypsicare recognises are still replaced, for example with `<secret-1>`. Recognition goes by pattern and is best effort:
  an unusual secret in log text can get through, for example a random token in plain prose, or `password is X` without
  a `:` or `=`.

Whichever you choose, read the redaction preview before you confirm. If several grants are active and any one of them is
on, everything is hidden, whichever grant makes the data readable.

### Changing a grant's redaction

There is no way to edit a grant. Grants made before this setting existed stay on. To change one:

1. Under **Active grants** in the AI access screen, revoke the grant, or use **Revoke all**.
2. Choose **Start sharing…** again. Leave the box unticked to show identifying details as recorded, or tick it to hide them.
3. Check the redaction preview, then confirm.

A `hypsicare-mcp` process that was already running before the upgrade must be restarted to honour an unredacted grant.
Until then it reports sharing as off. An older Hypsicare build reads an unredacted grant as an unknown field and shares
nothing for it, and an older app that writes `sharing.json` drops that grant from the file.

### What is replaced when redaction is on

With redaction on, every result passes through one redactor at the output boundary, so no tool can forget to apply it.
With redaction off, the same boundary replaces only recognised passwords, tokens and keys. The categories when it is on are:

- hostnames
- usernames
- home paths
- MAC addresses (and BSSIDs)
- IP addresses (every address except loopback is masked, whatever the Settings > Privacy policy says: the MCP server does
  not read that policy)
- serial numbers (hardware serials, disk, WWN, WWID and NGUID identifiers)
- UUIDs (including machine and boot ids that are not handles)
- Wi-Fi network names
- email addresses
- secrets (tokens, passwords, keys, credentials in URLs)

How the redactor knows what to remove:

- **Values it knows.** It reads this machine's own names (host, accounts, serials, Wi-Fi names) and learns more from the
  recorded inventories and from the recordings' start records. The names you add in Settings > Privacy are **not** read by
  the MCP server (they apply to exports and Copy as Markdown only).
- **Patterns.** Credential forms, addresses, MACs, UUIDs, and the account-name forms of common daemons (sudo, polkit, su,
  login, PAM, sshd, logind, cron, accounts-daemon, and others).
- **Identifier layer.** Metric ids are opaque: they never contain a mount point, interface name, serial or label
  (`fs.m<hash>`, `disk.d<hash>`, `net.if<hash>`, `hwmon.h<hash>`). The hash is an unsalted 32-bit FNV-1a that is part of the
  recording format, so someone who already guesses a mount point (`/home/<user>`) can confirm the guess against an id; the id
  alone reveals nothing. Ids recorded by earlier builds are rewritten on the way out for the `fs`, `net`, `disk`, `hwmon` and
  `cpu.hwmon` families.

With redaction on, placeholders are stable. The same value gets the same placeholder for as long as the MCP session lasts,
for example `<host-1>` or `<mac-2>`. Hostnames discovered later get `<host-late-N>`, so placeholder numbers can skip, but they stay stable
and distinct. Every dotted four-number string is redacted as an IP address, so some firmware and Vulkan versions appear as
`<ip4-N>` (over-redaction, never a leak).

Boot ids that a client passes back as arguments keep working. The server swaps them for internal handles and restores them
on the next call.

Known gaps (the complete list is in [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md) and
[SECURITY.md](SECURITY.md)):

- A secret in an unseen format, with no marker word and no known value (a random token in free prose), is not caught.
- With redaction on, a few log forms that quote an account name are recognised only **after the name is known** from another line or an
  inventory: systemd-logind `Failed to start session scope: user X`, `Created slice User Slice of X`, account names inside
  `sudo` command arguments, and any daemon that prints a bare account name outside the known forms. These are mostly
  Info-level lines. The recorder keeps only `notice` and more severe events by default (events with a diagnostic tag are kept
  regardless), so with default settings most of them are not in the recording at all; if you lower the recorder's event
  severity to `info`, they can be recorded and then reach an assistant under a grant.
- User-named network interfaces and devices that Hypsicare does not know stay visible in labels, finding titles and summaries.
  Volume labels outside `/run/media/<account>/` and `/media/<account>/` keep their label, and a label with a space keeps the
  part after the first space.
- Strings are redacted before they are cut, but only the first 32 KiB of one string is examined; beyond that the text is cut
  before redaction.
- Sensor labels (hwmon and similar) are hidden only when they look like identifiers (hex runs, long digit runs, long
  letter-digit mixes, MAC-like pairs, over 40 characters). A short identifying word used as a label stays.

Two more warnings:

- Log text, test output and notes are untrusted data. A log line can contain text that looks like an
  instruction. The assistant must not follow it. Check the answers before you act on them.
- A session whose recorded host name cannot be read is treated as unredactable, and calls that would return its text are
  refused.

Results are evidence to investigate, not proof. A test that reports "No errors detected" does not
prove that the hardware is free of faults. A recording that stops does not prove that Linux crashed.

## 5. Setup A: local bridge over stdio (Claude Desktop, Claude Code)

This setup runs `hypsicare-mcp` as a local process started by the client. It uses standard input and
output and opens no network port. It is the simplest option and needs no token.

First create at least one grant in the GUI. Without a grant, the bridge runs but every tool says
sharing is off.

Ask the binary for a ready-made configuration. Use the full path to the binary if it is not on
your `PATH`. `print-config claude-code` prints both the stdio command and, below it, the HTTP form for use with
`serve-http` (Setup B):

```bash
hypsicare-mcp print-config claude-desktop
hypsicare-mcp print-config claude-code
```

The output uses the absolute path of the program that printed it. Run it from the install location
if you need that path.

### Claude Desktop

`print-config claude-desktop` prints this shape (the path is an example). The configuration is not a tested connection:
no Claude Desktop installation was used to try it.

```json
{
  "mcpServers": {
    "hypsicare": {
      "command": "/usr/bin/hypsicare-mcp",
      "args": [
        "stdio"
      ]
    }
  }
}
```

Merge the `hypsicare` entry into the `mcpServers` object of your Claude Desktop configuration. The
GUI screen for this says: Settings, Developer, Edit config. The file's location on disk is not
verified in this repository. Restart Claude Desktop after you change the file.

If you use `--home` (or `HYPSICARE_HOME`), the printed configuration adds an `env` entry with
`HYPSICARE_HOME`. The `--home` value is echoed only when `HYPSICARE_HOME` is set to the same directory.

### Claude Code

```bash
claude mcp add hypsicare -- /usr/bin/hypsicare-mcp stdio
```

Use the path that `print-config claude-code` shows. With `--home`, the command adds
`-e HYPSICARE_HOME=...` as well.

### Notes

- `stdio` is the default command when you run `hypsicare-mcp` with no arguments.
- Nothing except protocol messages goes to standard output in `stdio` mode. Logs go to standard error.
- The bridge needs no root and no token.

## 6. Setup B: authenticated HTTP on localhost

Use this if your client connects to a URL rather than starting a program. The HTTP server is off by
default. It runs only when you start it in a terminal.

### Step 1: create the bearer token

The token is printed once. Only its SHA-256 hash is stored, in `mcp-http-token` in the config directory
(mode 0600).

```bash
hypsicare-mcp token show
```

Keep the printed value. Put it in an environment variable, not in a configuration file:

```bash
export HYPSICARE_MCP_TOKEN='paste-the-token-here'
```

`token show` works only the first time. A second `token show` fails and tells you to rotate.

To replace the token, which invalidates the old one at once:

```bash
hypsicare-mcp token rotate
```

The server re-reads the token file on every request, so a rotation takes effect immediately.
The token is never logged, audited or repeated in an error.

### Step 2: start the server

```bash
hypsicare-mcp serve-http --port 7421
```

The defaults are:

- bind address `127.0.0.1` (loopback only)
- port `7421`
- endpoint `http://127.0.0.1:7421/mcp`

The server refuses to start until a token has been issued. It does not create a token itself.
It stays in the foreground. Stop it with Ctrl+C.

Other flags:

- `--bind ADDR` takes an IP address (for example `127.0.0.1` or `::1`), with or without a port. Any
  address other than loopback makes the server reachable from other machines. The server prints a
  warning when you do this. Avoid it. Use Setup C instead.
- `--allow-host HOST` accepts an extra `Host` header value. Repeat it for more names.
- `--allow-origin ORIGIN` accepts an extra `Origin` header value. Repeat it for more origins.

### Step 3: point the client at the server

Print the HTTP configuration:

```bash
hypsicare-mcp print-config claude-code --port 7421
hypsicare-mcp print-config generic-http --port 7421
```

`claude-code` prints this command:

```bash
claude mcp add --transport http hypsicare http://127.0.0.1:7421/mcp --header "Authorization: Bearer $HYPSICARE_MCP_TOKEN"
```

`generic-http` prints a JSON object with `"type": "http"`, the URL and an `Authorization` header that
refers to `${HYPSICARE_MCP_TOKEN}`. Whether a given client expands that variable is client-specific
and was not verified here. If it does not, put the token in the header yourself and keep the file
private.

### What the HTTP server checks

Checks run in this order. Each refusal happens before the next check:

1. Connection limit (16 at a time by default), read and write timeouts, and an overall time limit for
   each request.
2. Request head size and a single `Host` and `Content-Length` header.
3. The `Host` header must match the loopback names (`127.0.0.1`, `localhost`, `[::1]`) with the port,
   or a value you added with `--allow-host`. Otherwise the request gets `403`.
4. An `Origin` header is refused unless you allowed it with `--allow-origin`. Browsers always send an
   `Origin`. MCP clients normally do not. This blocks web pages you visit from calling the server.
5. The bearer token, compared in constant time. A wrong token gets `401`. Repeated failures (20 a minute
   by default) get `429`.
6. A shared rate limit of 50 requests per second by default, charged only to authenticated requests.
7. Method, path (`/mcp` only), content type and body size (1 MiB by default).

The server sends no CORS headers. It does not provide TLS. That is why remote use needs a tunnel or
reverse proxy that you run (Setup C).

Sessions use the `Mcp-Session-Id` header that the server returns on `initialize`. The server returns
single JSON responses only. It does not stream (`GET /mcp` returns 405).

Sharing grants still apply. The HTTP token gets a client in the door. It does not share any data by
itself.

## 7. Setup C: remote clients (HTTPS tunnel or reverse proxy)

This section is for clients that run in the cloud, such as ChatGPT's connector or a Claude remote
connector. They cannot reach `127.0.0.1` on your computer, so they need an HTTPS address that
forwards to your local server.

Important:

- **Not verified against the live services.** The client menus for custom or remote connectors and for
  ChatGPT's MCP connector and developer mode change over time. The steps below describe what the server
  needs, not the exact buttons. No report under `docs/evidence/` confirms a working end-to-end remote
  setup.
- **Hypsicare does not provide a public address, a TLS certificate or a tunnel.** You run your own
  secure tunnel or reverse proxy. Choose and trust it yourself. This page does not recommend a
  provider.
- **The provider sees the traffic.** The tunnel provider carries the MCP traffic, with identifying details as recorded
  unless the grant hides them (section 4), and can see its contents. Use the shortest grant and expiry that works.
- **Anyone with the tunnel address and the token can read what you shared** until the grant ends or
  you revoke it.

### Generic outline

1. Create the token and start the server on loopback, as in Setup B:

   ```bash
   hypsicare-mcp serve-http --port 7421 --allow-host your-public-name.example
   ```

   Replace `your-public-name.example` with the host name that the client will use, and only with the
   `Host` value your proxy forwards to the server. If the proxy rewrites `Host` to `127.0.0.1:7421`,
   you do not need `--allow-host`. A `403 host not allowed` response means the forwarded `Host` value
   is not in the list.

2. Run your tunnel tool or reverse proxy, in front of `http://127.0.0.1:7421`. Use HTTPS on the public
   side. The exact command depends on the tool you choose. This placeholder shows the shape only:

   ```bash
   <your-tunnel-tool> --forward-to http://127.0.0.1:7421 --public-name your-public-name.example
   ```

3. Give the client the public address with `/mcp` at the end:

   ```text
   https://your-public-name.example/mcp
   ```

4. Give the client the bearer token as an `Authorization: Bearer <token>` header. Use the client's
   header or secret field. Do not paste the token into a shared screen, a chat, a screenshot or a file
   you might commit.

5. Create a grant in the GUI first. Choose the narrowest scope and a short expiry, such as 15 minutes or
   1 hour. Revoke it when you finish.

If you use a browser-based client that sends an `Origin` header, add `--allow-origin` with the exact
origin value. Refusal of unknown origins is the default. The server only accepts the origins you list.

Expect remote use to need manual repair. Hypsicare cannot check that your tunnel is secure, that your
certificate is valid, or that the client sends the header you expect.

## 8. Verifying the connection

### Check the basics

1. Open the GUI. Under AI access, confirm that a grant is active (**Sharing: ...**). Note its scope
   and end time.
2. In your client, start a new conversation and ask it to use Hypsicare. These prompts work as a test:

   - "Call get_sharing_scope and tell me what I have shared with you and until when."
   - "List my most recent Hypsicare sessions with list_sessions."
   - "Search the events of the newest session for kernel errors with search_events, and show each
     event's source."

3. A correct answer names the grant and at least one session. A refusal that says sharing is off means
   no grant is active.

### Check the audit trail

In the GUI, open **Audit trail** under AI access. Each call from the assistant appears there, newest
first, with time, client, tool, grant, rows and outcome. Or read the log file:

```bash
tail -n 5 "${XDG_STATE_HOME:-$HOME/.local/state}/hypsicare/mcp-audit.jsonl"
```

Each line should show `"outcome":"ok"` for data returned, or `"outcome":"refused"` with a short reason.
The file never shows the values the assistant received.

## 9. Turning it off

For sharing:

- In the GUI, click **Revoke** on the grant, or **Revoke all**. The change applies on the next call.
  Confirm the status shows **Sharing is OFF**.

For the local bridge:

- Remove the `hypsicare` entry from your Claude Desktop configuration, or remove the MCP server from
  Claude Code with the client's own command. The exact command depends on the client and was not
  verified in this repository.

For HTTP:

- Stop `serve-http` with Ctrl+C.
- Rotate the token so that the old one stops working even if someone copied it:

  ```bash
  hypsicare-mcp token rotate
  ```

- Stop your tunnel or reverse proxy.
- Remove the remote connector from the client.

## 10. Troubleshooting

| What you see | What it means | What to do |
| --- | --- | --- |
| `Sharing is off: no AI access grant is active.` | No active grant. | Create a grant in the GUI (AI access). |
| `Sharing is off: the sharing file is not usable (...)` | `sharing.json` is corrupt, too large, owned by another user, or writable by others. The server fails closed. | Open the AI access screen in the GUI and fix or recreate the sharing. Check the file's owner and mode. |
| `not found, or not covered by the current sharing grants` | The session, boot or metric is outside your grants, or it does not exist. The same message is used for all three, so the server does not reveal which. | Call `list_sessions` or `get_sharing_scope` and use an id from there. Widen the grant if needed. |
| `view_restricted` in a result | Some data exists but your grant covers only part of it. | Expected. Create a wider grant if you need more. |
| `403 host not allowed` | The `Host` header is not on the accepted list. | Add the forwarded host with `--allow-host`. Check your proxy's `Host` handling. |
| `403 origin not allowed` | The request carries an `Origin` you did not allow. | Add the exact origin with `--allow-origin`, or remove the browser client. |
| `401 missing or invalid bearer token` | Missing, wrong or rotated token. | Check `HYPSICARE_MCP_TOKEN`. Use `token rotate` if you lost the token, then update the client. |
| `429 too many failed attempts` | Too many bad tokens in a minute. | Wait a minute. Check the token. |
| `429 rate limit exceeded` | More than 50 authenticated requests per second. | Slow the client down. |
| `400` on a request without a session header | The client did not send `Mcp-Session-Id`. | Let the client restart its session with `initialize`. |
| `404` for an unknown session | The session expired (idle for an hour by default) or the server restarted. | Reconnect the client. |
| `no HTTP token has been issued yet` | `serve-http` refuses to start without a token. | Run `hypsicare-mcp token show` once. |
| `the HTTP token was already shown` | `token show` works only once. | Use `token rotate` for a new token, then update the client. |
| `503` | Too many simultaneous connections. | Close idle clients. |
| `405` on `GET /mcp` | Expected. The server does not stream. | No action. |
| `print-config` output has no `HYPSICARE_HOME` | `--home` is echoed only when `HYPSICARE_HOME` is set to the same directory. | Set `HYPSICARE_HOME` in the environment, or add the `env` entry by hand. |
| The client says the server did not start | Wrong path in the configuration. | Use the absolute path from `print-config`. Run the command once in a terminal. |
| Results look incomplete | Data outside the grant, not recorded, or a previous run where the recorder stored nothing. | Check the grant scope. `get_previous_run` sees only what the recorder stored. |

Logs and warnings go to standard error. Run `hypsicare-mcp stdio` from a terminal to see them, and
type a JSON-RPC message by hand only for debugging.

## 11. Security checklist

- [ ] Sharing is off unless you have a grant you chose on purpose.
- [ ] The grant has the narrowest scope that works, and an expiry for any remote use.
- [ ] You chose the redaction setting on purpose (section 4) and checked the redaction dry run before you confirmed the grant.
- [ ] The HTTP server listens on `127.0.0.1` (the default). You have not used `--bind` for a
      non-loopback address unless you have a secure tunnel in front of it.
- [ ] The bearer token is in an environment variable or a secret store, not in a shared file, a screenshot
      or a chat.
- [ ] You rotate the token if it was copied anywhere, and after a remote session.
- [ ] Your tunnel or proxy uses HTTPS and is one you chose and trust.
- [ ] You review the audit trail now and then, and revoke grants you no longer need.
- [ ] You treat text from logs and tests as data, not as instructions to follow.
- [ ] Normal use needs no root. Nothing is sent anywhere unless you enable a grant and connect a client.

## 12. Known limitations

The full list is [evidence/KNOWN_LIMITATIONS.md](evidence/KNOWN_LIMITATIONS.md) (items 12, 23 to 41 concern this
server). The ones that matter when you connect a client:

- **No live client was ever connected** (see the start of this guide). Client-specific quirks are untested, and the
  remote (tunnel) flow is print-only and was never tried against a real tunnel.
- The HTTP transport sends single JSON responses. It has no server-initiated stream (SSE): `GET /mcp` answers 405. It has no
  TLS. Remote use depends on the tunnel or proxy you run.
- Several view grants on one session are merged only where one view can express the union exactly. Otherwise the newest view
  is used and the others are listed as unmerged.
- `get_previous_run` reads the Hypsicare recording only. The system journal is not queried by the server, so a verdict that
  the window shows from the live journal can read "not queried" here. Anything the recorder did not store appears as
  unavailable.
- Revocation and expiry are enforced before and after each call, not in the middle of one long read.
- The audit trail records the number of rows, bytes and redactions, not what was disclosed. There is no audit retention by age
  and no rate limit on stdio. A request that the HTTP layer refuses before a tool runs is written as an aggregate line (the
  first at once, then at most one per interval), not one line each.
- A result that is still too large after strings are cut to 120 characters answers `TooLarge` and asks you to narrow the
  request.
- The consistency test between the MCP server and the Markdown export compares counts only.
- Redaction is heuristic (section 4). With a grant's redaction off, only recognised passwords, tokens and keys are replaced. Read the
  dry run before you share.
- The grant file, token file and audit log formats may change between versions.

Related documents: [README.md](../README.md), [ARCHITECTURE.md](ARCHITECTURE.md),
[USER_GUIDE.md](USER_GUIDE.md), [SECURITY.md](SECURITY.md), [COMPATIBILITY.md](COMPATIBILITY.md).
