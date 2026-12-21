## hypsicare-net: review response

Final state: `cargo fmt -p hypsicare-net --check` is clean and `cargo clippy -p hypsicare-net --all-targets -- -D warnings` is clean. `cargo test -p hypsicare-net` is green twice in a row: 155 lib tests and 3 integration tests in `tests/parsers.rs`, up from 115+3 at resume. The slowest lib test takes about 6 s. All the new network tests use 127.0.0.1 or `::1` only, plus fake IPv6 link-local addresses on a nonexistent interface index that send nothing. I did not touch anything outside `crates/hypsicare-net/`, and I did not commit. I did not verify the new conclusion-logic tests against the old code (they fail on the old logic by construction, not by experiment).

### Findings

1. **No gateway probed gives "No fault observed" or "minor loss": fixed.**
   - `conclude.rs` now has a `gw_unknown` state (no gateway series, or zero probes sent). The DNS, partial-DNS, upstream and destination-service branches accept `gw_ok || gw_unknown`.
   - With an unknown gateway the confidence is Suspected or Uncertain, and the summary says "The gateway could not be probed...".
   - Total loss to the destination now gives Severity Error.
   - `minor_loss` only fires for loss between 1% and 5%.
   - A new `net.guided.fault_unclassified` finding is the last resort, so a failing target never falls through to `no_fault_observed`.
   - Tests: `total_dns_failure_without_a_probed_gateway_is_not_no_fault`, `total_loss_to_the_destination_without_a_gateway_is_upstream_not_minor_loss`, `partial_dns_failure_without_a_gateway_is_suspected`, `failing_targets_never_fall_through_to_no_fault`.
   - Correction to the first draft of this fix: a failed destination DNS stage with no queryable resolver gave a false `net.guided.dns` fault and `VerifiedErrors`. It now gives `net.guided.dns_not_probed` (Uncertain), which is not counted as a fault.

2. **IPv6 link-local scope lost: fixed.**
   - `ResolvConf.scopes` and `DnsConfig.scopes` keep the `%iface` suffix. They are `#[serde(default)]`, and a test shows old snapshot JSON still loads.
   - `parse_resolvectl_dns_scoped` takes the scope from the `%x` suffix or from the `Link N (name)` header.
   - `DnsConfig::probe_socket_addrs(root, port)` builds a `SocketAddrV6` with the scope id from `/sys/class/net/<if>/ifindex`. A link-local server with no resolvable interface goes into `ScopedTargets.skipped`, and `GuidedReport.dns_notes` records why.
   - `RouteTable::gateway_target` uses the default route's interface, or the new `gateway_iface` override, to find the scope id.
   - `make_prober_scoped`, `IcmpProber::new_scoped` and `TcpProber::new_scoped` carry that id. A link-local target with scope 0 is refused as `Unsupported` instead of being probed and reported as down.
   - `NetMonitor` and the throughput test use the same helpers.
   - Tests: `link_local_resolvers_keep_their_scope_and_get_a_scope_id`, `resolvectl_link_line_provides_the_scope`, `ipv6_link_local_gateway_keeps_its_interface_scope`, `link_local_ipv6_without_a_scope_is_refused_not_probed`, `scoped_link_local_tcp_probe_reaches_the_kernel_with_its_scope`, `ipv6_link_local_gateway_without_a_known_interface_is_not_probed_and_not_blamed`, `ipv6_link_local_gateway_probe_carries_the_scope_to_the_socket`, `ipv6_link_local_resolvers_are_queried_with_their_scope_or_skipped_with_a_reason`, `unscoped_link_local_resolver_is_not_probed_and_never_a_dns_failure_period`, `queries_work_over_the_ipv6_loopback`, `ipv6_loopback_is_probed_over_real_sockets`.

3. **Responsiveness hides loss under load: fixed.**
   - `compute_responsiveness` keeps any loaded series that sent probes, including one that lost all of them.
   - The basis stays the destination whenever it has an idle baseline and loaded probes.
   - Loss is the maximum over all loaded phases and both targets. A phase where every probe was lost grades Poor and is listed in the new `lost_all_phases`.
   - In that case `loaded_p50_ms` is the 1000 ms probe timeout, a documented lower bound.
   - Tests: `total_loss_of_the_destination_under_load_is_poor_not_hidden_behind_the_gateway`, `loss_in_the_phase_that_is_not_slowest_still_grades_the_run`, `destination_blackout_under_load_through_the_whole_test`.

