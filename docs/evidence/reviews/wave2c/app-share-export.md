AI access and Export views are done and committed as 798d925 (only crates/hypsicare-app staged). `cargo fmt -p hypsicare-app --check` and `cargo clippy -p hypsicare-app --all-targets -- -D warnings` are clean. `cargo test -p hypsicare-app --no-fail-fast -- --test-threads=2` passes in all 28 test binaries, including 349 unit tests, 11 AI access tests and 9 Export tests.

ACTION NEEDED (outside my crate):
- Cargo.lock is modified (+18/-1) because hypsicare-app now depends on hypsicare-mcp. My commit does not include it, so please commit it. The dependency in crates/hypsicare-app/Cargo.toml is a path dependency `hypsicare-mcp = { path = "../hypsicare-mcp" }`. If you want it centralised, add hypsicare-mcp to [workspace.dependencies] in the root Cargo.toml and I can switch to `workspace = true`.

IMPLEMENTED vs UI_DESIGN section 5

AI access (src/views/ai_access.rs and ai_access/files.rs):
- **Status line:** "Sharing is OFF" or "Sharing: <scope> until <time>" with [Revoke].
- **Wizard (4 steps: scope, expiry, redaction preview, confirm):**
  - The scope is the current view (built from the AppState selection as the exact `Scope::view`, no wider), one session, or everything.
  - Expiry is 15 min, 1 h, 24 h or until revoked.
  - The preview comes from a real dry run over the report pipeline: category counts plus before/after lines through the MCP Shield.
  - The grant is created only after an explicit Confirm dialog.
- **Active grants:**
  - Revoke and Revoke all, written atomically through the mcp GrantStore.
  - Past grants are in a collapsible list.
- **Connection help tabs:**
  - Claude Desktop, Claude Code, Remote (HTTP) and ChatGPT.
  - The remote tab says no public listener exists and gives token show/rotate as copyable commands. The GUI never starts a listener and never creates a token.
  - The `hypsicare-mcp` path is searched next to the executable, then PATH. If it is missing, the view says so and shows the bare name.
- **Audit table:** filter by outcome and by client/tool text, auto-refresh (2 s by default), fed by the real mcp audit log.
- **Limits card:** "What an AI assistant can never do".
- **Demo mode:** in-memory grants and a synthetic audit; it never writes sharing.json.

Export (src/views/export.rs):
- **Cards:** Selected and Everything retained.
- **Options:** incident report, previous-run analysis, inventory, redaction (turning it off needs a confirmation) and layout.
- **Preview:** live and debounced, built by hypsicare-report on a background job. It uses the same spec as the export, so the listed files and sizes match what is written.
- **Destination:** a text field with validation and shortcuts for Documents, Downloads and Home. There is no native dialog.
- **Export:** progress, Cancel (leaves nothing behind), a result summary with Copy folder path and Copy path per file, and exact error reasons.
- **Unsafe destinations:** refused (0777 directory, non-empty directory, a file).
- **Demo mode:** simulated, never writes.

Shared and hooks:
- **New shared module:** src/views/scope.rs collects the selection for both views.
- **Selection filter:** ExportSelection gained `event_filter`, set by Timeline and Events.
- **Existing hand-offs:** Incident's "Export Markdown" / "Share with AI" and Timeline's "Export selection" / "Share selection" were already wired and are verified by tests.
- **Copy as Markdown:** added to Incident (the whole report and each finding) and to Results (the picked runs). It uses the hypsicare-report snippet functions on a job, redacted with the machine's real redaction context, then copies to the clipboard.

Fixes made along the way:
- The destination validator accepted `/tmp/./x`, because `Path::components` drops interior `.` parts. It now checks the text too.
- A glyph-check test failed on a `›` character in ai_access.rs. I replaced it with `>`.
- The test rig in tests/view_investigate_support/mod.rs now applies the theme style to the root ui and has a `reshow()` helper. This is the only existing test support file I changed.

HONEST GAPS
- **No native file dialog:** by design, so the destination is typed or picked from shortcuts.
- **"Current view" grants:** they cover a time range plus an event filter and metrics. They cannot name individual events, so hand-picked events widen to the filter.
- **Dry run limits:** capped at 2000 events per session, and before/after samples come from at most the 400 most recent events.
- **Multi-session selection:** a selection spanning several sessions needs a pick of one session in the wizard.
- **Redaction counts vs samples:** counts come from the report pipeline and samples from the MCP Shield, so they can differ slightly.
- **Results copy:** limited to the picked runs.
- **Not tested:** the real token and remote HTTP flow. The GUI only prints commands.

TESTS
- 11 tests in tests/view_ai_access.rs:
  - The wizard grant is checked with `Access::from_grants(...).scope_for` and a real `McpServer` connection; revoke and Revoke all follow.
  - Expiry options, planted-identifier redaction counts with before/after lines, and counts that follow the data.
  - Audit rows from the real mcp audit writer, with auto-refresh and filter.
  - A corrupt sharing file, the help tabs (no listener or token created), a token that is issued but not shown, and demo mode.
- 9 tests in tests/view_export.rs:
  - A selected export with exact markers, where the preview equals the written files; the Timeline brush and filter; everything retained.
  - Redaction off with confirm; unsafe destinations; an invalid path with the Export button disabled.
  - Cancel leaving nothing (mutation-verified); the layout option; demo mode.
- 2 new copy tests: Incident and Results copy checks look at the actual CopyText clipboard output.
- Unit tests for locate_mcp, DemoAccess, destination validation and the dry run.
- Each of the two views also has an `#[ignore]`d `shots` test that renders PNGs on demand.

SCREENSHOTS, two rounds, both themes
- Round 1 (the binary at 1280x900, demo mode): <repo>/target/ui-shots/ai-access-dark.png, ai-access-light.png, export-dark.png, export-light.png (same folder).
- Round 2 (state-specific, via the `shots` tests): <repo>/target/ui-shots/ai-access-wizard-dark.png, ai-access-wizard-light.png, export-result-dark.png, export-result-light.png.
- Defects fixed after looking: unnamed combo boxes, "1 sessions" and "1 events" pluralisation in the dry-run line, and duplicate Revoke-all widgets.
- Known cosmetic leftovers: the Selected and Everything cards differ in height, and the narrowing notice appears in both the preview and the result card.