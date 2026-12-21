//! Configured DNS servers: `/etc/resolv.conf`, systemd-resolved stub awareness and optional `resolvectl`.

use hypsicare_core::{CommandRunner, CommandSpec, Missing, Reading, SysRoot, Unavailable};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

/// The systemd-resolved stub listener address.
pub const RESOLVED_STUB: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 53));

/// Parsed `resolv.conf`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResolvConf {
    /// `nameserver` entries in order. A scope suffix such as `%eth0` is not part of the address; it is kept in
    /// [`ResolvConf::scopes`].
    pub nameservers: Vec<IpAddr>,
    /// Scope text (interface name or index, as written after `%`) of the entries that had one. IPv6 link-local
    /// resolvers cannot be queried without it.
    #[serde(default)]
    pub scopes: BTreeMap<IpAddr, String>,
    /// `search` / `domain` entries.
    pub search: Vec<String>,
    /// `options` entries.
    pub options: Vec<String>,
}

/// Parses `resolv.conf` text. Unknown or malformed lines are ignored; at most 3 nameservers are used by glibc
/// but all are returned so the display can say so.
#[must_use]
pub fn parse_resolv_conf(text: &str) -> ResolvConf {
    let mut rc = ResolvConf::default();
    for line in text.lines() {
        let line = line.split(['#', ';']).next().unwrap_or("").trim();
        let mut it = line.split_whitespace();
        match it.next() {
            Some("nameserver") => {
                if let Some(a) = it.next() {
                    let (addr, scope) = match a.split_once('%') {
                        Some((addr, scope)) => (addr, Some(scope)),
                        None => (a, None),
                    };
                    if let Ok(ip) = addr.parse::<IpAddr>() {
                        rc.nameservers.push(ip);
                        if let Some(sc) = scope.filter(|s| !s.is_empty() && ip.is_ipv6()) {
                            rc.scopes.entry(ip).or_insert_with(|| sc.chars().take(253).collect());
                        }
                    }
                }
            }
            Some("search" | "domain") => rc.search.extend(it.take(32).map(str::to_string)),
            Some("options") => rc.options.extend(it.take(32).map(str::to_string)),
            _ => {}
        }
    }
    rc
}

/// Where the resolver configuration appears to be managed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolverManager {
    /// `/etc/resolv.conf` points at the systemd-resolved stub (127.0.0.53).
    SystemdResolvedStub,
    /// Managed by systemd-resolved in uplink mode (no stub).
    SystemdResolvedUplink,
    /// A plain file (or another manager such as NetworkManager writing directly).
    Static,
}

/// DNS configuration as the machine sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DnsConfig {
    /// What `/etc/resolv.conf` says.
    pub resolv_conf: Reading<ResolvConf>,
    /// Detected manager.
    pub manager: ResolverManager,
    /// The real upstream servers behind a stub resolver, when discoverable
    /// (`/run/systemd/resolve/resolv.conf`, else `resolvectl dns`).
    pub upstream: Reading<Vec<IpAddr>>,
    /// Scope texts (interface name or index) of IPv6 servers in `resolv_conf` or `upstream` that carried one.
    #[serde(default)]
    pub scopes: BTreeMap<IpAddr, String>,
}

/// Resolver socket addresses ready to query, and the entries that could not be made queryable.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopedTargets {
    /// Addresses to query (IPv6 link-local ones carry their scope id).
    pub addrs: Vec<SocketAddr>,
    /// Human-readable reasons for entries that were skipped (a link-local IPv6 server whose interface is unknown).
    pub skipped: Vec<String>,
}

impl DnsConfig {
    /// Servers a probe should query *directly*: the upstream servers behind a stub when known, otherwise the
    /// `resolv.conf` entries (including a stub, which then measures only the local cache).
    #[must_use]
    pub fn probe_targets(&self) -> Vec<IpAddr> {
        if self.manager == ResolverManager::SystemdResolvedStub
            && let Some(up) = self.upstream.value()
            && !up.is_empty()
        {
            return up.clone();
        }
        self.resolv_conf.value().map(|r| r.nameservers.clone()).unwrap_or_default()
    }

