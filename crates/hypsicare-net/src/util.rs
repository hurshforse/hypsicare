//! Small internal helpers shared by several modules.

use hypsicare_core::SysRoot;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::time::Duration;

/// `true` for an IPv6 unicast link-local address (`fe80::/10`), which is meaningless without a scope id.
pub(crate) fn is_link_local_v6(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
}

/// The kernel interface index of `name` from `/sys/class/net/<name>/ifindex`. Names containing path separators
/// are refused.
pub(crate) fn ifindex(root: &SysRoot, name: &str) -> Option<u32> {
    if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
        return None;
    }
    root.read_trimmed(format!("/sys/class/net/{name}/ifindex")).into_value().and_then(|s| s.parse().ok())
}

/// Resolves a scope text (`2` or `wlan0`, as written after `%`) to an interface index.
pub(crate) fn scope_to_index(root: &SysRoot, scope: &str) -> Option<u32> {
    scope.parse::<u32>().ok().filter(|i| *i != 0).or_else(|| ifindex(root, scope))
}

/// Builds the socket address for `ip:port`, attaching `scope_id` to IPv6 addresses (link-local addresses need
/// it, others ignore it).
pub(crate) fn socket_addr(ip: IpAddr, port: u16, scope_id: u32) -> SocketAddr {
    match ip {
        IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope_id)),
        IpAddr::V4(_) => SocketAddr::new(ip, port),
    }
}

/// Milliseconds as `f64` with microsecond resolution.
pub(crate) fn dur_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Parses an even-length hex string into bytes. `None` on any non-hex character or odd length.
pub(crate) fn hex_bytes(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// `1 route`, `2 routes`.
pub(crate) fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Parses the kernel's `%08X` host-order word form of an IPv4 address (`0100007F` is 127.0.0.1 on little endian).
pub(crate) fn ipv4_from_proc_hex(s: &str) -> Option<Ipv4Addr> {
    if s.len() != 8 {
        return None;
    }
    let word = u32::from_str_radix(s, 16).ok()?;
    Some(Ipv4Addr::from(word.to_ne_bytes()))
}

/// Parses the kernel's `/proc/net/tcp6`-style address: four host-order 32-bit words printed as hex.
pub(crate) fn ipv6_from_proc_words(s: &str) -> Option<Ipv6Addr> {
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut octets = [0_u8; 16];
    for i in 0..4 {
        let word = u32::from_str_radix(&s[i * 8..i * 8 + 8], 16).ok()?;
        octets[i * 4..i * 4 + 4].copy_from_slice(&word.to_ne_bytes());
    }
    Some(Ipv6Addr::from(octets))
}

/// Parses 32 hex characters in network order (the `/proc/net/ipv6_route` and `if_inet6` form).
pub(crate) fn ipv6_from_hex(s: &str) -> Option<Ipv6Addr> {
    let b = hex_bytes(s)?;
    let arr: [u8; 16] = b.try_into().ok()?;
    Some(Ipv6Addr::from(arr))
}

/// Formats a MAC address as lowercase colon-separated hex.
pub(crate) fn fmt_mac(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":")
}

/// `true` for a syntactically valid colon-separated 6-byte MAC.
pub(crate) fn is_mac(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Prefix length of an IPv4 netmask, or `None` if it is not contiguous.
pub(crate) fn mask_prefix_len(mask: Ipv4Addr) -> Option<u8> {
    let m = u32::from(mask);
    let ones = m.leading_ones();
    if ones == 32 || m << ones == 0 { u8::try_from(ones).ok() } else { None }
}

/// `true` if `ip` lies within `net/prefix`.
pub(crate) fn ip_in_net(ip: IpAddr, net: IpAddr, prefix: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let p = u32::from(prefix.min(32));
            let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
            u32::from(a) & mask == u32::from(n) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let p = u32::from(prefix.min(128));
            let mask = if p == 0 { 0 } else { u128::MAX << (128 - p) };
            u128::from(a) & mask == u128::from(n) & mask
        }
        _ => false,
    }
}

/// Clamps a user-supplied number into `[lo, hi]`, mapping NaN to `lo`.
pub(crate) fn clamp_f64(v: f64, lo: f64, hi: f64) -> f64 {
    if v.is_nan() { lo } else { v.clamp(lo, hi) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_hex_addresses() {
        assert_eq!(ipv4_from_proc_hex("0100007F"), cfg!(target_endian = "little").then_some(Ipv4Addr::LOCALHOST));
        assert_eq!(ipv4_from_proc_hex("zz"), None);
        assert_eq!(ipv6_from_hex("00000000000000000000000000000001"), Some(Ipv6Addr::LOCALHOST));
        assert_eq!(ipv6_from_hex("0000"), None);
    }

    #[test]
    fn masks_and_nets() {
        assert_eq!(mask_prefix_len(Ipv4Addr::new(255, 255, 255, 0)), Some(24));
        assert_eq!(mask_prefix_len(Ipv4Addr::new(255, 0, 255, 0)), None);
        assert_eq!(mask_prefix_len(Ipv4Addr::UNSPECIFIED), Some(0));
        assert!(ip_in_net("192.168.1.9".parse().unwrap(), "192.168.1.0".parse().unwrap(), 24));
        assert!(!ip_in_net("192.168.2.9".parse().unwrap(), "192.168.1.0".parse().unwrap(), 24));
        assert!(ip_in_net("10.1.1.1".parse().unwrap(), "0.0.0.0".parse().unwrap(), 0));
    }
}

/// Serde helper for `Option<f64>`: non-finite values travel as `"NaN"`/`"inf"`/`"-inf"` strings (never `null`), so
/// one bad value cannot make a whole record undecodable. Mirrors the convention documented in `hypsicare-core`.
pub(crate) mod opt_f64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(v: &Option<f64>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            None => s.serialize_none(),
            Some(x) if x.is_finite() => s.serialize_f64(*x),
            Some(x) if x.is_nan() => s.serialize_str("NaN"),
            Some(x) if *x > 0.0 => s.serialize_str("inf"),
            Some(_) => s.serialize_str("-inf"),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Num(f64),
        Text(String),
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
        Ok(match Option::<Wire>::deserialize(d)? {
            None => None,
            Some(Wire::Num(x)) => Some(x),
            Some(Wire::Text(t)) => match t.as_str() {
                "NaN" => Some(f64::NAN),
                "inf" => Some(f64::INFINITY),
                "-inf" => Some(f64::NEG_INFINITY),
                other => return Err(serde::de::Error::custom(format!("not a float: {other}"))),
            },
        })
    }
}
