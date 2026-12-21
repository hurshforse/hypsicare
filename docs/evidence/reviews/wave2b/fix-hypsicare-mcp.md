STATUS: hypsicare-mcp review addressed. fmt --check clean, clippy --all-targets -D warnings clean, `cargo test -p hypsicare-mcp` green twice (101 tests: lib 14, authz 13, consistency 1, fuzz 1 (8 proptest cases), http 13, process 9, protocol 11, review 17, structural 9, tools 13). No commits. I only edited crates/hypsicare-mcp/. Cargo.lock changed (sha2, toml and hypsicare-report as mcp dependencies; backup of earlier lock at /tmp/Cargo.lock.bak).

HONEST CAVEAT ON REGRESSION TESTS: I confirmed by mutation (fix reverted, test fails) only for the blocker (filter oracle). The other regression tests were written against the fix and pass with it. I did not mutation-check them.

FINDINGS
1. blocker, search_events filter oracle: FIXED. Identifier filters (process, component, unit, text) are now matched against the redacted form inside MCP. MCP uses its own scan cursor ("mce2") and scan caps. analyze's total/has_more/cursors are never forwarded when such a filter is set. The unfiltered path is unchanged ("mce1"). Tests: review.rs `text_filter_cannot_recover_a_redacted_value_by_prefix_walking`, `identifier_filters_match_the_redacted_form_exactly`, `filtered_search_paginates_exactly_once...`, plus fuzz.rs (searches for planted values find 0 rows and the response holds no value).
2. major, hostnames from only the newest 64 sessions: FIXED. New `hosts::HostBook` reads SessionStart of every session. Finished sessions are cached for good, active ones are re-read after 30 s, the sweep runs at most every 5 s, and `ensure` reads a named session at once. Fails closed: an unreadable or empty identity record makes the session "unredactable" and calls returning its text are refused. Tests: review.rs `hostnames_of_sessions_beyond_the_newest_64_are_redacted`, `a_session_whose_identity_record_is_unreadable_is_refused...`.
3. major, placeholders change meaning when the shield is rebuilt: FIXED. One Redactor per connection, built once. Hostnames found later are redacted by an MCP-owned pre-pass with stable `<host-late-N>` literals, because core cannot add literals after construction. Test: `a_placeholder_keeps_its_value_when_a_new_hostname_appears_mid_connection`. Limitation: scanning allocates placeholder numbers for non-returned rows, so numbers can skip. The test asserts stability and distinctness, not exact numbering.
4. minor, echoed argument names as oracle: FIXED. The unknown-argument error lists the accepted names and never echoes the client's string. Test: `unknown_argument_names_are_not_echoed...`.
5. minor, handle-token rewrite and "boot" substring key exemption: FIXED. Log text that looks like an internal token is returned unchanged. Boot ids under exact keys get per-connection nonce handle tokens. A UUID under a key that merely contains "boot" is redacted. Tests: `log_text_that_looks_like_an_internal_token_is_returned_unchanged`, `a_uuid_under_a_key_that_merely_contains_boot_is_redacted`, plus shield unit tests.
6. minor, locator not marked untrusted: FIXED. Locators, unknown kinds and provenance sources use the wrapper {"untrusted_content":true,"text":...}. Known kinds stay plain strings. The output schema is updated (sources items are string or object). Test: `hostile_locators_and_kinds_are_marked_untrusted_in_every_tool`.
7. minor, HTTP rate limit charged before Host/Origin/token checks: FIXED. The rate limit is charged only after Host, Origin and token pass. Test: http.rs `unauthenticated_floods_do_not_use_up_the_authenticated_rate_budget` (also checks that an authenticated flood still gets 429).
8. minor, authz CurrentView assertion that cannot fail: FIXED. The assertion is replaced with real assertions (the old one expected compare across two sessions to be refused, which is now supported). See authz.rs and review.rs view-merge tests.
9. minor, redaction counts mixed under concurrency / reused in-flight ids: FIXED. A gate mutex gives exact per-call counts. A duplicate in-flight request id is refused with INVALID_REQUEST. Tests: `per_call_redaction_counts_are_exact_under_concurrency`, `a_reused_request_id_is_refused_while_the_first_call_is_in_flight`.
10. minor, textual structural guards: FIXED. The manifest is parsed with `toml`, so renames (`package=`), `[dependencies.x]` tables and `[target.*.dependencies]` are seen. `fs` is detected in any spelling (`use std::{fs}`, `fs as f`, `fs::write`, a multi-line import). Self-tests: `the_manifest_scan_sees_renames_tables_and_target_sections`, `the_fs_scan_catches_every_spelling`. The graph test still excludes control crates and async runtimes.

