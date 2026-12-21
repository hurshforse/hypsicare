NETWORK VIEW REPORT

Branch: worktree-wf_4332fe55-efc-8
Commit: 243dc08 ("app: network views", with the Co-Authored-By trailer)
Files touched, all in my ownership: crates/hypsicare-app/src/views/network.rs, src/views/network/{provider,live,demo,paint,forward,cards,tables,guided,throughput}.rs, tests/view_network.rs. No change to views/mod.rs, widgets, shell or other views.

VERIFICATION
- `cargo clippy -p hypsicare-app --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-app -- --test-threads=2`: green. 118 lib unit tests (including the new provider, live-loopback and demo tests), 20 in tests/view_network.rs, and the existing integration suites (shell, review, hostile, glyphs, screenshot).
- tests/view_network.rs covers:
  - Demo render in the full app, with the exact vocabulary: "iw not available", "asleep", "not present", "waiting", "(hidden)", "Verified", "Problems detected", "Synthetic demo data".
  - Unavailable readings are never drawn as "0 dBm", "0 Mbit/s", "0 MHz", "ch 0" and similar.
  - Conclusion with evidence links and chips.
  - SSID redact toggle on and off.
  - Virtual-interface toggle.
  - Routes filter, connection filters (All/Listening), and destination header sort flipping.
  - Invalid destination disables the Run button and says why; hostile destination text does not panic.
  - Guided test: Run opens a confirm dialog naming the gateway and destination; Cancel calls nothing; Start test calls the fake with the exact `guided destination=... secs=20`; the finished result is forwarded as a recorder `annotate:` note (checked in FakeRecorder).
  - Guided test with no destination says nothing outside is contacted.
  - `.invalid` name is reported as a name problem, not a gateway outage.
  - Healthy destination gives "No errors detected".
  - Stop cancels a running test.
  - Throughput: disabled without an endpoint, confirm names the endpoint, exact call; a cut download is reported.
  - Snapshot read failure shows an error state while the tests stay available.
  - Text inputs have accessible names.
- No test contacts a real host. The demo provider is synthetic, and the live provider's unit tests use 127.0.0.1 servers only.
- I found and fixed one demo-data bug along the way: the "healthy" scenario had a stray lost probe, so it reported minor loss.

SCREENSHOTS (1280x720, --demo, DISPLAY and WAYLAND_DISPLAY unset)
- <repo>/target/ui-shots/network-dark.png
- <repo>/target/ui-shots/network-light.png
- Tall full-page 1280x2800 renders: network-tall-dark.png and network-tall-light.png in the same folder.
- I did at least two look-and-fix rounds. Fixes: card overflow from duplicate state labels (the `pair()` helper), the empty Routes Metric column, throughput graph axis-label overlap, and the throughput URL field width. The final renders look clean in both themes.

IMPLEMENTED vs UI_DESIGN section 5
- Interface cards:
  - Ethernet: link, negotiated speed and duplex, errors, drops, reconnects, live rx/tx rate from the histories, address, driver and MTU.
  - Wi-Fi: SSID and BSSID with a redact toggle (masked by default), signal and quality, rx/tx bitrate, channel and frequency, reconnect count.
  - Every value goes through the shared reading widgets, so missing data shows its real state.
- Routes table with filter, sort, default gateway, IPv6 routes state and gateway MAC state.
- Local connections table: virtualised, filter chips, text search, owner process.
- Per-process bandwidth with its honest state label.
- Guided test panel with Gateway, DNS (per resolver) and Destination lanes:
  - Each lane shows latency, jitter, loss and an outage timeline.
  - Connection stages (DNS, TCP, TLS, first byte) as a stacked bar with a legend.
  - A findings list with confidence chips, missing-evidence notes and next steps.
  - Run goes through `ctx.confirm`, which names the gateway, resolvers and destination.
  - Stop is available while a test runs.
  - Nothing external is contacted without a validated destination.
- Optional throughput test:
  - Nothing is contacted by default.
  - The user enters download and upload URLs; they are validated with the backend's URL parser.
  - A confirm dialog names the endpoints.
  - It shows per-direction mean, peak, bytes and stop reason with a mini graph.
  - It shows the responsiveness-under-load figure with a rating chip.
- Plain-language conclusion line with evidence links and verdict and confidence chips.
- Results are forwarded automatically to the recorder as a timeline note, with a retry on failure.
- Each backend call runs as a job; the UI thread does no I/O.

REAL BACKEND vs DEMO ONLY
- Real (`LiveNet`, used when not synthetic):
  - The snapshot (interfaces, Wi-Fi via `iw`, routes, DNS, sockets) is read through `NetworkSnapshot::read`. It sends no packet.
  - The guided and throughput tests run through `NetGuidedTest` and `NetThroughputTest` from hypsicare-net, run by the view itself as jobs.
  - Verified only against loopback servers and fixture roots.
  - I did not run the live view against the real machine's network or any probe, per the safety rules.
- Demo only (`DemoNet`, under `--demo` and in the tests):
  - Synthetic, deterministic snapshot, results, stages and responsiveness.
  - It seeds an earlier run, so the first screen shows a conclusion with no clicks.
  - Seeding does not forward anything to the recorder.
  - It exercises every data state and both happy and unhappy outcomes.

MISSING, SIMULATED OR LIMITED
- Per-process bandwidth is `Unsupported` in the backend, so it shows that state rather than numbers.
- The IPv6 gateway MAC and traceroute-style probing are not available from the backend; the view says so.
- Interface rates come from the sampler's histories. An interface the sampler does not track (for example a Wi-Fi interface it never sampled) shows "not present" for Traffic.
- Result forwarding is only a recorder `annotate` timeline note, not a structured test record, because that is the only API available.
- The selection interaction is limited to header sort and filters; rows are not individually selectable.

CHANGE REQUESTS (shell, widgets, services)
1. Add `RecorderLink::record_test_result(&TestResult)` and a way to register externally run tests with TestsClient/Results. Then network results would appear in the Results view, the top-bar "tests running" chip and Ctrl+. Stop-all. Today the guided and throughput tests are invisible to them.
2. engines `build_test` rejects NetGuided and NetThroughput. Supporting them in `TestRunner` would let the view hand off to the engine instead of running tests itself.
3. Optional: expose a pub test seam for custom view providers. I added `NetworkView::demo`, `demo_with_delay`, `demo_unreadable` and `calls()` for this view only.