//! One-call read-only inventory of the machine's network state for the GUI and the recorder's snapshots.
//! Sends no packets.

use crate::conns::{Connection, ProcessBandwidth, process_bandwidth, read_connections};
use crate::dnsconf::{DnsConfig, read_dns_config};
use crate::iface::{InterfaceInfo, read_interfaces};
use crate::routes::{DefaultGateway, RouteTable, gateway_mac};
use crate::wifi::{WifiInfo, read_wifi};
use hypsicare_core::{CommandRunner, Reading, SysRoot, Timestamp};
use serde::{Deserialize, Serialize};

/// Everything readable about the network without sending a packet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkSnapshot {
    /// When it was taken.
    pub taken: Timestamp,
    /// Interfaces with state, speed, addresses and counters.
    pub interfaces: Reading<Vec<InterfaceInfo>>,
    /// Wi-Fi link details per wireless interface.
    pub wifi: Reading<Vec<WifiInfo>>,
    /// Routing tables (IPv4 and IPv6).
    pub routes: RouteTable,
    /// Preferred default gateway.
    pub default_gateway: Reading<DefaultGateway>,
    /// Hardware address of the default gateway (IPv4 only).
    pub gateway_mac: Reading<String>,
    /// DNS configuration (stub-aware).
    pub dns: DnsConfig,
    /// Local sockets with owners (`None` when not requested).
    pub connections: Option<Reading<Vec<Connection>>>,
    /// Per-process bandwidth: `Unsupported` with the reason (see [`process_bandwidth`]).
    pub process_bandwidth: Reading<Vec<ProcessBandwidth>>,
}

impl NetworkSnapshot {
    /// Reads the snapshot. `include_connections` scans `/proc/*/fd`, which is the only moderately expensive part.
    #[must_use]
    pub fn read(root: &SysRoot, runner: &dyn CommandRunner, include_connections: bool) -> Self {
        let routes = RouteTable::read(root);
        let default_gateway = routes.default_gateway();
        let gateway_mac = match default_gateway.value() {
            Some(g) => gateway_mac(root, g.address, &g.iface),
            None => Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "no default gateway"),
        };
        Self {
            taken: Timestamp::now(),
            interfaces: read_interfaces(root),
            wifi: read_wifi(root, runner),
            routes,
            default_gateway,
            gateway_mac,
            dns: read_dns_config(root, Some(runner)),
            connections: include_connections.then(|| read_connections(root)),
            process_bandwidth: process_bandwidth(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    #[test]
    fn empty_machine_yields_unavailable_everywhere_not_empty_success() {
        let d = tempfile::tempdir().unwrap();
        let runner = ScriptedCommandRunner::new();
        runner.absent("iw");
        runner.absent("resolvectl");
        let s = NetworkSnapshot::read(&SysRoot::new(d.path()), &runner, true);
        assert!(s.interfaces.is_unavailable() && s.wifi.is_unavailable() && s.default_gateway.is_unavailable());
        assert!(s.gateway_mac.is_unavailable() && s.dns.resolv_conf.is_unavailable());
        assert!(s.connections.as_ref().unwrap().is_unavailable());
        assert!(s.process_bandwidth.is_unavailable());
        let json = serde_json::to_string(&s).unwrap();
        let back: NetworkSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back.interfaces, s.interfaces);
    }

    #[test]
    fn connections_are_opt_in() {
        let d = tempfile::tempdir().unwrap();
        let s = NetworkSnapshot::read(&SysRoot::new(d.path()), &ScriptedCommandRunner::new(), false);
        assert!(s.connections.is_none());
    }
}
