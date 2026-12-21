README.md written at <repo>/README.md (about 180 lines). It is the only file changed.

Unconfirmed or to check:
- The "Start recording" button is in the window frame (crates/hypsicare-app/src/frame.rs) and in Settings > Recorder. I did not confirm its exact position in the window.
- The Hardware view uses fwupdmgr (inventory/firmware.rs). I did not confirm the view itself shows that list.
- Shortcuts Ctrl+1 to Ctrl+8 come from RailGroup::ALL and its comment. I did not test them.
- The MCP tool names in the README are from grep of tools/*.rs. The tool list is not checked against a live tools/list response.
- The build command `cargo build --locked --release -p hypsicare-app -p hypsicare-recorder -p hypsicare-mcp -p hypsicare-helper` is my own. packaging/BUILD.txt uses the dist profile through build-release.sh. I did not run it.
- The smartctl claim: the storage provider only runs argv starting with `pkexec hypsicare-helper`, so drive reads always go through the helper.
- The install check results come from target/evidence/install/results.md, generated 2026-12-20 08:20. That file lists Fedora, Debian and Ubuntu as PASS. Arch and CachyOS have no entry. results-run1.md (07:48) shows earlier failures for Debian, Fedora, Ubuntu, Arch install and Arch upgrade. The target/ directory is not part of the repository.

Contradictions between code and docs:
- docs/evidence/reviews/wave2a/impl-hypsicare-app.md and fix-hypsicare-app.md describe 18 stub views, "not implemented yet", and an UnreachableRecorder. The code has no callers of views::placeholder, and RealRecorder spawns hypsicared. These reports are stale. The README does not repeat them.
- views-investigate.md says Stability does not consume the incident hand-off. stability.rs now renders the "Suggested:" hand-off from ctx.state.stability_request. The README does not repeat that limitation.
- views-settings.md says the [privacy] policy is not consumed by Export or AI access. PrivacyPolicy is referenced only in settings files. Export and AI access use scope.rs and Redactor::new(), and Export has its own redact checkbox, on by default. The README says this as a limitation.
- ARCHITECTURE.md section 1.1 and the task refer to docs/SHADERS.md, but the file is crates/hypsicare-gpu/SHADERS.md. The README links the real path.
- fix-hypsicare-gpu.md says Monarch and Extreme density never run. The UI and settings still offer Monarch. The README says no real Monarch frame has been rendered.
- The Devices "Apply" limitation is stated in views-system.md. Its status is unclear, so I kept it.

Missing link targets (listed under Documentation, marked planned): docs/USER_GUIDE.md, DEVELOPER_GUIDE.md, MCP_SETUP.md, BUILD.md, TESTING.md, SECURITY.md, COMPATIBILITY.md, RELEASE_VERIFICATION.md. Existing substitutes used: packaging/BUILD.txt, packaging/THIRD-PARTY-NOTICES.md, crates/hypsicare-gpu/SHADERS.md.

Other items for a reviewer:
- Root Cargo.toml `repository` is still the placeholder https://example.invalid/hypsicare. No clone URL is given.
- The packaging spec and PKGBUILD list aarch64 (ExclusiveArch, arch=). The README calls aarch64 unverified.
- The pending epaint_default_fonts licence exception (ARCHITECTURE section 1.9, deny.toml) is not mentioned in the README. It is an internal pending decision. Please decide whether it belongs there.
- Artwork licence is ambiguous. ARCHITECTURE section 2 says "CC-BY-SA-4.0 or GPL" for assets/. The README credits "artwork by the project owner" only, as About does.
- The moose-bench-still PNGs in assets/artwork are not credited in the README because I could not confirm their source.