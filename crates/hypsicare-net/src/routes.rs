//! Routing tables, default-gateway detection, the neighbour (ARP) table and route-change comparison.
//!
//! Sources: `/proc/net/route` (IPv4 main table), `/proc/net/ipv6_route`, `/proc/net/arp` (IPv4 neighbours).
//! IPv6 neighbour MACs need netlink and are not read (documented limitation, never faked).

use crate::util::{counted, fmt_mac, hex_bytes, ip_in_net, ipv4_from_proc_hex, ipv6_from_hex, is_mac, mask_prefix_len};
use hypsicare_core::{Missing, Reading, SysRoot};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// `RTF_UP` route flag.
const RTF_UP: u32 = 0x0001;
/// `RTF_GATEWAY` route flag.
const RTF_GATEWAY: u32 = 0x0002;
/// `RTF_REJECT` route flag (blackhole/unreachable entries).
const RTF_REJECT: u32 = 0x0200;

/// One routing table entry (either family).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Route {
    /// Outgoing interface name.
    pub iface: String,
    /// Destination network address.
    pub destination: IpAddr,
    /// Destination prefix length.
    pub prefix_len: u8,
    /// Next-hop gateway; `None` for on-link (connected) routes.
    pub gateway: Option<IpAddr>,
    /// Route metric (lower is preferred).
    pub metric: u32,
    /// Raw kernel `RTF_*` flags.
    pub flags: u32,
}

impl Route {
    /// `true` for a default route (prefix length 0) that is up and has a gateway.
    #[must_use]
    pub fn is_default_gateway(&self) -> bool {
        self.prefix_len == 0 && self.gateway.is_some() && self.flags & RTF_UP != 0 && self.flags & RTF_REJECT == 0
    }
}

/// Both routing tables plus where they came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteTable {
    /// IPv4 main-table routes.
    pub v4: Reading<Vec<Route>>,
    /// IPv6 routes.
    pub v6: Reading<Vec<Route>>,
}

/// A default gateway with the interface it is reached through.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DefaultGateway {
    /// Gateway address.
    pub address: IpAddr,
    /// Interface the default route uses.
    pub iface: String,
    /// Route metric.
    pub metric: u32,
}

/// A gateway address resolved to something that can be probed: the address, the interface it is reached through
/// and the IPv6 scope id (interface index, 0 when unknown or not needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayTarget {
    /// Gateway address.
    pub address: IpAddr,
    /// Interface name when known.
    pub iface: Option<String>,
    /// Interface index for IPv6 scoping (0 when unknown).
    pub scope_id: u32,
}

impl RouteTable {
    /// Resolves the gateway to probe: `override_addr` (with an optional interface name) when given, else the
    /// preferred default gateway. The interface index is looked up under `root` so IPv6 link-local gateways, which
    /// cannot be reached without a scope, keep it.
    #[must_use]
    pub fn gateway_target(
        &self,
        root: &SysRoot,
        override_addr: Option<IpAddr>,
        override_iface: Option<&str>,
    ) -> Reading<GatewayTarget> {
        let (address, iface) = match override_addr {
            Some(a) => {
                let iface = override_iface
                    .map(str::to_string)
                    .or_else(|| self.default_gateways().into_iter().find(|g| g.address == a).map(|g| g.iface));
                (a, iface)
            }
            None => match self.default_gateway() {
                Reading::Value(g) => (g.address, Some(g.iface)),
                Reading::Unavailable(m) => return Reading::Unavailable(m),
            },
        };
        let scope_id = iface.as_deref().and_then(|i| crate::util::ifindex(root, i)).unwrap_or(0);
        Reading::Value(GatewayTarget { address, iface, scope_id })
    }

    /// Reads `/proc/net/route` and `/proc/net/ipv6_route` below `root`.
    #[must_use]
    pub fn read(root: &SysRoot) -> Self {
        Self {
            v4: root.read_to_string("/proc/net/route").map(|t| parse_proc_net_route(&t)),
            v6: root.read_to_string("/proc/net/ipv6_route").map(|t| parse_proc_net_ipv6_route(&t)),
        }
    }

