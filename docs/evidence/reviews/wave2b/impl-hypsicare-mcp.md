hypsicare-mcp: DONE. Read-only MCP server (lib + bin `hypsicare-mcp`) per ARCHITECTURE s7. Only crates/hypsicare-mcp was edited, plus the root Cargo.lock, which changed because of the new dependencies. Nothing was committed.

FINAL CHECKS (CARGO_TARGET_DIR=target/agents/hypsicare-mcp, jobs=5, --offline, DISPLAY/WAYLAND_DISPLAY unset)
- `cargo fmt -p hypsicare-mcp --check`: clean.
- `cargo clippy -p hypsicare-mcp --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-mcp -- --test-threads=2`: green in two consecutive runs, 70 tests each, 0 failed.
- Per target: lib unit 8, authz 13, http 10, process 8, protocol 11, structural 7, tools 13. The bin target has 0 tests.

PUBLIC API (one line each)
- `jsonrpc`: parse and build JSON-RPC 2.0 messages (`parse`, `Incoming`, `ok_response`, `error_response`, error codes). Batches are rejected with -32600.
- `server`: `McpServer`, `ServerConfig`, `Connection` (`begin`, `handle`, `cancel_all`), `Step`, `PendingCall`, `Transport`, `Clock`, `system_clock`. Implements initialize, tools/list, tools/call and cancellation. It echoes the client's protocol version if it is one of 2025-11-25, 2025-06-18, 2025-03-26 or 2024-11-05. Per-call timeout is 30 s, and `catch_unwind` wraps handlers.
- `stdio`: `serve(conn, input, output, max_line)`, a capped line reader, default 1 MiB.
- `http`: `HttpConfig`, `start()`, `HttpHandle` (`local_addr`, `shutdown`, `wait`), `is_loopback`, `MCP_PATH`, `DEFAULT_PORT` 7421.
  - Streamable-HTTP POST endpoint on `std::net` plus `httparse`, with bounded threads.
  - Bearer token compared in constant time, Host and Origin checks, rate and failed-auth lockout, `Mcp-Session-Id` sessions.
  - Chunked bodies get 411, GET gets 405, DELETE ends a session, no CORS headers.
- `grants`: `Grant`, `SharingFile`, `GrantStore` (create, revoke, prune, list, atomic 0600 write), `GrantsError`. `sharing.json` is re-read on every call. A corrupt, group/world-writable, foreign-owned or wrong-version file means sharing is off.
- `access`: `Access::from_grants` builds a union of scopes (All > Session > newest CurrentView per session) plus a fingerprint. Overlapping extra views are listed as ignored, so it fails closed.
- `audit`: `AuditLog`, `AuditEntry`, `Outcome`. JSONL with argument shapes only, no values. 0600, size rotation to .1 through .3. An audit write failure refuses the call.
- `token`: `TokenStore` (`show_or_create`, `rotate`, `verify`), file `mcp-http-token` at 0600, re-read on every request.
- `shield`: `Shield`. Redacts the whole result tree through core's `Redactor`. Boot ids are swapped for handles and restored afterwards. Untrusted text is wrapped as `{"untrusted_content":true,"text":...}`.
- `params`: one declaration drives both the inputSchema and argument validation.
- `tools`: `ToolSpec`, `all()`, `find()`, `Limits`, `Reply`, `CallCtx`, `ToolError`, cursor and `paginate`/`fit` helpers. 16 tools:
  - get_sharing_scope, list_sessions, list_boots, list_metrics, get_metric_series, get_inventory
  - search_events, list_test_results, get_test_result
  - compare_runs, get_incident_timeline, get_incident_report, get_previous_run
- `cli`: `run(args, Io)`, `CliError`, `print_config`. Commands are `stdio`, `serve-http`, `token show|rotate`, `print-config`, `--home`, `--version`.
- `main.rs`: thin wrapper returning `Result<(), CliError>`.

FULLY IMPLEMENTED
- Hand-written MCP (initialize, tools/list, tools/call, ping, notifications/cancelled) over stdio and HTTP.
- Every tool is read-only. Results are byte-capped and cursor-paginated. Cursors are bound to the tool, the arguments and the access fingerprint.
- Refusal text is uniform ("not found, or not covered by the current sharing grants") for out-of-scope, unknown session and unknown metric.
- Missing data is `Reading::Unavailable`, never 0. Hostile input never panics.
- Structural tests cover manifest dependencies, the resolved dependency closure (workspace crates through manifests, so dev-deps are excluded), source guards (no process spawn, no SysRoot/CommandRunner, no outbound connect, no store mutation) and stdout/listener confinement.

NOT IMPLEMENTED OR PARTIAL (honest list)
- Several distinct CurrentView grants on one session are not merged. Only the newest is used, and the others are reported as ignored.
- compare_runs across different sessions requires an All grant or a single session.
- Protocol revision 2026-07-28 is not supported. It has no `initialize`.
- HTTP:
  - Chunked request bodies are refused.
  - There is no SSE or GET stream.
  - There is no TLS (loopback only).
- `token show` can show the token repeatedly (plaintext, 0600) rather than strictly once.
- get_metric_series is bucket-capped, not cursor-paginated.
- get_previous_run never reads the journal (journal = None).
- hypsicare-report is a stub, so the dependency was dropped and the crate uses no formatting helpers from it.
- Redaction hostnames are discovered from stored SessionStart records. They are used for redaction only and never output.
- The proptest fuzz of all tools with random arguments was not added. There is hostile-input coverage in protocol, tools and authz, but no property test.
- Grants, audit and token have few dedicated unit tests. They are covered through authz, http and process.
- Overlapping `Cargo.lock` entries other than the new dependencies were untouched.

CHANGE REQUESTS FOR OTHER CRATES
- hypsicare-report: expose real formatting helpers, so the dependency can come back.
- hypsicare-core: export a `RedactionContext` builder that needs no SysRoot (for example from the environment).
- hypsicare-analyze: offer a union or multi-scope query, so compare_runs and merged CurrentViews work.
- hypsicare-store: split read and write handles, because the read-only server currently holds the same `Store` type that has mutators (pin, delete).

DEPENDENCIES ADDED (all GPL-3 compatible)
- httparse 1.10.1 (MIT/Apache-2.0)
- subtle 2.6.1 (BSD-3-Clause)
- getrandom 0.4.4 (MIT/Apache-2.0)
- workspace crates already in the tree: serde, serde_json, thiserror, parking_lot, rustix (process feature)
- dev-dependencies: tempfile, proptest
- Internal crates: hypsicare-core, hypsicare-store, hypsicare-analyze only.