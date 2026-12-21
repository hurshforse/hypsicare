//! Prints this machine's network state, read-only. Sends **no packets** and runs only `iw dev ...` and
//! `resolvectl dns` (read-only queries, argv only) when those tools exist.
//!
//! `cargo run -p hypsicare-net --example netinfo [-- --connections] [-- --redact]`

use hypsicare_core::{Reading, RealCommandRunner, SysRoot};
use hypsicare_net::NetworkSnapshot;
use std::fmt::Display;

fn show<T: Display>(r: &Reading<T>) -> String {
    match r {
        Reading::Value(v) => v.to_string(),
        Reading::Unavailable(m) => format!(
            "<{}{}>",
            m.kind.label(),
            if m.detail.is_empty() { String::new() } else { format!(": {}", m.detail) }
        ),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let with_conns = args.iter().any(|a| a == "--connections");
    let redact = args.iter().any(|a| a == "--redact");
    let mask_mac = |s: String| {
        if redact {
            s.split(':')
                .enumerate()
                .map(|(i, p)| if i < 3 { p.to_string() } else { "xx".to_string() })
                .collect::<Vec<_>>()
                .join(":")
        } else {
            s
        }
    };
    let mask_ip = |s: String| {
        if !redact {
            return s;
        }
        match s.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(a)) if a.is_private() || a.is_loopback() || a.is_link_local() => {
                let o = a.octets();
                format!("{}.{}.x.x", o[0], o[1])
            }
            Ok(std::net::IpAddr::V4(_)) => "<public-v4>".to_string(),
            Ok(std::net::IpAddr::V6(a)) if a.is_loopback() => a.to_string(),
            Ok(std::net::IpAddr::V6(a)) if (a.segments()[0] & 0xffc0) == 0xfe80 => "fe80::xxxx".to_string(),
            Ok(std::net::IpAddr::V6(_)) => "<v6-addr>".to_string(),
            Err(_) => s,
        }
    };

    let snap = NetworkSnapshot::read(&SysRoot::real(), &RealCommandRunner::new(), with_conns);

    println!("== interfaces ==");
    match &snap.interfaces {
        Reading::Value(list) => {
            for i in list {
                println!(
                    "{:<12} {:?} oper={} carrier={} reconnects={} speed={} Mbit/s duplex={} mtu={} driver={}",
                    i.name,
                    i.kind,
                    i.operstate.value().map_or_else(
                        || show(&Reading::<String>::Unavailable(
                            i.operstate.missing_reason().cloned().unwrap_or_else(hypsicare_core::Missing::not_sampled)
                        )),
                        |o| format!("{o:?}")
                    ),
                    i.carrier.value().map_or_else(|| "n/a".to_string(), ToString::to_string),
                    show(&i.carrier_changes),
                    show(&i.speed_mbps),
                    show(&i.duplex),
                    show(&i.mtu),
                    show(&i.driver)
                );
                println!(
                    "             mac={} rx={} B tx={} B rx_err={} tx_err={} rx_drop={} tx_drop={}",
                    mask_mac(show(&i.mac)),
                    show(&i.counters.rx_bytes),
                    show(&i.counters.tx_bytes),
                    show(&i.counters.rx_errors),
                    show(&i.counters.tx_errors),
                    show(&i.counters.rx_dropped),
                    show(&i.counters.tx_dropped)
                );
                for a in &i.addresses {
                    println!(
                        "             {}/{} {} ({:?})",
                        mask_ip(a.address.to_string()),
                        a.prefix_len.map_or_else(|| "?".to_string(), |p| p.to_string()),
                        a.scope.as_deref().unwrap_or(""),
                        a.source
                    );
                }
            }
        }
        Reading::Unavailable(_) => println!("{}", show(&snap.interfaces.clone().map(|v| v.len()))),
    }

    println!("\n== wifi ==");
    match &snap.wifi {
        Reading::Value(list) => {
            for w in list {
                println!(
                    "{} connected={} ssid={} signal={} dBm quality={}% rx={} Mbit/s tx={} Mbit/s freq={} MHz channel={} source={:?}",
                    w.iface,
                    show(&w.connected),
                    if redact { "<ssid>".to_string() } else { show(&w.ssid) },
                    show(&w.signal_dbm),
                    show(&w.link_quality_pct),
                    show(&w.rx_bitrate_mbps),
                    show(&w.tx_bitrate_mbps),
                    show(&w.frequency_mhz),
                    show(&w.channel),
                    w.source
                );
            }
        }
        Reading::Unavailable(_) => println!("{}", show(&snap.wifi.clone().map(|v| v.len()))),
    }

    println!("\n== routes ==");
    for (name, r) in [("IPv4", &snap.routes.v4), ("IPv6", &snap.routes.v6)] {
        match r {
            Reading::Value(list) => {
                println!("{name}: {} route(s)", list.len());
                for r in list.iter().take(12) {
                    println!(
                        "  {}/{} via {} dev {} metric {}",
                        mask_ip(r.destination.to_string()),
                        r.prefix_len,
                        r.gateway.map_or_else(|| "on-link".to_string(), |g| mask_ip(g.to_string())),
                        r.iface,
                        r.metric
                    );
                }
            }
            Reading::Unavailable(_) => println!("{name}: {}", show(&r.clone().map(|v| v.len()))),
        }
    }
    match &snap.default_gateway {
        Reading::Value(g) => println!(
            "default gateway: {} via {} (metric {}), mac {}",
            mask_ip(g.address.to_string()),
            g.iface,
            g.metric,
            mask_mac(show(&snap.gateway_mac))
        ),
        Reading::Unavailable(_) => {
            println!("default gateway: {}", show(&snap.default_gateway.clone().map(|g| g.address)))
        }
    }

    println!("\n== dns ==");
    println!("manager: {:?}", snap.dns.manager);
    match &snap.dns.resolv_conf {
        Reading::Value(rc) => {
            println!(
                "resolv.conf nameservers: {}",
                rc.nameservers.iter().map(|a| mask_ip(a.to_string())).collect::<Vec<_>>().join(", ")
            );
            println!("search: {}", if redact { "<redacted>".to_string() } else { rc.search.join(" ") });
        }
        Reading::Unavailable(_) => {
            println!("resolv.conf: {}", show(&snap.dns.resolv_conf.clone().map(|r| r.nameservers.len())))
        }
    }
    match &snap.dns.upstream {
        Reading::Value(u) => println!(
            "upstream behind stub: {}",
            u.iter().map(|a| mask_ip(a.to_string())).collect::<Vec<_>>().join(", ")
        ),
        Reading::Unavailable(_) => {
            println!("upstream behind stub: {}", show(&snap.dns.upstream.clone().map(|u| u.len())))
        }
    }
    println!(
        "probe targets would be: {}",
        snap.dns.probe_targets().iter().map(|a| mask_ip(a.to_string())).collect::<Vec<_>>().join(", ")
    );

    if let Some(conns) = &snap.connections {
        println!("\n== sockets ==");
        match conns {
            Reading::Value(list) => {
                let mut by_state = std::collections::BTreeMap::new();
                let (mut owned, mut denied) = (0, 0);
                for c in list {
                    *by_state.entry(format!("{:?}/{:?}", c.proto, c.state)).or_insert(0_u32) += 1;
                    match &c.owner {
                        Reading::Value(_) => owned += 1,
                        Reading::Unavailable(m) if m.kind == hypsicare_core::Unavailable::PermissionDenied => {
                            denied += 1
                        }
                        Reading::Unavailable(_) => {}
                    }
                }
                println!("{} sockets, owner resolved for {owned}, permission denied for {denied}", list.len());
                for (k, v) in by_state.iter().take(10) {
                    println!("  {k}: {v}");
                }
            }
            Reading::Unavailable(_) => println!("{}", show(&conns.clone().map(|v| v.len()))),
        }
    }
    println!("\nper-process bandwidth: {}", show(&snap.process_bandwidth.clone().map(|v| v.len())));
}
