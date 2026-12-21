Wrote <repo>/docs/SECURITY.md (only file touched; no builds or heavy commands run).

Unverified or left vague (reviewer please check):
1. Network monitor (net_monitor, net_monitor_probes): the net crate docs say probes go to gateway and resolvers only. I did not confirm the exact probe targets for net_monitor_probes. Marked as not yet verified in the doc.
2. Export redaction IP policy: the GUI does not expose the ip_policy choice (only RedactionPolicy in code). I stated that; confirm no UI control exists elsewhere.
3. Recorder defaults (512 MiB per session, 4 GiB total, 1 GiB min free, 30 days, 5 s checkpoints) come from hypsicare-core RecorderConfig::default. I did not confirm they are what the Settings UI shows.
4. Recorder "instance lock file" and the 4 MiB / 3-rotation audit numbers are from doc comments and constants, not exercised.
5. Helper class-to-verb mapping: I read it from args.rs and the policy file. I did not confirm packaging/ (untracked) installs the four links as the policy expects.
6. The HTTP 415 check: the doc comment says Content-Type is checked (415); I did not confirm whether only application/json is accepted, so the doc says only "checked".
7. Audit log readers and the audit view: stated as readable from AI access view; I saw the view labels but did not trace the reader path.
8. Vulnerability reporting: left a placeholder (private security advisory through the repository host); no email invented. The repository URL in Cargo.toml is still a placeholder (example.invalid), so no real link is given.

Contradictions between code and existing docs:
- docs/ARCHITECTURE.md lists 12 MCP tools and omits get_previous_run. Code (tools/analysis.rs) has 13 tools. wave2b review also says 13.
- ARCHITECTURE says MCP supports protocol 2025-06-18 or newer. Code (server.rs SUPPORTED_PROTOCOLS) also accepts 2025-03-26 and 2024-11-05.
- ARCHITECTURE says the helper service verb is only for when systemd's polkit path is unavailable. Code and the policy file give service-control its own polkit action and allow it normally.
- ARCHITECTURE says the helper validates devices only against /sys/block. Code also checks /sys/class/nvme for controllers.
- ARCHITECTURE says grants have fields created/expires/revoked. Code uses created_ms, expires_ms, revoked.
- Settings review (views-settings.md) says the [privacy] extra names are saved but not yet used by export or AI access. Confirmed in code: real export uses ExportRequest::new (detected identifiers only). Stated as a limitation in the doc.
- Several links in the doc point to files not present in docs/ yet (USER_GUIDE.md, MCP_SETUP.md, DEVELOPER_GUIDE.md, BUILD.md, TESTING.md, RELEASE_VERIFICATION.md, COMPATIBILITY.md, SHADERS.md, and README.md at the repo root as checked by name only). Kept as requested.