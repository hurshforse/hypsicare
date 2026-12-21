//! `hypsicare-net`: network health, the guided test, throughput, connection stages and the monitor.
//!
//! Everything here follows the contract in `docs/ARCHITECTURE.md`: measurements are
//! [`Reading`](hypsicare_core::Reading)s (missing data is `Unavailable`, never `0`), kernel state is read through
//! a [`SysRoot`](hypsicare_core::SysRoot) so tests use fixture trees, external tools (`iw`, `resolvectl`) go
//! through a [`CommandRunner`](hypsicare_core::CommandRunner), and every long operation polls a
//! [`CancelToken`](hypsicare_core::CancelToken) at least every 100 ms. No packet contents are ever captured, no
//! root is needed, and no built-in public endpoint exists: the only hosts ever contacted are the user's own
//! gateway and configured resolvers, plus destinations/endpoints the user explicitly supplies.
//!
//! # Module map
//!
//! | module | contents |
//! |---|---|
//! | [`snapshot`] | [`snapshot::NetworkSnapshot`]: interfaces, Wi-Fi, routes, gateway, DNS, sockets in one read-only call |
//! | [`iface`] | interface inventory (type, operstate, carrier, reconnect counter, speed, duplex, MTU, MAC, driver, addresses, counters) |
//! | [`wifi`] | SSID/BSSID/signal/bitrate/channel from `iw`, `/proc/net/wireless` fallback |
//! | [`routes`] | IPv4/IPv6 routes, default gateway, ARP, [`routes::RouteWatcher`] |
//! | [`dnsconf`] | resolv.conf, systemd-resolved stub awareness, `resolvectl` |
//! | [`conns`] | TCP/UDP sockets with owning process; honest `Unsupported` for per-process bandwidth |
//! | [`dns`] | minimal hardened UDP DNS client |
//! | [`probe`] | unprivileged ICMP echo with TCP-connect fallback, probe series |
//! | [`stats`] | loss, percentiles, RFC 3550 jitter, outage detection |
//! | [`http`], [`tls`], [`stages`] | URL/HTTP helpers, rustls handshake inspection, DNS -> TCP -> TLS -> first byte stages |
//! | [`guided`], [`conclude`] | [`guided::NetGuidedTest`] and the localisation logic producing findings |
//! | [`throughput`] | [`throughput::NetThroughputTest`] (download/upload + responsiveness under load) |
//! | [`monitor`], [`correlate`] | opt-in [`monitor::NetMonitor`] for the recorder; dropout correlation helper |

#![forbid(unsafe_code)]

pub mod conclude;
pub mod conns;
pub mod correlate;
pub mod dns;
pub mod dnsconf;
pub mod guided;
pub mod http;
pub mod iface;
pub mod monitor;
mod netio;
pub mod probe;
pub mod routes;
pub mod snapshot;
pub mod stages;
pub mod stats;
pub mod throughput;
pub mod tls;
mod util;
pub mod wifi;

#[cfg(test)]
mod testkit;

pub use guided::{GuidedConfig, GuidedReport, NetGuidedTest};
pub use monitor::{MonitorConfig, NetMonitor};
pub use snapshot::NetworkSnapshot;
pub use throughput::{NetThroughputTest, ThroughputConfig, ThroughputReport};
