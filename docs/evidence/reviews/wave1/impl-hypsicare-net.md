hypsicare-net is finished. The WIP checkpoint was already sound. It compiled, and clippy and 118 tests were green when I started. I audited every module against the assignment and made two small repairs. I touched only crates/hypsicare-net/.

## Repairs
- throughput.rs: the responsiveness RPM figure was `f64::INFINITY` when the loaded median was 0 ms. That is not serialisable. It is now `60000 / max(loaded_p50, 0.1 ms)`.
- guided.rs: fixed one broken rustdoc link. `cargo doc` now gives 0 warnings.

## Public API (crate root re-exports `NetGuidedTest`, `GuidedConfig`, `GuidedReport`, `NetMonitor`, `MonitorConfig`, `NetworkSnapshot`, `NetThroughputTest`, `ThroughputConfig`, `ThroughputReport`)
- **snapshot**: `NetworkSnapshot::read(&SysRoot, &dyn CommandRunner, include_connections)` returns interfaces, wifi, routes, default gateway, gateway MAC, DNS config and optional sockets. It also reports per-process bandwidth.
- **iface**: interface inventory with type, operstate, carrier, `carrier_changes` as reconnect counter, speed, duplex, MTU, MAC, driver, addresses and error/drop counters.
- **wifi**: SSID, BSSID, signal, bitrate and channel from `iw`, falling back to `/proc/net/wireless`. A missing `iw` gives `ServiceAbsent` with detail.
- **routes**: v4 and v6 tables, default gateway, ARP, and `RouteWatcher`, which detects route and gateway-MAC changes.
- **dnsconf**: resolv.conf, systemd-resolved stub awareness, optional `resolvectl`.
- **conns**: TCP/UDP sockets from `/proc/net/{tcp,tcp6,udp,udp6}`. Owners are resolved by scanning `/proc/<pid>/fd` for the user's own processes. Other users' processes give `PermissionDenied`.
- **dns**: a hand-written, hardened UDP DNS client (compression, spoof and ID checks, cancellable).
- **probe**: unprivileged ICMP (`SOCK_DGRAM`) when `ping_group_range` allows it, otherwise a TCP-connect fallback. The method used is recorded.
- **stats**: loss, percentiles, RFC 3550 jitter and outage intervals.
- **http**, **tls**, **stages**: URL/HTTP helpers, the rustls handshake with platform roots (version, cipher and verification errors recorded as data), and the DNS -> TCP -> TLS -> first-byte pipeline.
- **guided** and **conclude**: `NetGuidedTest` implements `DiagnosticTest` for `TestKind::NetGuided` and has `from_spec` and `run_report`. It probes the gateway, DNS and a user-chosen destination concurrently. It detects route changes during the test. `conclude` produces Findings with Evidence and Confidence that localise the fault (gateway/local link, DNS, upstream or destination).
- **throughput**: `NetThroughputTest` implements `TestKind::NetThroughput`. It uses user-supplied HTTP(S) download and/or upload URLs only, with strict byte and time caps. It reports idle versus loaded latency and a responsiveness score and grade. Nothing is contacted without an endpoint.
- **monitor**: `NetMonitor::new(&SysRoot)`, `sample()`, `sample_with_cancel()` and `drain_events()`. Passive by default. It emits Samples and Events for link down/up, carrier changes, gateway-unreachable periods and DNS-failure periods.
- **correlate**: `correlate(windows, events, load, opts) -> Vec<Evidence>` takes dropout windows, events and load samples.
- No packet contents are ever captured.

## Fully implemented
Everything in the assignment is covered by the items above. All network tests run against 127.0.0.1 servers started inside the test: TCP echo, HTTP, TLS with an rcgen cert trusted only by the test, a fake DNS server and lossy/delaying proxies. Fixture trees and scripted iw/resolvectl output (including malformed) cover the parsers. Cancellation latency is tested. Loss, jitter and outage maths are checked against synthetic sequences. Proptests cover the parsers.

## Real-machine evidence
`examples/netinfo.rs` sends no packets. Trimmed and redacted output from this machine:
```
enp4s0 Ethernet oper=Up carrier=true reconnects=2 speed=1000 Mbit/s duplex=full mtu=1500 driver=r8169
  mac=<redacted> rx_err=0 tx_err=0 rx_drop=0 tx_drop=0
  192.168.x.x/24, fe80::.../64
lo Loopback (speed, duplex and driver reported as Unsupported/NotPresent, not 0)
wifi: <not present: no wireless interface>
routes: IPv4 0.0.0.0/0 via 192.168.x.1 dev enp4s0 metric 100; IPv6: 6 routes
default gateway: 192.168.x.1 via enp4s0, mac <redacted>
dns: manager SystemdResolvedStub; resolv.conf 127.0.0.53; upstream behind stub: 8.8.8.8, 8.8.4.4, 192.168.x.1
per-process bandwidth: <unsupported: needs eBPF/cgroup accounting or packet capture (privileged); /proc/<pid>/io mixes file I/O>
```

## Gaps (honest list)
- Per-process bandwidth is `Unsupported` with a stated reason. There is no unprivileged source, and nothing is fabricated. Per-interface rates are available through `NetMonitor`.
- Traceroute-like TTL probing was not implemented. The assignment made it optional. Route changes are detected by comparing the route table and gateway MAC periodically.
- No test reaches the internet or the real gateway. The unprivileged ICMP loopback test is skipped (it runs only if `ping_group_range` permits). On this machine the TCP fallback path is covered by tests.
- `resolvectl` and `iw` are exercised only through scripted output in tests, not against real tools.

## Requests for hypsicare-core
None.

## Dependencies (all in crates/hypsicare-net/Cargo.toml, all GPL-3-compatible)
- Workspace entries: serde, serde_json, thiserror, tracing, rustix (event and process features), tempfile (dev), proptest (dev).
- `socket2` 0.6.5: MIT OR Apache-2.0.
- `rustls` 0.23.48 (ring provider, std, tls12): Apache-2.0 OR ISC OR MIT.
- `rustls-native-certs` 0.8.5: Apache-2.0 OR ISC OR MIT.
- `rcgen` 0.14.10 (dev only): MIT OR Apache-2.0.

## Final checks
- `cargo fmt -p hypsicare-net --check`: clean.
- `cargo clippy -p hypsicare-net --all-targets -- -D warnings`: clean.
- `cargo test -p hypsicare-net`, run twice with identical results both times: 115 unit tests plus 3 proptest integration tests (tests/parsers.rs), 118 in total, 0 failed, 0 ignored. The unit tests take about 4 s overall and the integration tests about 1 s. There were no flakes.
- `cargo doc -p hypsicare-net --no-deps`: 0 warnings.
- Nothing committed.