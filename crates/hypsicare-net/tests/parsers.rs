//! Property tests: every parser that touches untrusted `/proc`, `/sys` or tool output must survive arbitrary input
//! and never invent data.

use hypsicare_net::conns::{Proto, parse_proc_net_sockets};
use hypsicare_net::dnsconf::{parse_resolv_conf, parse_resolvectl_dns};
use hypsicare_net::iface::{parse_fib_trie_local, parse_if_inet6};
use hypsicare_net::routes::{parse_proc_net_arp, parse_proc_net_ipv6_route, parse_proc_net_route};
use hypsicare_net::wifi::{parse_iw_dev_interfaces, parse_iw_link, parse_proc_net_wireless};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn text_parsers_never_panic(text in "\\PC{0,400}") {
        let _ = parse_proc_net_route(&text);
        let _ = parse_proc_net_ipv6_route(&text);
        let _ = parse_proc_net_arp(&text);
        let _ = parse_if_inet6(&text);
        let _ = parse_fib_trie_local(&text);
        for p in [Proto::Tcp4, Proto::Tcp6, Proto::Udp4, Proto::Udp6] {
            let _ = parse_proc_net_sockets(p, &text);
        }
        let _ = parse_resolv_conf(&text);
        let _ = parse_resolvectl_dns(&text);
        let _ = parse_iw_dev_interfaces(&text);
        let _ = parse_iw_link(&text);
        let _ = parse_proc_net_wireless(&text);
    }

    #[test]
    fn structured_garbage_never_panics_or_yields_out_of_range_values(
        lines in proptest::collection::vec(proptest::collection::vec("[0-9A-Fa-fx:.%-]{0,34}", 0..14), 0..12)
    ) {
        let text = lines.iter().map(|l| l.join(" ")).collect::<Vec<_>>().join("\n");
        for r in parse_proc_net_route(&text) { prop_assert!(r.prefix_len <= 32); }
        for r in parse_proc_net_ipv6_route(&text) { prop_assert!(r.prefix_len <= 128); }
        for (_, a) in parse_if_inet6(&text) { prop_assert!(a.prefix_len.is_none_or(|p| p <= 128)); }
        for w in parse_proc_net_wireless(&text) { prop_assert!(w.link.is_finite() && w.level.is_finite()); }
        let l = parse_iw_link(&text);
        if let Some(s) = l.signal { prop_assert!((-150.0..=20.0).contains(&s)); }
    }

    #[test]
    fn valid_route_lines_roundtrip(a in any::<u32>(), g in any::<u32>(), plen in 0u32..=32, metric in 0u32..100_000) {
        let mask: u32 = if plen == 0 { 0 } else { u32::MAX << (32 - plen) };
        let hex = |v: u32| format!("{:08X}", u32::from_ne_bytes(v.to_be_bytes()));
        let line = format!("Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\neth0 {} {} 0003 0 0 {} {} 0 0 0\n", hex(a & mask), hex(g), metric, hex(mask));
        let routes = parse_proc_net_route(&line);
        prop_assert_eq!(routes.len(), 1);
        prop_assert_eq!(routes[0].prefix_len as u32, plen);
        prop_assert_eq!(routes[0].metric, metric);
    }
}
