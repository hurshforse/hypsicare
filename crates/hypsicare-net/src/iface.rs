//! Interface inventory from `/sys/class/net`, `/proc/net/if_inet6`, `/proc/net/fib_trie` and `/proc/net/route`.
//!
//! Every attribute is a [`Reading`]: a down link has no negotiated speed (the kernel answers `EINVAL`), a virtual
//! device has no driver link, and so on. None of those become `0`.

use crate::routes::{RouteTable, connected_route_iface};
use crate::util::{ipv6_from_hex, is_mac};
use hypsicare_core::{Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};

/// Broad interface category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InterfaceKind {
    /// Wired Ethernet (physical or unclassified ARPHRD_ETHER with a device).
    Ethernet,
    /// IEEE 802.11 wireless.
    Wifi,
    /// Linux bridge.
    Bridge,
    /// Bonding master.
    Bond,
    /// 802.1Q VLAN.
    Vlan,
    /// TUN/TAP, WireGuard and other tunnel devices.
    Vpn,
    /// Loopback.
    Loopback,
    /// veth, dummy, macvlan and other software devices.
    Virtual,
    /// Could not be classified.
    Unknown,
}

/// Kernel operational state (`operstate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OperState {
    /// Link is up and usable.
    Up,
    /// Link is down.
    Down,
    /// Link state is unknown (typical for loopback and tunnels).
    Unknown,
    /// Dormant (waiting for external event such as 802.1X).
    Dormant,
    /// A lower layer is down.
    LowerLayerDown,
    /// Not present.
    NotPresent,
    /// Testing.
    Testing,
}

impl OperState {
    fn parse(s: &str) -> Self {
        match s.trim() {
            "up" => Self::Up,
            "down" => Self::Down,
            "dormant" => Self::Dormant,
            "lowerlayerdown" => Self::LowerLayerDown,
            "notpresent" => Self::NotPresent,
            "testing" => Self::Testing,
            _ => Self::Unknown,
        }
    }
}

/// How an address was attributed to its interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AddrSource {
    /// `/proc/net/if_inet6` names the interface directly.
    IfInet6,
    /// `/proc/net/fib_trie` lists local addresses without a device; the interface is inferred from the connected route.
    FibTrieInferred,
}

/// An address assigned to an interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IfAddr {
    /// The address.
    pub address: IpAddr,
    /// Prefix length when known (always for IPv6, from the connected route for inferred IPv4).
    pub prefix_len: Option<u8>,
    /// IPv6 scope (`global`, `link`, `host`, `site`) when known.
    pub scope: Option<String>,
    /// How the attribution was made.
    pub source: AddrSource,
}

/// Interface error and drop counters, cumulative since boot (or driver load).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IfCounters {
    /// Received bytes.
    pub rx_bytes: Reading<u64>,
    /// Transmitted bytes.
    pub tx_bytes: Reading<u64>,
    /// Received packets.
    pub rx_packets: Reading<u64>,
    /// Transmitted packets.
    pub tx_packets: Reading<u64>,
    /// Receive errors.
    pub rx_errors: Reading<u64>,
    /// Transmit errors.
    pub tx_errors: Reading<u64>,
    /// Received packets dropped.
    pub rx_dropped: Reading<u64>,
    /// Transmitted packets dropped.
    pub tx_dropped: Reading<u64>,
}

impl IfCounters {
    /// Reads `<root>/sys/class/net/<name>/statistics/*`.
    #[must_use]
    pub fn read(root: &SysRoot, name: &str) -> Self {
        let r = |f: &str| root.read_u64(format!("/sys/class/net/{name}/statistics/{f}"));
        Self {
            rx_bytes: r("rx_bytes"),
            tx_bytes: r("tx_bytes"),
            rx_packets: r("rx_packets"),
            tx_packets: r("tx_packets"),
            rx_errors: r("rx_errors"),
            tx_errors: r("tx_errors"),
            rx_dropped: r("rx_dropped"),
            tx_dropped: r("tx_dropped"),
        }
    }
}