    /// Like [`DnsConfig::probe_targets`] but as socket addresses on `port`, with the IPv6 scope id attached to
    /// link-local servers (resolved through `/sys/class/net/<if>/ifindex` below `root`). A link-local server whose
    /// interface cannot be determined cannot be queried (the kernel rejects it with `EINVAL`), so it is reported in
    /// [`ScopedTargets::skipped`] instead of being probed and counted as a DNS failure.
    #[must_use]
    pub fn probe_socket_addrs(&self, root: &SysRoot, port: u16) -> ScopedTargets {
        let mut t = ScopedTargets::default();
        for ip in self.probe_targets() {
            if !crate::util::is_link_local_v6(ip) {
                t.addrs.push(SocketAddr::new(ip, port));
                continue;
            }
            match self.scopes.get(&ip).and_then(|s| crate::util::scope_to_index(root, s)) {
                Some(idx) => t.addrs.push(crate::util::socket_addr(ip, port, idx)),
                None => t.skipped.push(format!(
                    "{ip}: IPv6 link-local resolver without a usable interface scope ({}); not probed",
                    self.scopes.get(&ip).map_or("no scope given".to_string(), |s| format!("unknown interface `{s}`"))
                )),
            }
        }
        t
    }

    /// `true` when probe targets are only the local stub (queries would measure the cache, not the network).
    #[must_use]
    pub fn only_local_stub(&self) -> bool {
        let t = self.probe_targets();
        !t.is_empty() && t.iter().all(|a| a.is_loopback())
    }
}

/// Parses `resolvectl dns` output such as `Global: 1.1.1.1\nLink 2 (enp5s0): 192.168.1.1 fe80::1%2`
/// (addresses only; see [`parse_resolvectl_dns_scoped`] for scope information).
#[must_use]
pub fn parse_resolvectl_dns(text: &str) -> Vec<IpAddr> {
    parse_resolvectl_dns_scoped(text).into_iter().map(|(ip, _)| ip).collect()
}

/// Like [`parse_resolvectl_dns`] but also returns each IPv6 server's scope: the explicit `%scope` suffix, else the
/// interface name (or index) of the `Link N (name)` line the server was listed under.
#[must_use]
pub fn parse_resolvectl_dns_scoped(text: &str) -> Vec<(IpAddr, Option<String>)> {
    let mut out: Vec<(IpAddr, Option<String>)> = Vec::new();
    for line in text.lines() {
        let Some((head, rest)) = line.split_once(':') else { continue };
        if !(head.starts_with("Global") || head.starts_with("Link ")) {
            continue;
        }
        // `Link 2 (enp5s0)`: prefer the name in parentheses, else the index.
        let link_scope: Option<String> = head.strip_prefix("Link ").and_then(|h| {
            let name = h.split_once('(').and_then(|(_, n)| n.split_once(')')).map(|(n, _)| n.trim());
            name.filter(|n| !n.is_empty())
                .or_else(|| h.split_whitespace().next())
                .map(|n| n.chars().take(253).collect())
        });
        for tok in rest.split_whitespace() {
            // Entries may carry `#server-name` (DoT) or `%scope` or `:port` suffixes; keep only the address.
            let tok = tok.split('#').next().unwrap_or(tok);
            let (addr, explicit) = match tok.split_once('%') {
                Some((a, sc)) => (a, Some(sc)),
                None => (tok, None),
            };
            if let Ok(ip) = addr.parse::<IpAddr>() {
                let scope = ip
                    .is_ipv6()
                    .then(|| explicit.filter(|s| !s.is_empty()).map(str::to_string).or_else(|| link_scope.clone()))
                    .flatten();
                match out.iter_mut().find(|(a, _)| *a == ip) {
                    Some(existing) => {
                        if existing.1.is_none() {
                            existing.1 = scope;
                        }
                    }
                    None => out.push((ip, scope)),
                }
            }
        }
    }
    out
}