    /// All usable default gateways, best (lowest metric) first. IPv4 precedes IPv6 on ties.
    #[must_use]
    pub fn default_gateways(&self) -> Vec<DefaultGateway> {
        let mut out: Vec<DefaultGateway> = self
            .v4
            .value()
            .into_iter()
            .chain(self.v6.value())
            .flatten()
            .filter(|r| r.is_default_gateway())
            .filter_map(|r| {
                // An IPv6 default route with an unspecified gateway is an on-link default; not a gateway address.
                let g = r.gateway?;
                (!g.is_unspecified()).then(|| DefaultGateway { address: g, iface: r.iface.clone(), metric: r.metric })
            })
            .collect();
        out.sort_by_key(|g| (g.metric, g.address.is_ipv6()));
        out
    }

    /// The preferred default gateway, or why there is none.
    #[must_use]
    pub fn default_gateway(&self) -> Reading<DefaultGateway> {
        match self.default_gateways().into_iter().next() {
            Some(g) => Reading::Value(g),
            None => match (&self.v4, &self.v6) {
                (Reading::Unavailable(a), Reading::Unavailable(_)) => Reading::Unavailable(a.clone()),
                _ => Reading::Unavailable(Missing::not_present("no default route")),
            },
        }
    }

    /// `true` when traffic to `ip` leaves through a default gateway: `ip` is not loopback, a default gateway exists
    /// and no connected (on-link) route covers it. `false` when that cannot be established (including an
    /// unreadable route table).
    #[must_use]
    pub fn reaches_via_gateway(&self, ip: IpAddr) -> bool {
        if ip.is_loopback() || ip.is_unspecified() || self.default_gateways().is_empty() {
            return false;
        }
        let all: Vec<Route> = self.v4.value().into_iter().chain(self.v6.value()).flatten().cloned().collect();
        connected_route_iface(&all, ip).is_none()
    }

    /// A stable, order-independent snapshot used to detect changes during a test.
    #[must_use]
    pub fn fingerprint(&self) -> Vec<Route> {
        let mut all: Vec<Route> = self.v4.value().into_iter().chain(self.v6.value()).flatten().cloned().collect();
        all.sort_by(|a, b| {
            (a.iface.as_str(), a.destination, a.prefix_len, a.metric, a.gateway).cmp(&(
                b.iface.as_str(),
                b.destination,
                b.prefix_len,
                b.metric,
                b.gateway,
            ))
        });
        all
    }
}

/// Parses `/proc/net/route`. Malformed lines are skipped, never turned into zero routes.
#[must_use]
pub fn parse_proc_net_route(text: &str) -> Vec<Route> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 {
            continue;
        }
        let (Some(dest), Some(gw), Some(mask)) =
            (ipv4_from_proc_hex(f[1]), ipv4_from_proc_hex(f[2]), ipv4_from_proc_hex(f[7]))
        else {
            continue;
        };
        let (Ok(flags), Ok(metric)) = (u32::from_str_radix(f[3], 16), f[6].parse::<u32>()) else {
            continue;
        };
        let Some(prefix_len) = mask_prefix_len(mask) else { continue };
        let gateway = (flags & RTF_GATEWAY != 0 && gw != Ipv4Addr::UNSPECIFIED).then_some(IpAddr::V4(gw));
        out.push(Route { iface: f[0].to_string(), destination: IpAddr::V4(dest), prefix_len, gateway, metric, flags });
    }
    out
}

/// Parses `/proc/net/ipv6_route` (hex fields: dest, dest_prefix, src, src_prefix, next_hop, metric, refcnt, use, flags, iface).
#[must_use]
pub fn parse_proc_net_ipv6_route(text: &str) -> Vec<Route> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let (Some(dest), Some(next_hop)) = (ipv6_from_hex(f[0]), ipv6_from_hex(f[4])) else { continue };
        let (Ok(prefix_len), Ok(metric), Ok(flags)) =
            (u8::from_str_radix(f[1], 16), u32::from_str_radix(f[5], 16), u32::from_str_radix(f[8], 16))
        else {
            continue;
        };
        if prefix_len > 128 {
            continue;
        }
        let gateway = (flags & RTF_GATEWAY != 0 && next_hop != Ipv6Addr::UNSPECIFIED).then_some(IpAddr::V6(next_hop));
        out.push(Route { iface: f[9].to_string(), destination: IpAddr::V6(dest), prefix_len, gateway, metric, flags });
    }
    out
}