/// Everything known about one network interface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterfaceInfo {
    /// Interface name (untrusted text from sysfs).
    pub name: String,
    /// Category.
    pub kind: InterfaceKind,
    /// Operational state.
    pub operstate: Reading<OperState>,
    /// Carrier (cable / association) present.
    pub carrier: Reading<bool>,
    /// Number of carrier transitions since boot (up + down): the reconnect counter.
    pub carrier_changes: Reading<u64>,
    /// Negotiated link speed in Mbit/s (not reported while the link is down or for virtual devices).
    pub speed_mbps: Reading<u64>,
    /// Negotiated duplex (`full`, `half`).
    pub duplex: Reading<String>,
    /// MTU in bytes.
    pub mtu: Reading<u64>,
    /// Hardware address.
    pub mac: Reading<String>,
    /// Kernel driver (basename of the `device/driver` link).
    pub driver: Reading<String>,
    /// Addresses of both families.
    pub addresses: Vec<IfAddr>,
    /// Counters.
    pub counters: IfCounters,
}

fn read_kind(root: &SysRoot, name: &str) -> InterfaceKind {
    let base = format!("/sys/class/net/{name}");
    let devtype = root
        .read_to_string(format!("{base}/uevent"))
        .value()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("DEVTYPE=").map(|v| v.trim().to_string())));
    let arphrd = root.read_u64(format!("{base}/type")).into_value();
    if arphrd == Some(772) || name == "lo" {
        return InterfaceKind::Loopback;
    }
    if root.is_dir(format!("{base}/wireless"))
        || root.exists(format!("{base}/phy80211"))
        || devtype.as_deref() == Some("wlan")
    {
        return InterfaceKind::Wifi;
    }
    if root.is_dir(format!("{base}/bridge")) || devtype.as_deref() == Some("bridge") {
        return InterfaceKind::Bridge;
    }
    if root.is_dir(format!("{base}/bonding")) || devtype.as_deref() == Some("bond") {
        return InterfaceKind::Bond;
    }
    match devtype.as_deref() {
        Some("vlan") => return InterfaceKind::Vlan,
        Some("wireguard" | "tun" | "tap" | "ppp" | "gre" | "sit" | "ipip" | "vti") => return InterfaceKind::Vpn,
        Some("veth" | "dummy" | "macvlan" | "macvtap" | "ipvlan" | "vxlan" | "bridge_slave") => {
            return InterfaceKind::Virtual;
        }
        _ => {}
    }
    if root.exists(format!("{base}/tun_flags")) || arphrd == Some(65534) || arphrd == Some(512) {
        return InterfaceKind::Vpn;
    }
    let has_device = root.exists(format!("{base}/device"));
    match arphrd {
        Some(1) if has_device => InterfaceKind::Ethernet,
        Some(1) => InterfaceKind::Virtual,
        _ => InterfaceKind::Unknown,
    }
}

/// sysfs answers `EINVAL` for attributes a device cannot report (speed/duplex of a down link, loopback, tunnels).
fn is_einval(m: &Missing) -> bool {
    m.kind == Unavailable::Error && m.detail.contains("Invalid argument")
}

fn einval_reason(oper: &Reading<OperState>, what: &str) -> Reading<u64> {
    let down = matches!(oper.value(), Some(OperState::Down | OperState::LowerLayerDown | OperState::NotPresent));
    if down {
        Reading::missing_with(Unavailable::NotSampled, format!("link is down: {what} is not reported"))
    } else {
        Reading::missing_with(
            Unavailable::Unsupported,
            format!("device does not report {what} (virtual, loopback or driver without support)"),
        )
    }
}

fn read_speed(root: &SysRoot, base: &str, oper: &Reading<OperState>) -> Reading<u64> {
    match root.read_i64(format!("{base}/speed")) {
        // The kernel reports -1 for "unknown speed".
        Reading::Value(v) if v > 0 => Reading::Value(v.unsigned_abs()),
        Reading::Value(_) => Reading::missing_with(Unavailable::Unsupported, "driver reports unknown speed (-1)"),
        Reading::Unavailable(m) if is_einval(&m) => einval_reason(oper, "speed"),
        Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
            Reading::missing_with(Unavailable::Unsupported, "device exposes no speed attribute (virtual or loopback)")
        }
        Reading::Unavailable(m) => Reading::Unavailable(m),
    }
}

