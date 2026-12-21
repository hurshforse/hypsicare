Wrote <repo>/docs/MCP_SETUP.md (only file touched; no builds or heavy commands run).

Sources read: crates/hypsicare-mcp/src/{cli,http,token,grants,audit,access,shield,tools/*}.rs, crates/hypsicare-core/src/{paths,redact}.rs, crates/hypsicare-app/src/views/ai_access.rs (labels, expiry options, connect tabs, audit section), docs/ARCHITECTURE.md section 7, docs/UI_DESIGN.md, docs/evidence/reviews/wave2b/fix-hypsicare-mcp.md.

UNSURE OR NOT CONFIRMED FROM CODE (for reviewer):
1. Setup C (remote clients, ChatGPT connector, Claude remote connectors): not verified against live services; no report under docs/evidence confirms it. The doc says so. The ChatGPT "custom connector + Bearer header" steps come from the app's own help text (ai_access.rs), not from a verified flow.
2. Claude Desktop config file location on disk is not in the repo. The doc quotes only the GUI text "Settings, Developer, Edit config".
3. Whether a given client expands `${HYPSICARE_MCP_TOKEN}` in generic-http config is not verified.
4. Client-side removal command (e.g. for Claude Code) is not verified; the doc tells the user to use the client's own command.
5. Exact tool parameter names: I listed only high-level inputs (session, boot, time range, limit, cursor, metric, section, run, baseline/candidate, etc.). My awk extraction of per-tool parameter lists was unreliable, so the doc points to tools/list for exact schemas.
6. Redaction coverage is described as known values and patterns, plus a warning that it is not a guarantee. That wording is my inference, not a stated guarantee in the code.
7. Whether a `Host` header with a non-default port must include the port: the code does exact string matching against "host:port" entries, so the doc says the forwarded Host must match exactly.
8. Some GUI strings were taken from ai_access.rs as shipped text; I did not run the app.

CONTRADICTIONS AND GAPS NOTICED:
- The task asked for an "audit table". The implementation is a JSON-lines file (mcp-audit.jsonl) read by the GUI's "Audit trail" section. ARCHITECTURE.md and UI_DESIGN.md both say "audit table" in the GUI sense only. The doc describes the file and the GUI section and does not claim a database table.
- docs/ARCHITECTURE.md section 7 says protocol "2025-06-18 or newer"; the code (server.rs SUPPORTED_PROTOCOLS) lists 2025-11-25, 2025-06-18, 2025-03-26 and 2024-11-05. Not contradictory, but the older wording is narrower.
- The fix report says the Shield is "one Redactor per connection"; shield.rs doc comment says "one Shield lives as long as one MCP session". The doc uses "connection or session" to avoid picking one.
- impl-hypsicare-mcp.md says `token show_or_create` exists and `token show` creates the token; the final code has `show_once` (creates only if none, else refuses). The doc follows the final code.
- impl-hypsicare-mcp.md says "Several distinct CurrentView grants are not merged; only newest used"; the fix report says merging is now implemented (access::merge_views), with a limitation. The doc follows the fix report.
- impl-hypsicare-mcp.md says compare_runs across sessions needs an All grant; the fix report says it is now supported across separate grants. The doc does not claim a restriction.
- The AI access view's remote help says "This window never starts it" and the server is started manually; consistent with code.
- Links: docs/USER_GUIDE.md and docs/SECURITY.md do not exist yet, so the doc's "Related documents" line links to two missing files. Also docs/DEVELOPER_GUIDE.md, BUILD.md, TESTING.md, SHADERS.md, COMPATIBILITY.md and RELEASE_VERIFICATION.md were not checked for existence; they are not linked from this doc.
- The logo link uses ../assets/logo/hypsicare-256.png, which exists.
- The GUI's Claude Code tab shows `claude mcp add hypsicare -- <exe> stdio` and the HTTP form; both match print_config in cli.rs.

Final doc path: <repo>/docs/MCP_SETUP.md