SPEC GAPS
- Several CurrentView grants not merged: IMPLEMENTED (`access::merge_views`). Views of one session with equal filter and range union their metrics. Touching or overlapping ranges with the same metrics join. A view that covers another absorbs it. A gap does not open. Limitation: the union is exact only where one view can express it; otherwise the grants stay separate and the unmerged grant ids are listed. Tests: three view-merge tests in review.rs.
- compare_runs across separate grants: IMPLEMENTED (deviation from the advisor's "defer"). It uses `scope_for_all_of` with All as the carrier and is safe because `compare()` reads only the two named sessions. Test: `compare_runs_across_separately_granted_sessions_reads_only_those_two`.
- get_metric_series not paginated: FIXED. Cursor "ms1", buckets up to 2000, limit up to 1000, default 200. Test: `metric_series_pages_walk_every_bucket_exactly_once`.
- No proptest fuzz of redaction across tools: DONE (fuzz.rs, 8 cases, random user/host/serial/ssid/mac/ip/token planted in message, process, component, unit and test-mismatch detail; all 13 tools are exercised and asserted).
- No analyze/report/MCP consistency test: DONE (consistency.rs). The `hypsicare-report` preview counts for events, tests, boots, sessions and metric series match the MCP tool results. `hypsicare-report` is a dev-dependency only; the structural graph test still passes. Only counts are compared, not the Markdown text.
- `token show` not "shown once": FIXED. Only `sha256:<hash>` is stored (file mode 0600). `token show` prints the token once; a second `show` fails and points to `token rotate`. `serve-http` refuses to start without an issued token and never creates one. Tests: process.rs `cli_token_is_shown_once_and_only_its_hash_is_stored`, `serve_http_refuses_to_start_without_an_issued_token`; http.rs token-file test.
- HTTP chunked refused: FIXED. Single `chunked` is decoded with the body limit. Chunked plus Content-Length gives 400, malformed or short chunks 400, other codings 400, no length 411, oversize 413. Test: `chunked_bodies_are_decoded_and_bounded`.
- HTTP MCP-Protocol-Version not checked: FIXED. It must be supported and equal the negotiated version (400 otherwise). Test: `protocol_version_header_must_match_the_negotiated_version`.
- HTTP no SSE/GET stream: DEFERRED. Responses are single JSON; the server sends no notifications and no server-initiated requests. GET returns 405, which the Streamable HTTP spec allows. Limitation: clients cannot open a stream.
- get_previous_run does not use a journal: FIXED with `StoreJournal`, which reads from the recorded store, not the system journal. Limitation: it sees only what the recorder stored. A real JournalSource adapter belongs in app/sysmgmt (change request below).
- withheld_by_view / full-span summaries reveal that out-of-view data exists: FIXED. `withheld_by_view` is removed. `view_restricted` replaces it in events and inventory without counts of hidden data.
- Tool count 16 vs 13: the review miscounted. There are 13 tools (tools/list asserted in http.rs and tools.rs).

CURRENT PUBLIC API (crate `hypsicare_mcp`)
- access: `merge_views` (view-merge algebra), `from_grants` (grouped), `scope_for_all_of`; grants to scopes for the query layer.
- audit: `AuditLog`, `AuditEntry`, reader for the GUI.
- cli: the command line behind the binary (serve, serve-http, token show/rotate, print-config).
- grants: `GrantStore` (sharing.json, re-read on every call), grant types.
- hosts: `HostBook {new, ensure, sweep, snapshot, is_unredactable}`, `HostError {Unredactable, Cancelled}`, `ACTIVE_REREAD_MS`, `SWEEP_INTERVAL_MS`.
- http: `HttpConfig`, `start` -> `HttpHandle {local_addr, shutdown}`, `is_loopback`.
- jsonrpc: JSON-RPC 2.0 message types and error codes.
- params: argument parsing without echoing client strings.
- server: `McpServer`, `Connection::handle`, `ServerConfig` (clock, redaction, limits), `Transport`, `Limits`.
- shield: `Shield {new, throwaway, add_hostnames, redact_str, redacted_copy, protect}`, `RedactionSummary`, `untrusted`, `is_wrapper`, `is_known_kind`, `context_from_environment`, `current_hostname`.
- stdio: newline-delimited JSON-RPC transport.
- token: `TokenStore {show_once, rotate, verify, is_issued}`, `token_hash`.
- tools: the 13 read-only tools (get_sharing_scope, list_sessions, list_boots, list_metrics, get_metric_series, get_inventory, search_events, list_test_results, get_test_result, compare_runs, get_incident_timeline, get_incident_report, get_previous_run), their schemas, `CallCtx`, `ErrorKind` (incl. `Unredactable`).

REMAINING KNOWN LIMITATIONS
- No SSE/GET stream.
- Multi-view union is exact only where one view can express it.
- Late hostnames use MCP-side literals; placeholder numbers can skip.
- get_previous_run reads the store journal, not the system journal.
- The consistency test compares counts only.
- The flood test, the other review tests and the fuzz test were not mutation-verified (see caveat).

CHANGE REQUESTS FOR OTHER CRATES
- hypsicare-core: add `Redactor::add_literals` (post-construction literals, no 256-literal cap per category) and let `is_placeholder` cover MCP-owned tags; this would replace the MCP-side late-hostname pre-pass.
- hypsicare-analyze (optional): a multi-session scope, so grants over separate sessions need no All carrier.
- hypsicare-app or sysmgmt: a real JournalSource adapter for get_previous_run.
- Workspace: the `Cargo.lock` diff comes from this crate's new dependencies (sha2, toml dev, hypsicare-report dev).

Files: <repo>/crates/hypsicare-mcp/ (src/{access,audit,cli,grants,hosts,http,jsonrpc,params,server,shield,stdio,token}.rs, src/tools/, tests/{authz,consistency,fuzz,http,process,protocol,review,structural,tools}.rs, tests/common/mod.rs, Cargo.toml).