/// Reads the DNS configuration. `runner` (optional) is used only to run `resolvectl dns` when a stub is in use
/// and `/run/systemd/resolve/resolv.conf` is unreadable.
pub fn read_dns_config(root: &SysRoot, runner: Option<&dyn CommandRunner>) -> DnsConfig {
    let resolv_conf = root.read_to_string("/etc/resolv.conf").map(|t| parse_resolv_conf(&t));
    let stub = resolv_conf.value().is_some_and(|r| r.nameservers.contains(&RESOLVED_STUB));
    let link_target = root.read_link("/etc/resolv.conf").into_value().map(|p| p.display().to_string());
    let uplink = link_target.as_deref().is_some_and(|t| t.contains("systemd/resolve/resolv.conf"));
    let manager = if stub {
        ResolverManager::SystemdResolvedStub
    } else if uplink {
        ResolverManager::SystemdResolvedUplink
    } else {
        ResolverManager::Static
    };
    let mut scopes: BTreeMap<IpAddr, String> = resolv_conf.value().map(|r| r.scopes.clone()).unwrap_or_default();
    let upstream = if manager == ResolverManager::SystemdResolvedStub {
        match root.read_to_string("/run/systemd/resolve/resolv.conf").map(|t| parse_resolv_conf(&t)) {
            Reading::Value(rc) if !rc.nameservers.is_empty() => {
                for (ip, sc) in &rc.scopes {
                    scopes.entry(*ip).or_insert_with(|| sc.clone());
                }
                Reading::Value(rc.nameservers)
            }
            _ => match runner {
                None => Reading::missing_with(
                    Unavailable::Unsupported,
                    "systemd-resolved upstream list not readable and no command runner supplied",
                ),
                Some(r) => run_resolvectl(r, &mut scopes),
            },
        }
    } else {
        Reading::missing_with(Unavailable::NotPresent, "no stub resolver in use; resolv.conf lists the real servers")
    };
    DnsConfig { resolv_conf, manager, upstream, scopes }
}

