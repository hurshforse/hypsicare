Wrote <repo>/docs/TESTING.md. It is the only file I changed. I ran no cargo, build or test commands.

Not confirmed from code, for a reviewer to check:
- Fedora and Arch package names for lavapipe. The doc only quotes the names in the GPU testutil panic message (mesa-vulkan-drivers, vulkan-lvp).
- Whether the storage block-device test in crates/hypsicare-engines/src/storage/target.rs needs root. The doc says it is not verified.
- The exact fallback directory for hw_storage_write_512mib_in_temp_dir when HYPSICARE_HW_DISK_DIR is unset. I did not read the full real_disk_dir() body.
- Accepted values for hypsicare --view, --theme and --screenshot. The doc points to crates/hypsicare-app/src/cli.rs and does not list them.
- Whether the e2e binaries (hypsicared, hypsicare-mcp, hypsicare-helper) are built before the e2e tests run. I did not check the test harness in crates/hypsicare-e2e/tests/common.
- The lavapipe 2-thread warning and "once per test binary" wording. I read it from testutil.rs but did not run it.

Contradictions and gaps found:
- The GPU review (docs/evidence/reviews/wave1/fix-hypsicare-gpu.md) says to add `[env] LP_NUM_THREADS = "2"` to .cargo/config.toml. No .cargo/ directory exists, so that is not in effect. The doc says so.
- crates/hypsicare-e2e/tests/e2e_05_recorder_soak.rs has a header saying the soak is #[ignore]d. Only the 10-minute test is ignored. The 45-second test runs routinely. The doc follows the code.
- Several links point to docs that do not exist yet: BUILD.md, DEVELOPER_GUIDE.md, SECURITY.md, SHADERS.md, RELEASE_VERIFICATION.md. The repo's docs/ contains only ARCHITECTURE.md, MOOSE_BENCH_CONCEPT.md, UI_DESIGN.md and the evidence folder. The README, USER_GUIDE, MCP_SETUP and COMPATIBILITY links from the brief were not used.
- The previous-run journal adapter that reads the real system journal is not finished (review wave2a/fix-hypsicare-analyze.md and wave2b/fix-hypsicare-mcp.md). The doc records this as a limitation.
- No xtask command runs the e2e suite, the soak or the hardware tests. The doc says so by listing only what xtask implements.
- Several review limitations are recorded in the doc: no real Extreme or Monarch Moose frame rendered, the live network view not run against a real network, the HTTP MCP server has no SSE stream, and the helper polkit prompt was not run through pkexec.