4. **Gateway that ignores probes blamed as local link: fixed.**
   - `ResolverReport.via_gateway` is set when `RouteTable::reaches_via_gateway` says the resolver is non-loopback, a default gateway exists, and no connected route covers its address.
   - A clean answer from such a resolver counts as proof that traffic crosses the gateway. The finding is then `gateway_probe_loss_only` (Uncertain, Notice), with the filtered-TCP-port caveat in its text.
   - A failed TCP connect stage still blocks that downgrade. I did not change the `gateway_tcp_port` default of 80.
   - Tests: `a_gateway_that_ignores_probes_is_not_blamed_while_an_offlink_resolver_answers` (an on-link resolver still gives `local_link`), `only_routes_through_the_gateway_count_as_via_gateway`.

5. **Verdict `CompletedNoErrors` despite a verified fault: fixed, with a caveat.**
   - Guided test: `conclude::fault_findings` selects Verified or Suspected findings of Warning severity or worse. If there are any, the verdict is `VerifiedErrors { count }`, `sink.mismatch` is called for each, and `TestResult.mismatches` is filled.
   - The final `TestProgress.errors` carries the count.
   - `time_to_first_error` is the earliest outage start, or `None` when the fault is not a timed outage.
   - Throughput test: a configured direction that fails while the other works, or a download that closes early, gives `VerifiedErrors`, with mismatches and `progress.errors` set.
   - Tests: `a_verified_fault_is_never_reported_as_completed_without_errors`, `one_failed_direction_is_not_a_clean_pass`. The shared `run` helper in `guided.rs` also checks that verdict, sink mismatches, result mismatches and final progress errors always agree.
   - Caveat: ARCHITECTURE §3 documents `VerifiedErrors` as a deterministic mismatch against a known answer. A network fault is not that, and the count includes Suspected findings (the mismatch detail carries the confidence label). I kept the mapping as the least-bad option. See the core request below.

6. **HTTP 5xx reported as "No fault observed": fixed.**
   - A 5xx gives `net.guided.destination_http_error` (Verified, Warning).
   - A 4xx other than 405 gives an additional Notice, `net.guided.destination_http_client_error`.
   - Tests: `http_server_errors_are_a_destination_service_finding`, `http_5xx_from_the_destination_is_reported`.

7. **NXDOMAIN reported as a resolver outage: fixed.**
   - When the DNS stage failed with NxDomain or NoData and the resolvers themselves answered, the finding is `net.guided.destination_name_not_found` (Verified, Warning).
   - Tests: `a_misspelled_destination_is_not_a_resolver_outage`, `a_misspelled_destination_is_reported_as_such_end_to_end`.

8. **Truncated download reported as Completed: fixed.**
   - New `StopReason::ConnectionClosedEarly` covers EOF before `Content-Length` is reached, or a chunked body without its terminating chunk.
   - `http::ChunkedDecoder` counts only payload bytes, so chunk framing no longer inflates the byte count. `ResponseHead.chunked` is new.
   - Tests: `chunked_decoder_counts_payload_not_framing_and_detects_truncation`, two proptests (split-invariance and never-panics), `chunked_framing_bytes_are_not_counted_and_truncation_is_detected`, `a_download_the_server_cuts_short_is_not_a_clean_completion` (through the new TCP proxy).

9. **NetMonitor misses a disappearing or re-created interface: fixed.**
   - A name that vanishes gives a Warning event tagged `NetLinkDown` and is removed from `prev`.
   - A name that returns gives a Warning tagged `DriverReset`.
   - Backwards `carrier_changes`, `rx_bytes` or `tx_bytes` between two samples gives a "re-created" event tagged `DriverReset`.
   - A hot-plugged interface after the first sample gives a Notice.
   - Tests: `a_vanishing_and_returning_interface_leaves_events`, `re_creation_between_two_samples_is_detected_from_backwards_counters`, `hot_plugged_interfaces_are_announced_after_the_first_sample`.

10. **Socket owner `NotPresent` under hidepid: fixed.**
    - `read_connections_as(root, our_uid)` returns `PermissionDenied` when no readable process holds the socket, `c.uid != our_uid` and the caller is not root. `read_connections` uses the real uid.
    - Test: `other_users_sockets_are_permission_denied_even_when_pids_are_hidden`.