fn run_resolvectl(runner: &dyn CommandRunner, scopes: &mut BTreeMap<IpAddr, String>) -> Reading<Vec<IpAddr>> {
    let spec = CommandSpec::new("resolvectl", ["dns"]).timeout(Duration::from_secs(3)).output_cap(64 * 1024);
    match runner.run(&spec) {
        Err(m) if m.kind == Unavailable::ServiceAbsent => Reading::Unavailable(Missing::service_absent(
            "resolvectl not installed; cannot discover upstream DNS servers behind the stub",
        )),
        Err(m) => Reading::Unavailable(m),
        Ok(out) if !out.success() => Reading::missing_with(
            Unavailable::Error,
            format!(
                "resolvectl dns failed (exit {:?}{})",
                out.exit.code,
                if out.timed_out { ", timed out" } else { "" }
            ),
        ),
        Ok(out) => {
            let parsed: Vec<(IpAddr, Option<String>)> = parse_resolvectl_dns_scoped(&out.stdout_lossy())
                .into_iter()
                .filter(|(a, _)| !a.is_loopback())
                .collect();
            for (ip, sc) in &parsed {
                if let Some(sc) = sc {
                    scopes.entry(*ip).or_insert_with(|| sc.clone());
                }
            }
            let v: Vec<IpAddr> = parsed.into_iter().map(|(a, _)| a).collect();
            if v.is_empty() {
                Reading::missing_with(Unavailable::NotPresent, "resolvectl reported no upstream DNS servers")
            } else {
                Reading::Value(v)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    #[test]
    fn parses_resolv_conf_with_noise() {
        let rc = parse_resolv_conf(
            "# comment\nnameserver 192.168.1.1\nnameserver fe80::1%enp5s0 # trailing\nnameserver not-an-ip\nsearch lan example.org\noptions edns0 trust-ad\nnameserver\n\u{0}\u{1}garbage\n",
        );
        assert_eq!(rc.nameservers, vec!["192.168.1.1".parse::<IpAddr>().unwrap(), "fe80::1".parse().unwrap()]);
        assert_eq!(rc.scopes.get(&"fe80::1".parse::<IpAddr>().unwrap()).map(String::as_str), Some("enp5s0"));
        assert_eq!(rc.search, vec!["lan", "example.org"]);
        assert_eq!(rc.options, vec!["edns0", "trust-ad"]);
    }

    #[test]
    fn parses_resolvectl() {
        let t =
            "Global: 9.9.9.9#dns.quad9.net\nLink 2 (enp5s0): 192.168.1.1 fe80::1%2\nLink 3 (wlan0):\nrandom: 1.2.3.4\n";
        assert_eq!(parse_resolvectl_dns(t).len(), 3);
        assert!(parse_resolvectl_dns("\u{0}\u{0}").is_empty());
    }

    fn write(root: &std::path::Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn stub_with_upstream_file() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "etc/resolv.conf", "nameserver 127.0.0.53\noptions edns0\n");
        write(d.path(), "run/systemd/resolve/resolv.conf", "nameserver 192.168.1.1\n");
        let c = read_dns_config(&SysRoot::new(d.path()), None);
        assert_eq!(c.manager, ResolverManager::SystemdResolvedStub);
        assert_eq!(c.probe_targets(), vec!["192.168.1.1".parse::<IpAddr>().unwrap()]);
        assert!(!c.only_local_stub());
    }

    #[test]
    fn stub_without_upstream_uses_resolvectl_or_says_why() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "etc/resolv.conf", "nameserver 127.0.0.53\n");
        let root = SysRoot::new(d.path());
        let runner = ScriptedCommandRunner::new();
        runner.ok("resolvectl", &["dns"], "Link 2 (enp5s0): 10.0.0.1\n");
        let c = read_dns_config(&root, Some(&runner));
        assert_eq!(c.probe_targets(), vec!["10.0.0.1".parse::<IpAddr>().unwrap()]);

        let absent = ScriptedCommandRunner::new();
        absent.absent("resolvectl");
        let c = read_dns_config(&root, Some(&absent));
        assert_eq!(c.upstream.missing_reason().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
        assert!(c.only_local_stub());

        let c = read_dns_config(&root, None);
        assert!(c.upstream.is_unavailable());
    }

    #[test]
    fn link_local_resolvers_keep_their_scope_and_get_a_scope_id() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "etc/resolv.conf",
            "nameserver fe80::1%wlan0\nnameserver fe80::2\nnameserver fe80::3%nope\nnameserver 2001:db8::1\n",
        );
        write(d.path(), "sys/class/net/wlan0/ifindex", "7\n");
        let root = SysRoot::new(d.path());
        let c = read_dns_config(&root, None);
        let t = c.probe_socket_addrs(&root, 53);
        let SocketAddr::V6(first) = t.addrs[0] else { panic!("v6 expected") };
        assert_eq!(first.scope_id(), 7, "scope id must reach the socket address");
        assert_eq!(first.port(), 53);
        assert_eq!(t.addrs.len(), 2, "{t:?}");
        assert_eq!(t.addrs[1].ip(), "2001:db8::1".parse::<IpAddr>().unwrap());
        assert_eq!(t.skipped.len(), 2, "scope-less and unknown-interface link-local servers are not probed: {t:?}");
        assert!(t.skipped[0].contains("fe80::2") && t.skipped[1].contains("nope"));
    }

    #[test]
    fn dns_config_written_before_scopes_existed_still_deserialises() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "etc/resolv.conf", "nameserver 192.0.2.1\n");
        let c = read_dns_config(&SysRoot::new(d.path()), None);
        let mut v = serde_json::to_value(&c).unwrap();
        v.as_object_mut().unwrap().remove("scopes");
        v["resolv_conf"]["Value"].as_object_mut().unwrap().remove("scopes");
        let back: DnsConfig = serde_json::from_value(v).unwrap();
        assert!(back.scopes.is_empty());
        assert_eq!(back.probe_targets(), c.probe_targets());
    }

    #[test]
    fn resolvectl_link_line_provides_the_scope() {
        let text = "Link 2 (enp5s0): 192.168.1.1 fe80::1\nLink 3 (wlan0): fe80::9%3 fe80::1\n";
        let v = parse_resolvectl_dns_scoped(text);
        assert_eq!(v.len(), 3);
        let ll1 = v.iter().find(|(a, _)| *a == "fe80::1".parse::<IpAddr>().unwrap()).unwrap();
        assert_eq!(ll1.1.as_deref(), Some("enp5s0"));
        let ll9 = v.iter().find(|(a, _)| *a == "fe80::9".parse::<IpAddr>().unwrap()).unwrap();
        assert_eq!(ll9.1.as_deref(), Some("3"));
        assert_eq!(v[0].1, None, "IPv4 has no scope");
        assert_eq!(parse_resolvectl_dns(text).len(), 3);
    }

    #[test]
    fn missing_resolv_conf_is_unavailable() {
        let d = tempfile::tempdir().unwrap();
        let c = read_dns_config(&SysRoot::new(d.path()), None);
        assert!(c.resolv_conf.is_unavailable());
        assert!(c.probe_targets().is_empty());
        assert_eq!(c.manager, ResolverManager::Static);
    }
}