/// One neighbour-table entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Neighbour {
    /// Neighbour IPv4 address.
    pub ip: Ipv4Addr,
    /// Hardware address, lowercase colon form.
    pub mac: String,
    /// Interface name.
    pub iface: String,
    /// Raw ARP flags (`0x2` is a complete entry).
    pub flags: u32,
}

/// Parses `/proc/net/arp`. Incomplete entries (all-zero MAC or flag 0) are dropped: they carry no MAC.
#[must_use]
pub fn parse_proc_net_arp(text: &str) -> Vec<Neighbour> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 {
            continue;
        }
        let Ok(ip) = f[0].parse::<Ipv4Addr>() else { continue };
        let Some(flags) = f[2].strip_prefix("0x").and_then(|h| u32::from_str_radix(h, 16).ok()) else { continue };
        let mac = f[3].to_ascii_lowercase();
        if !is_mac(&mac)
            || flags & 0x2 == 0
            || hex_bytes(&mac.replace(':', "")).is_some_and(|b| b.iter().all(|x| *x == 0))
        {
            continue;
        }
        out.push(Neighbour {
            ip,
            mac: fmt_mac(&hex_bytes(&mac.replace(':', "")).unwrap_or_default()),
            iface: f[5].to_string(),
            flags,
        });
    }
    out
}

/// Looks up the hardware address of an IPv4 `gateway` on `iface` in `/proc/net/arp`.
///
/// IPv6 gateways yield `Unsupported` (neighbour discovery state needs netlink); a missing entry yields `NotPresent`.
#[must_use]
pub fn gateway_mac(root: &SysRoot, gateway: IpAddr, iface: &str) -> Reading<String> {
    let IpAddr::V4(v4) = gateway else {
        return Reading::missing_with(
            hypsicare_core::Unavailable::Unsupported,
            "IPv6 neighbour MACs are not exposed in /proc (needs netlink)",
        );
    };
    root.read_to_string("/proc/net/arp").and_then(|t| {
        match parse_proc_net_arp(&t).into_iter().find(|n| n.ip == v4 && n.iface == iface) {
            Some(n) => Reading::Value(n.mac),
            None => Reading::missing_with(hypsicare_core::Unavailable::NotPresent, "gateway not in the ARP table"),
        }
    })
}

/// Which connected route (if any) contains `ip`: used to attribute addresses to interfaces.
#[must_use]
pub fn connected_route_iface(routes: &[Route], ip: IpAddr) -> Option<&str> {
    routes
        .iter()
        .filter(|r| r.gateway.is_none() && r.prefix_len > 0 && ip_in_net(ip, r.destination, r.prefix_len))
        .max_by_key(|r| r.prefix_len)
        .map(|r| r.iface.as_str())
}

/// What changed between two routing snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteChangeKind {
    /// The default gateway address or interface changed (or appeared/disappeared).
    DefaultGatewayChanged,
    /// The gateway's MAC address changed (a different device answers for the same IP).
    GatewayMacChanged,
    /// Some non-default route was added or removed.
    RoutesChanged,
}

/// A change observed while a test or monitor was running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteChange {
    /// Milliseconds since the start of the observation.
    pub at_ms: u64,
    /// Category.
    pub kind: RouteChangeKind,
    /// Human-readable detail (interface names and addresses; no secrets).
    pub detail: String,
}

/// Remembers a baseline routing state and reports differences on each [`RouteWatcher::poll`].
#[derive(Debug)]
pub struct RouteWatcher {
    root: SysRoot,
    start: std::time::Instant,
    last_routes: Vec<Route>,
    last_gateway: Option<DefaultGateway>,
    last_mac: Option<String>,
}