fn read_duplex(root: &SysRoot, base: &str, oper: &Reading<OperState>) -> Reading<String> {
    match root.read_trimmed(format!("{base}/duplex")) {
        Reading::Value(v) if v == "unknown" => {
            Reading::missing_with(Unavailable::Unsupported, "driver reports unknown duplex")
        }
        Reading::Value(v) => Reading::Value(v),
        Reading::Unavailable(m) if is_einval(&m) => einval_reason(oper, "duplex").map(|_| String::new()),
        Reading::Unavailable(m) => Reading::Unavailable(m),
    }
}

/// Parses `/proc/net/if_inet6` into `(ifname, address)` with prefix and scope.
#[must_use]
pub fn parse_if_inet6(text: &str) -> Vec<(String, IfAddr)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 {
            continue;
        }
        let Some(address) = ipv6_from_hex(f[0]) else { continue };
        let (Ok(prefix), Ok(scope)) = (u8::from_str_radix(f[2], 16), u8::from_str_radix(f[3], 16)) else { continue };
        if prefix > 128 {
            continue;
        }
        let scope = match scope {
            0x00 => "global",
            0x10 => "host",
            0x20 => "link",
            0x40 => "site",
            _ => "other",
        };
        out.push((
            f[5].to_string(),
            IfAddr {
                address: IpAddr::V6(address),
                prefix_len: Some(prefix),
                scope: Some(scope.to_string()),
                source: AddrSource::IfInet6,
            },
        ));
    }
    out
}

/// Parses local (`/32 host LOCAL`) IPv4 addresses from `/proc/net/fib_trie`.
#[must_use]
pub fn parse_fib_trie_local(text: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut last_addr: Option<Ipv4Addr> = None;
    let mut in_local = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("Local:") {
            in_local = true;
            last_addr = None;
            continue;
        }
        if t.starts_with("Main:") {
            in_local = false;
            continue;
        }
        if !in_local {
            continue;
        }
        if let Some(rest) = t.strip_prefix("|--") {
            last_addr = rest.trim().parse().ok();
        } else if t.contains("/32 host LOCAL")
            && let Some(a) = last_addr.take()
            && !out.contains(&a)
        {
            out.push(a);
        }
    }
    out
}

