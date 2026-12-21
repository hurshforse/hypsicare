Wrote <repo>/docs/DEVELOPER_GUIDE.md (the only file touched). It is built from the code under crates/, xtask/, ARCHITECTURE.md and the review reports. No cargo or heavy commands were run.

Unsure or not confirmed from code (for reviewer checking):
- Section 7.3 and 7.5: the store index sidecar format was not read in detail. Only the MAX_SIDECAR_BYTES constant in segment.rs and the review notes were used.
- Section 12: the polkit policy path. The helper docs say data/org.hypsicare.helper.policy, but packaging/ was not checked for that file.
- Section 12: the helper exit-code list (0 to 6) comes from the lib.rs crate docs. Not checked against output.rs.
- Section 10.4: the screenshot path without a display server (headless.rs) is described from comments only. It was not run.
- Section 6.2: the 2 s and 64 MiB limits come from ARCHITECTURE.md section 9, not from a checked test.
- Section 3.6: the CommandRunner error mapping comes from the trait doc comment.
- Section 9: the scope and query layer description is from file names and ARCHITECTURE.md. Scope and query were not read in full.
- Section 16: the wave2b view report names come from file names only. Their contents were not read.
- Section 14.2: the commit subjects are examples taken from git log. The "Co-Authored-By" rule was not added.
- The logo docs/assets path given in the brief (assets/logo/hypsicare-256.png) does not exist. assets/logo has 16, 24, 128 and 1024 px PNGs. The guide does not use the logo.

Contradictions between code and existing docs:
- ARCHITECTURE.md section 2 says report is used by mcp. crates/hypsicare-mcp/Cargo.toml does not depend on hypsicare-report.
- ARCHITECTURE.md section 7 lists 12 MCP tools. The code registers 13: it adds get_previous_run (analysis.rs).
- ARCHITECTURE.md section 3 says the GUI shell does a first-load flow. Not a contradiction, but the view contract in views/mod.rs lists ViewCtx helpers that the architecture doc does not mention.
- ARCHITECTURE.md section 5 says hypsicared is started by the GUI detached with setsid, or by the systemd user unit. The recorder CLI has --detach, which matches. Not a contradiction.