11. **`thin()` cap and doc: fixed.**
    - It now keeps at most 1500 samples, by priority: first and last sample plus both edges of every run of 3 or more lost probes, then isolated losses, then evenly spaced samples. A tier that does not fit is spread over the whole run, so late outages survive.
    - Test: `thinning_keeps_the_cap_and_late_outage_edges`.

### Spec gaps

- **Test harness.**
  - Added `LossyTcpProxy` (delay, truncation after N bytes, reset every Nth connection, blackhole).
  - Added `StallableListener`, which saturates the accept queue so the kernel drops SYNs and produces a real connect timeout.
  - The UDP proxy gained a `jitter_ms` knob, and `FakeDns` can listen on `::1`.
  - Delay, jitter and outage are now tested over real sockets: `delay_jitter_and_outage_over_real_sockets`, `real_connect_timeouts_form_one_outage_interval`, `tcp_proxy_delay_and_stall_are_localised_to_the_right_stage`.
- **Conclusion logic without a gateway, and HTTP status.** Fixed, see findings 1, 6 and 7.
- **IPv6.** Fixed (finding 2). Real `::1` sockets are exercised for TCP, DNS and ICMP; tests skip when the host has no `::1`. Real link-local traffic is not testable offline, so scope handling is tested at the socket-address level and by checking the kernel error is not `EINVAL`.
- **Traceroute-style TTL probing: deferred, not implemented.** It could be done unprivileged on Linux with `IP_RECVERR`/`MSG_ERRQUEUE`. User-visible effect: an ISP, transit or destination fault cannot be told apart beyond "upstream or destination". Per-process bandwidth stays `Unsupported` with its reason.

### API overview (current)

- `snapshot`: `NetworkSnapshot` reads interfaces, Wi-Fi, routes, gateway and gateway MAC, DNS, and optionally sockets, read-only in one call.
- `iface`: `read_interfaces` returns `InterfaceInfo` (type, `OperState`, carrier, `carrier_changes`, speed, duplex, MTU, MAC, driver, addresses, counters).
- `wifi`: `iw` parsing with a `/proc/net/wireless` fallback; an absent tool gives `ServiceAbsent`.
- `routes`:
  - `RouteTable::{read, default_gateways, default_gateway, gateway_target, reaches_via_gateway, fingerprint}`.
  - `DefaultGateway`, `GatewayTarget { address, iface, scope_id }`.
  - `parse_proc_net_route`, `parse_proc_net_ipv6_route`, `parse_proc_net_arp`, `gateway_mac`, `connected_route_iface`.
  - `RouteWatcher::poll` returns `RouteChange`.
- `dnsconf`:
  - `parse_resolv_conf` returns `ResolvConf { nameservers, scopes, search, options }`.
  - `read_dns_config` returns `DnsConfig { resolv_conf, manager, upstream, scopes }`.
  - `DnsConfig::{probe_targets, probe_socket_addrs, only_local_stub}`, `ScopedTargets`.
  - `parse_resolvectl_dns`, `parse_resolvectl_dns_scoped`.
- `conns`: `read_connections`, `read_connections_as(root, uid)`, `Connection`, `process_bandwidth` (always `Unsupported`).
- `dns`: `query_udp(SocketAddr, name, RecordType, timeout, cancel)`, `resolve_host`, `DnsOutcome`, `DnsQueryResult`.
- `probe`:
  - `Prober` trait, `IcmpProber::{new, new_scoped}`, `TcpProber::{new, new_scoped}`, `ScriptedProber`.
  - `make_prober`, `make_prober_scoped`, `icmp_permitted`, `run_probe_series`, `ProbeMethod`, `ProbeMethodUsed`.
- `stats`: `summarize` returns `LatencySummary`; `find_outages` returns `Outage` intervals. They compute loss, percentiles and RFC 3550 jitter.
- `http`:
  - `Url`, `build_request`, `parse_response_head` returning `ResponseHead { status, content_length, header_count, chunked }`.
  - `ChunkedDecoder` is new.
- `tls`: `TrustConfig` and the rustls handshake inspection (`TlsInfo`).
- `stages`: `run_stages` returns `StageReport` (DNS, TCP, TLS, first byte, `http_status`, `failed_stage`).
- `guided`:
  - `NetGuidedTest` and `GuidedConfig` (new `gateway_iface`).
  - `GuidedReport`, `ProbeRun`, `ResolverReport` (new `via_gateway`), `ProberFactory`, `ProbeRole`.
  - `compact_json()` on the report.