/// Reads all interfaces below `root`, sorted by name.
///
/// `Unavailable` (not an empty list) when `/sys/class/net` itself cannot be read.
#[must_use]
pub fn read_interfaces(root: &SysRoot) -> Reading<Vec<InterfaceInfo>> {
    let names = match root.list_dir("/sys/class/net") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let routes = RouteTable::read(root);
    let v4_routes = routes.v4.value().cloned().unwrap_or_default();
    let inet6 = root.read_to_string("/proc/net/if_inet6").map(|t| parse_if_inet6(&t));
    let fib = root.read_to_string("/proc/net/fib_trie").map(|t| parse_fib_trie_local(&t));
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let base = format!("/sys/class/net/{name}");
        let kind = read_kind(root, &name);
        let operstate = root.read_trimmed(format!("{base}/operstate")).map(|s| OperState::parse(&s));
        let carrier = root.read_u64(format!("{base}/carrier")).map(|v| v != 0);
        // `carrier` read on a down interface returns EINVAL: say so rather than "no carrier".
        let carrier = match carrier {
            Reading::Unavailable(m) if m.kind == Unavailable::Error => Reading::missing_with(
                Unavailable::NotSampled,
                "carrier not readable while the interface is administratively down",
            ),
            other => other,
        };
        let mac = root.read_trimmed(format!("{base}/address")).and_then(|s| {
            if is_mac(&s) {
                Reading::Value(s.to_ascii_lowercase())
            } else {
                Reading::Unavailable(Missing::error("malformed hardware address"))
            }
        });
        let driver = match root.read_link(format!("{base}/device/driver")) {
            Reading::Value(p) => p
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .map_or_else(|| Reading::Unavailable(Missing::error("empty driver link")), Reading::Value),
            Reading::Unavailable(m) if m.kind == Unavailable::NotPresent => {
                Reading::missing_with(Unavailable::NotPresent, "virtual device: no kernel driver link")
            }
            Reading::Unavailable(m) => Reading::Unavailable(m),
        };
        let mut addresses: Vec<IfAddr> = Vec::new();
        if let Some(list) = inet6.value() {
            addresses.extend(list.iter().filter(|(i, _)| *i == name).map(|(_, a)| a.clone()));
        }
        if let Some(locals) = fib.value() {
            for a in locals {
                let owner =
                    if a.is_loopback() { Some("lo") } else { connected_route_iface(&v4_routes, IpAddr::V4(*a)) };
                if owner == Some(name.as_str()) {
                    let prefix_len = v4_routes
                        .iter()
                        .filter(|r| {
                            r.gateway.is_none()
                                && r.iface == name
                                && crate::util::ip_in_net(IpAddr::V4(*a), r.destination, r.prefix_len)
                        })
                        .map(|r| r.prefix_len)
                        .max()
                        .or(a.is_loopback().then_some(8));
                    addresses.push(IfAddr {
                        address: IpAddr::V4(*a),
                        prefix_len,
                        scope: None,
                        source: AddrSource::FibTrieInferred,
                    });
                }
            }
        }
        let info = InterfaceInfo {
            kind,
            carrier_changes: root.read_u64(format!("{base}/carrier_changes")),
            speed_mbps: read_speed(root, &base, &operstate),
            duplex: read_duplex(root, &base, &operstate),
            mtu: root.read_u64(format!("{base}/mtu")),
            counters: IfCounters::read(root, &name),
            name,
            operstate,
            carrier,
            mac,
            driver,
            addresses,
        };
        out.push(info);
    }
    Reading::Value(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    pub(crate) fn fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        // lo
        write(r, "sys/class/net/lo/type", "772\n");
        write(r, "sys/class/net/lo/operstate", "unknown\n");
        write(r, "sys/class/net/lo/mtu", "65536\n");
        write(r, "sys/class/net/lo/address", "00:00:00:00:00:00\n");
        // wired
        write(r, "sys/class/net/enp5s0/type", "1\n");
        write(r, "sys/class/net/enp5s0/operstate", "up\n");
        write(r, "sys/class/net/enp5s0/carrier", "1\n");
        write(r, "sys/class/net/enp5s0/carrier_changes", "4\n");
        write(r, "sys/class/net/enp5s0/speed", "2500\n");
        write(r, "sys/class/net/enp5s0/duplex", "full\n");
        write(r, "sys/class/net/enp5s0/mtu", "1500\n");
        write(r, "sys/class/net/enp5s0/address", "AA:BB:CC:00:11:22\n");
        write(r, "sys/class/net/enp5s0/statistics/rx_bytes", "123456\n");
        write(r, "sys/class/net/enp5s0/statistics/rx_errors", "7\n");
        write(r, "sys/class/net/enp5s0/statistics/rx_dropped", "x\n");
        std::fs::create_dir_all(r.join("sys/devices/drivers/r8169")).unwrap();
        std::fs::create_dir_all(r.join("sys/class/net/enp5s0/device")).unwrap();
        std::os::unix::fs::symlink("../../../../devices/drivers/r8169", r.join("sys/class/net/enp5s0/device/driver"))
            .unwrap();
        // wifi, link down
        write(r, "sys/class/net/wlan0/type", "1\n");
        write(r, "sys/class/net/wlan0/operstate", "down\n");
        write(r, "sys/class/net/wlan0/mtu", "1500\n");
        std::fs::create_dir_all(r.join("sys/class/net/wlan0/wireless")).unwrap();
        // bridge + tun
        write(r, "sys/class/net/br0/type", "1\n");
        std::fs::create_dir_all(r.join("sys/class/net/br0/bridge")).unwrap();
        write(r, "sys/class/net/tun0/type", "65534\n");
        write(r, "sys/class/net/tun0/tun_flags", "0x1002\n");
        write(r, "sys/class/net/veth1/type", "1\n");
        write(r, "sys/class/net/veth1/uevent", "DEVTYPE=veth\nINTERFACE=veth1\n");
        write(
            r,
            "proc/net/route",
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\nenp5s0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n",
        );
        write(
            r,
            "proc/net/if_inet6",
            "fe80000000000000a8bbccfffe001122 02 40 20 80 enp5s0\n00000000000000000000000000000001 01 80 10 80 lo\n",
        );
        write(
            r,
            "proc/net/fib_trie",
            "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 192.168.1.5\n        /32 host LOCAL\nLocal:\n  +-- 127.0.0.0/8 2 0 2\n     |-- 127.0.0.1\n        /32 host LOCAL\n  +-- 192.168.1.0/24 2 0 2\n     |-- 192.168.1.5\n        /32 host LOCAL\n     |-- 192.168.1.255\n        /32 link BROADCAST\n",
        );
        d
    }

    #[test]
    fn classifies_and_reads_attributes() {
        if cfg!(target_endian = "big") {
            return;
        }
        let d = fixture();
        let ifs = read_interfaces(&SysRoot::new(d.path())).into_value().unwrap();
        let by = |n: &str| ifs.iter().find(|i| i.name == n).unwrap();
        assert_eq!(by("lo").kind, InterfaceKind::Loopback);
        assert_eq!(by("enp5s0").kind, InterfaceKind::Ethernet);
        assert_eq!(by("wlan0").kind, InterfaceKind::Wifi);
        assert_eq!(by("br0").kind, InterfaceKind::Bridge);
        assert_eq!(by("tun0").kind, InterfaceKind::Vpn);
        assert_eq!(by("veth1").kind, InterfaceKind::Virtual);
        let e = by("enp5s0");
        assert_eq!(e.operstate.value(), Some(&OperState::Up));
        assert_eq!(e.carrier.value(), Some(&true));
        assert_eq!(e.carrier_changes.value(), Some(&4));
        assert_eq!(e.speed_mbps.value(), Some(&2500));
        assert_eq!(e.duplex.value().map(String::as_str), Some("full"));
        assert_eq!(e.mac.value().map(String::as_str), Some("aa:bb:cc:00:11:22"));
        assert_eq!(e.driver.value().map(String::as_str), Some("r8169"));
        assert_eq!(e.counters.rx_bytes.value(), Some(&123_456));
        assert_eq!(e.counters.rx_errors.value(), Some(&7));
        // Malformed counter is an Error, not 0; absent counter is NotPresent.
        assert_eq!(e.counters.rx_dropped.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        assert_eq!(e.counters.tx_bytes.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert!(
            e.addresses
                .iter()
                .any(|a| a.address == "192.168.1.5".parse::<IpAddr>().unwrap() && a.prefix_len == Some(24))
        );
        assert!(e.addresses.iter().any(|a| a.address.is_ipv6() && a.scope.as_deref() == Some("link")));
        assert!(by("lo").addresses.iter().any(|a| a.address.is_loopback()));
        // Down wifi: speed is not sampled, never zero; virtual: not-present driver.
        assert!(by("wlan0").speed_mbps.is_unavailable());
        assert_eq!(by("veth1").driver.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn missing_sysfs_is_unavailable_not_empty() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_interfaces(&SysRoot::new(d.path())).is_unavailable());
    }

    #[test]
    fn if_inet6_and_fib_garbage_is_skipped() {
        assert!(parse_if_inet6("zzz\n\n1 2 3\n").is_empty());
        assert!(parse_fib_trie_local("garbage\n|-- nope\n/32 host LOCAL\n").is_empty());
    }
}

#[cfg(test)]
mod einval_tests {
    use super::*;

    #[test]
    fn einval_is_recognised_and_mapped_by_link_state() {
        let m = Missing::from_io(&std::io::Error::from_raw_os_error(22), "/sys/class/net/x/speed");
        assert!(is_einval(&m), "{m:?}");
        let down = einval_reason(&Reading::Value(OperState::Down), "speed");
        assert_eq!(down.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        let virt = einval_reason(&Reading::Value(OperState::Unknown), "speed");
        assert_eq!(virt.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert!(!is_einval(&Missing::from_io(&std::io::Error::from_raw_os_error(13), "x")));
    }
}