impl RouteWatcher {
    /// Takes the baseline now.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        let table = RouteTable::read(root);
        let gw = table.default_gateway().into_value();
        let mac = gw.as_ref().and_then(|g| gateway_mac(root, g.address, &g.iface).into_value());
        Self {
            root: root.clone(),
            start: std::time::Instant::now(),
            last_routes: table.fingerprint(),
            last_gateway: gw,
            last_mac: mac,
        }
    }

    /// Re-reads the tables and returns what changed since the previous poll (empty if nothing).
    pub fn poll(&mut self) -> Vec<RouteChange> {
        let at_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let table = RouteTable::read(&self.root);
        if table.v4.is_unavailable() && table.v6.is_unavailable() {
            // Cannot observe: report nothing rather than a bogus "all routes vanished".
            return Vec::new();
        }
        let mut out = Vec::new();
        let gw = table.default_gateway().into_value();
        if gw != self.last_gateway {
            let fmt = |g: &Option<DefaultGateway>| {
                g.as_ref().map_or_else(|| "none".to_string(), |g| format!("{} via {}", g.address, g.iface))
            };
            out.push(RouteChange {
                at_ms,
                kind: RouteChangeKind::DefaultGatewayChanged,
                detail: format!("default gateway {} -> {}", fmt(&self.last_gateway), fmt(&gw)),
            });
        }
        let mac = gw.as_ref().and_then(|g| gateway_mac(&self.root, g.address, &g.iface).into_value());
        if gw == self.last_gateway && mac.is_some() && self.last_mac.is_some() && mac != self.last_mac {
            out.push(RouteChange {
                at_ms,
                kind: RouteChangeKind::GatewayMacChanged,
                detail: format!(
                    "gateway MAC {} -> {}",
                    self.last_mac.as_deref().unwrap_or("?"),
                    mac.as_deref().unwrap_or("?")
                ),
            });
        }
        let routes = table.fingerprint();
        if routes != self.last_routes {
            let added = routes.iter().filter(|r| !self.last_routes.contains(r)).count();
            let removed = self.last_routes.iter().filter(|r| !routes.contains(r)).count();
            // A pure default-route swap is already reported above; only add this when other entries moved.
            let non_default = |r: &&Route| r.prefix_len != 0;
            let a = routes.iter().filter(|r| !self.last_routes.contains(r)).filter(non_default).count();
            let d = self.last_routes.iter().filter(|r| !routes.contains(r)).filter(non_default).count();
            if a + d > 0 {
                out.push(RouteChange {
                    at_ms,
                    kind: RouteChangeKind::RoutesChanged,
                    detail: format!("{} added, {removed} removed", counted(added as u64, "route", "routes")),
                });
            }
        }
        self.last_routes = routes;
        self.last_gateway = gw;
        if mac.is_some() || self.last_gateway.is_none() {
            self.last_mac = mac;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTE4: &str = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
enp5s0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
enp5s0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
garbage line\n\
x\tZZZZ\t0\t0\t0\t0\t0\t0\n";

    #[test]
    fn parses_v4_routes_and_default_gateway() {
        if cfg!(target_endian = "big") {
            return;
        }
        let routes = parse_proc_net_route(ROUTE4);
        assert_eq!(routes.len(), 3);
        let table = RouteTable {
            v4: Reading::Value(routes.clone()),
            v6: Reading::missing(hypsicare_core::Unavailable::NotPresent),
        };
        let gws = table.default_gateways();
        assert_eq!(gws.len(), 2);
        assert_eq!(gws[0].address, "192.168.1.1".parse::<IpAddr>().unwrap());
        assert_eq!(gws[0].iface, "enp5s0");
        assert_eq!(connected_route_iface(&routes, "192.168.1.77".parse().unwrap()), Some("enp5s0"));
        assert_eq!(connected_route_iface(&routes, "8.8.8.8".parse().unwrap()), None);
    }

    #[test]
    fn no_default_route_is_not_present_not_a_value() {
        let t = RouteTable { v4: Reading::Value(vec![]), v6: Reading::Value(vec![]) };
        assert!(t.default_gateway().is_unavailable());
    }

    #[test]
    fn parses_v6() {
        let text = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 wlan0\n\
fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001 wlan0\n\
short line\n";
        let r = parse_proc_net_ipv6_route(text);
        assert_eq!(r.len(), 2);
        assert!(r[0].is_default_gateway());
        assert_eq!(r[0].gateway, Some("fe80::1".parse().unwrap()));
        assert_eq!(r[0].metric, 0x400);
        assert_eq!(r[1].prefix_len, 0x40);
        assert!(r[1].gateway.is_none());
    }

    #[test]
    fn ipv6_link_local_gateway_keeps_its_interface_scope() {
        let d = tempfile::tempdir().unwrap();
        let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000001 00000400 00000001 00000000 00000003 wlan0\n";
        write(d.path(), "proc/net/ipv6_route", v6);
        write(d.path(), "sys/class/net/wlan0/ifindex", "9\n");
        let root = SysRoot::new(d.path());
        let table = RouteTable::read(&root);
        let g = table.gateway_target(&root, None, None).into_value().unwrap();
        assert_eq!(g.address, "fe80::1".parse::<IpAddr>().unwrap());
        assert_eq!((g.iface.as_deref(), g.scope_id), (Some("wlan0"), 9));
        // An override of the same address inherits the route's interface; an unrelated link-local override
        // needs an explicit interface and has scope 0 (so it is refused, not probed) without one.
        let o = table.gateway_target(&root, Some("fe80::1".parse().unwrap()), None).into_value().unwrap();
        assert_eq!(o.scope_id, 9);
        let o = table.gateway_target(&root, Some("fe80::77".parse().unwrap()), None).into_value().unwrap();
        assert_eq!(o.scope_id, 0);
        let o = table.gateway_target(&root, Some("fe80::77".parse().unwrap()), Some("wlan0")).into_value().unwrap();
        assert_eq!(o.scope_id, 9);
        // Hostile interface names never reach the filesystem lookup.
        assert!(crate::util::ifindex(&root, "../../etc").is_none());
    }

    #[test]
    fn only_routes_through_the_gateway_count_as_via_gateway() {
        if cfg!(target_endian = "big") {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let hdr = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n";
        write(
            d.path(),
            "proc/net/route",
            &format!(
                "{hdr}eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\neth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n"
            ),
        );
        let t = RouteTable::read(&SysRoot::new(d.path()));
        assert!(t.reaches_via_gateway("8.8.8.8".parse().unwrap()));
        assert!(!t.reaches_via_gateway("192.168.1.1".parse().unwrap()), "on-link resolver");
        assert!(!t.reaches_via_gateway("127.0.0.53".parse().unwrap()), "loopback stub");
        let empty = tempfile::tempdir().unwrap();
        assert!(!RouteTable::read(&SysRoot::new(empty.path())).reaches_via_gateway("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn arp_drops_incomplete_entries() {
        let text = "IP address       HW type     Flags       HW address            Mask     Device\n\
192.168.1.1      0x1         0x2         AA:BB:CC:DD:EE:FF     *        enp5s0\n\
192.168.1.9      0x1         0x0         00:00:00:00:00:00     *        enp5s0\n\
bad\n";
        let n = parse_proc_net_arp(text);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].mac, "aa:bb:cc:dd:ee:ff");
    }

    fn write(root: &std::path::Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn watcher_reports_gateway_and_mac_changes() {
        if cfg!(target_endian = "big") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "proc/net/route", ROUTE4);
        write(
            dir.path(),
            "proc/net/arp",
            "IP address HW type Flags HW address Mask Device\n192.168.1.1 0x1 0x2 aa:bb:cc:dd:ee:ff * enp5s0\n",
        );
        let root = SysRoot::new(dir.path());
        let mut w = RouteWatcher::new(&root);
        assert!(w.poll().is_empty());
        write(
            dir.path(),
            "proc/net/arp",
            "IP address HW type Flags HW address Mask Device\n192.168.1.1 0x1 0x2 11:22:33:44:55:66 * enp5s0\n",
        );
        let ch = w.poll();
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0].kind, RouteChangeKind::GatewayMacChanged);
        // Gateway switches to wlan0.
        write(
            dir.path(),
            "proc/net/route",
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\nwlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n",
        );
        let ch = w.poll();
        assert!(ch.iter().any(|c| c.kind == RouteChangeKind::DefaultGatewayChanged), "{ch:?}");
        // Unreadable tables are not reported as "everything vanished".
        std::fs::remove_file(dir.path().join("proc/net/route")).unwrap();
        assert!(w.poll().is_empty());
    }
}