- `conclude`: `conclude(&GuidedReport)` returns `Vec<Finding>`, plus `fault_findings(&[Finding])` and the threshold constants.
- `throughput`:
  - `NetThroughputTest`, `ThroughputConfig`, `ThroughputReport`, `DirectionResult`.
  - `StopReason` (new `ConnectionClosedEarly`), `Responsiveness` (new `lost_all_phases`), `Grade`, `rates_from_marks`.
- `monitor`: `NetMonitor::{new, with_config, sample, sample_with_cancel, drain_events, metric_descs}`; `MonitorConfig` has new `gateway_iface`.
- `correlate`: correlation helper; dropout windows plus events and load samples return `Evidence`.

**New finding ids:** `net.guided.destination_name_not_found`, `net.guided.destination_http_error`, `net.guided.destination_http_client_error`, `net.guided.dns_not_probed`, `net.guided.fault_unclassified`.

### API changes

- **Additive:** `make_prober_scoped`, `IcmpProber::new_scoped`, `TcpProber::new_scoped`, `RouteTable::{gateway_target, reaches_via_gateway}`, `GatewayTarget`, `DnsConfig::probe_socket_addrs`, `ScopedTargets`, `parse_resolvectl_dns_scoped`, `ChunkedDecoder`, `read_connections_as`, `fault_findings`.
- **Possibly breaking for downstream code:**
  - New enum variant `StopReason::ConnectionClosedEarly` breaks exhaustive matches.
  - New pub fields break struct literals: `GuidedConfig.gateway_iface`, `MonitorConfig.gateway_iface`, `ResolvConf.scopes`, `DnsConfig.scopes`, `ResponseHead.chunked`, `ResolverReport.via_gateway`, `Responsiveness.lost_all_phases`. The serialised ones default when absent, so old JSON still loads.
  - Verdict semantics changed: both tests can now return `VerifiedErrors`.
  - `GuidedConfig.gateway` and the `NetMonitor` gateway selection still take an `IpAddr`. A link-local override with no known interface is refused rather than probed.

### Known limitations

- Per-process bandwidth is `Unsupported`.
- A single destination cannot separate ISP, transit and destination faults.
- IPv6 gateway MAC changes are not observable without netlink.
- Probe series use a fixed schedule, so a burst of probes follows a long timeout. This is documented behaviour, unchanged.
- The mapping of Suspected findings onto `VerifiedErrors` is a stopgap (finding 5).

### Requests for hypsicare-core

- Add a verdict such as "completed, problems suspected / detected" for diagnostic tests whose findings are not deterministic known-answer mismatches. The net tests would use it instead of `VerifiedErrors`.
- Optionally let `TestResult` carry structured findings. Today the net tests put the full report in `notes` as `net.guided.report=...`.

### netinfo example (read-only, no packets sent, redacted)

```
== interfaces ==
enp4s0  Ethernet oper=Up carrier=true reconnects=2 speed=1000 Mbit/s duplex=full mtu=1500 driver=r8169
        mac=xx:xx:xx:xx:xx:xx rx=6.7e9 B tx=2.8e8 B rx_err=0 tx_err=0 rx_drop=0 tx_drop=0
        fe80::xxxx:xxxx:xxxx:xxxx/64 link (IfInet6)
        192.168.x.x/24 (FibTrieInferred)
lo      Loopback ... mtu=65536 driver=<not present: virtual device>  ::1/128, 127.0.0.1/8
== wifi ==  <not present: no wireless interface>
== routes ==
IPv4: 0.0.0.0/0 via 192.168.x.1 dev enp4s0 metric 100 ; 192.168.x.0/24 on-link
IPv6: 6 routes (fe80::/64 on-link dev enp4s0, ::1/128 lo, ff00::/8, ...)
default gateway: 192.168.x.1 via enp4s0 (metric 100), mac xx:xx:xx:xx:xx:xx
== dns ==
manager: SystemdResolvedStub ; resolv.conf nameservers: 127.0.0.53
upstream behind stub: 8.8.8.8, 8.8.4.4, 192.168.x.1
per-process bandwidth: <unsupported: ... needs eBPF/cgroup accounting or packet capture (privileged) ...>
```

Sibling crates show many modified files in `git status`. Those are other engineers' concurrent work, not mine.