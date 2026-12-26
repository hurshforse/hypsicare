//! The opt-in network monitor used by the recorder.
//!
//! [`NetMonitor::sample`] is called periodically by a collector thread (typically every 1 to 5 seconds). It always
//! reads interface state from sysfs (passive, no packets); gateway and DNS reachability are probed **only when
//! enabled in [`MonitorConfig`]**, one tiny probe per call. From the samples it derives [`Event`]s:
//!
//! * link down / up and carrier flaps between samples (`NetLinkDown` tag on down),
//! * gateway unreachable periods (start after `failure_threshold` consecutive failures, end on recovery),
//! * DNS failure periods (same rule),
//! * default-gateway or gateway-MAC changes.
//!
//! Metrics follow the contract naming: `net.<iface>.rx_bps`, `.tx_bps`, `.link_up`, `.carrier_changes`,
//! `.rx_errors`, `.tx_errors`, `.rx_dropped`, `.tx_dropped`, plus `net.gateway.rtt`, `net.gateway.reachable`,
//! `net.dns.resolve_ms`, `net.dns.ok` when probing is on. Packet contents are never captured.

use crate::dns::{DnsOutcome, RecordType, query_udp};
use crate::dnsconf::read_dns_config;
use crate::iface::{IfCounters, OperState, read_interfaces};
use crate::probe::{ProbeMethod, ProbeResult, Prober, make_prober_scoped};
use crate::routes::{RouteTable, RouteWatcher};
use hypsicare_core::{
    CancelToken, Confidence, Event, EventOrigin, EventSource, EventTag, MetricDesc, MetricId, Reading, Sample,
    Severity, SysRoot, Timestamp, Unavailable, Unit,
};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// What the monitor does besides reading sysfs.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorConfig {
    /// Send one probe per sample to the default gateway.
    pub probe_gateway: bool,
    /// Send one DNS query per sample to the first resolver.
    pub probe_dns: bool,
    /// Gateway override.
    pub gateway: Option<IpAddr>,
    /// Interface of the gateway override (needed to probe an IPv6 link-local override that is not the default
    /// route's next hop).
    pub gateway_iface: Option<String>,
    /// TCP port for gateway probes when ICMP is not used.
    pub gateway_tcp_port: u16,
    /// Probe method preference.
    pub probe_method: ProbeMethod,
    /// Resolver override (address and port).
    pub dns_servers: Vec<SocketAddr>,
    /// Name to resolve; default is a unique `.invalid` name (answered NXDOMAIN by a working resolver).
    pub dns_name: Option<String>,
    /// Probe timeout.
    pub probe_timeout: Duration,
    /// Consecutive failures that open an unreachable/failure period.
    pub failure_threshold: u32,
}

impl Default for MonitorConfig {
    /// Passive only: nothing is sent.
    fn default() -> Self {
        Self {
            probe_gateway: false,
            probe_dns: false,
            gateway: None,
            gateway_iface: None,
            gateway_tcp_port: 80,
            probe_method: ProbeMethod::Auto,
            dns_servers: Vec::new(),
            dns_name: None,
            probe_timeout: Duration::from_millis(1000),
            failure_threshold: 3,
        }
    }
}

#[derive(Debug, Clone)]
struct IfSnap {
    at: Instant,
    oper: Reading<OperState>,
    carrier_changes: Option<u64>,
    counters: IfCounters,
}

/// Tracks consecutive failures and reports period boundaries.
#[derive(Debug, Default)]
struct PeriodTracker {
    consecutive: u32,
    first_failure: Option<Timestamp>,
    open: bool,
    failed_total: u64,
}

enum PeriodEdge {
    Started { since: Timestamp, failures: u32 },
    Ended { since: Timestamp, failed_probes: u64 },
}

impl PeriodTracker {
    fn update(&mut self, ok: bool, now: Timestamp, threshold: u32) -> Option<PeriodEdge> {
        if ok {
            let edge = self.open.then(|| PeriodEdge::Ended {
                since: self.first_failure.unwrap_or(now),
                failed_probes: self.failed_total,
            });
            *self = Self::default();
            edge
        } else {
            self.consecutive += 1;
            self.failed_total += 1;
            self.first_failure.get_or_insert(now);
            if !self.open && self.consecutive >= threshold.max(1) {
                self.open = true;
                return Some(PeriodEdge::Started {
                    since: self.first_failure.unwrap_or(now),
                    failures: self.consecutive,
                });
            }
            None
        }
    }
}

/// The monitor (see the module docs).
pub struct NetMonitor {
    root: SysRoot,
    config: MonitorConfig,
    prev: HashMap<String, IfSnap>,
    /// Interfaces that were seen and then vanished (so a return is reported as a re-creation).
    gone: std::collections::HashSet<String>,
    /// `true` once a first interface listing was taken (later unknown names are hot-plugged devices).
    primed: bool,
    gw_tracker: PeriodTracker,
    dns_tracker: PeriodTracker,
    gw_prober: Option<(IpAddr, Box<dyn Prober>)>,
    watcher: Option<RouteWatcher>,
    events: Vec<Event>,
    seq: u64,
}

impl std::fmt::Debug for NetMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetMonitor")
            .field("config", &self.config)
            .field("interfaces", &self.prev.len())
            .finish_non_exhaustive()
    }
}

fn if_metric(iface: &str, leaf: &str) -> MetricId {
    MetricId::from_parts(&["net", &MetricId::net_segment(iface), leaf])
}

impl NetMonitor {
    /// A passive monitor (sysfs only).
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self::with_config(root, MonitorConfig::default())
    }

    /// A monitor with explicit probing configuration.
    #[must_use]
    pub fn with_config(root: &SysRoot, config: MonitorConfig) -> Self {
        Self {
            root: root.clone(),
            config,
            prev: HashMap::new(),
            gone: std::collections::HashSet::new(),
            primed: false,
            gw_tracker: PeriodTracker::default(),
            dns_tracker: PeriodTracker::default(),
            gw_prober: None,
            watcher: None,
            events: Vec::new(),
            seq: 0,
        }
    }

    /// Installs a custom gateway prober (tests, alternative transports).
    #[must_use]
    pub fn with_gateway_prober(mut self, addr: IpAddr, prober: Box<dyn Prober>) -> Self {
        self.gw_prober = Some((addr, prober));
        self
    }

    /// Descriptions of every metric this monitor can emit (for the recorder's metric table).
    #[must_use]
    pub fn metric_descs(&self, ifaces: &[String]) -> Vec<MetricDesc> {
        let mut v = Vec::new();
        for i in ifaces {
            let src = format!("/sys/class/net/{i}/statistics");
            for (leaf, unit, label) in [
                ("rx_bps", Unit::BytesPerSec, "receive rate"),
                ("tx_bps", Unit::BytesPerSec, "transmit rate"),
                ("link_up", Unit::None, "link up (1) or down (0)"),
                ("carrier_changes", Unit::Count, "carrier transitions since boot"),
                ("rx_errors", Unit::Count, "receive errors"),
                ("tx_errors", Unit::Count, "transmit errors"),
                ("rx_dropped", Unit::Count, "receive drops"),
                ("tx_dropped", Unit::Count, "transmit drops"),
            ] {
                v.push(MetricDesc {
                    id: if_metric(i, leaf),
                    unit,
                    label: format!("{i} {label}"),
                    source: src.clone(),
                    mapping_confidence: Confidence::Verified,
                });
            }
        }
        for (id, unit, label) in [
            ("net.gateway.rtt", Unit::Millis, "gateway round trip"),
            ("net.gateway.reachable", Unit::None, "gateway reachable (1/0)"),
            ("net.dns.resolve_ms", Unit::Millis, "DNS answer time"),
            ("net.dns.ok", Unit::None, "DNS answered (1/0)"),
        ] {
            v.push(MetricDesc {
                id: MetricId::new(id),
                unit,
                label: label.to_string(),
                source: "active probe".to_string(),
                mapping_confidence: Confidence::Verified,
            });
        }
        v
    }

    /// Takes one sample. Blocks for at most about `2 * probe_timeout` when probing is enabled.
    pub fn sample(&mut self) -> Vec<Sample> {
        self.sample_with_cancel(&CancelToken::new())
    }

    /// Like [`NetMonitor::sample`] but abandons probing promptly when `cancel` fires.
    pub fn sample_with_cancel(&mut self, cancel: &CancelToken) -> Vec<Sample> {
        self.sample_at(Instant::now(), Timestamp::now(), cancel)
    }

    /// Events produced since the last call (oldest first).
    pub fn drain_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    fn event(&mut self, ts: Timestamp, sev: Severity, msg: String, component: &str, tag: Option<EventTag>, kind: &str) {
        self.seq += 1;
        let mut e = Event::new(
            ts,
            sev,
            EventSource::Network,
            msg,
            EventOrigin::new("net-monitor", format!("{kind}:{}", self.seq)),
        );
        e.component = Some(component.to_string());
        e.tags.extend(tag);
        self.events.push(e);
    }

    pub(crate) fn sample_at(&mut self, now: Instant, ts: Timestamp, cancel: &CancelToken) -> Vec<Sample> {
        let mut out = Vec::new();
        let sample = |out: &mut Vec<Sample>, id: MetricId, v: Reading<f64>| out.push(Sample::new(ts, id, v));
        match read_interfaces(&self.root) {
            Reading::Unavailable(m) => {
                sample(&mut out, MetricId::new("net.interfaces"), Reading::Unavailable(m));
            }
            Reading::Value(list) => {
                let present: std::collections::HashSet<String> = list.iter().map(|i| i.name.clone()).collect();
                // An interface that disappeared (USB NIC unplugged, netdev unregistered by a driver reset).
                let mut vanished: Vec<String> = self.prev.keys().filter(|n| !present.contains(*n)).cloned().collect();
                vanished.sort();
                for name in vanished {
                    self.prev.remove(&name);
                    self.event(
                        ts,
                        Severity::Warning,
                        format!("{name}: interface disappeared (device removed or driver unloaded/reset)"),
                        &name,
                        Some(EventTag::NetLinkDown),
                        "iface-removed",
                    );
                    self.gone.insert(name);
                }
                for i in list.into_iter().filter(|i| i.name != "lo") {
                    let name = i.name.clone();
                    let link_up: Reading<f64> = match (i.operstate.value(), i.carrier.value()) {
                        (Some(OperState::Up), _) => Reading::Value(1.0),
                        (Some(OperState::Down | OperState::LowerLayerDown | OperState::NotPresent), _)
                        | (_, Some(false)) => Reading::Value(0.0),
                        _ => Reading::missing_with(
                            Unavailable::Unsupported,
                            "operstate unknown (tunnel or virtual device)",
                        ),
                    };
                    sample(&mut out, if_metric(&name, "link_up"), link_up);
                    let cc = i.carrier_changes.value().copied();
                    sample(&mut out, if_metric(&name, "carrier_changes"), i.carrier_changes.clone().map(|v| v as f64));
                    for (leaf, r) in [
                        ("rx_errors", &i.counters.rx_errors),
                        ("tx_errors", &i.counters.tx_errors),
                        ("rx_dropped", &i.counters.rx_dropped),
                        ("tx_dropped", &i.counters.tx_dropped),
                    ] {
                        sample(&mut out, if_metric(&name, leaf), r.clone().map(|v| v as f64));
                    }
                    let prev = self.prev.get(&name).cloned();
                    // Rates need two samples and monotonic counters; a counter reset (driver reload) is not a rate.
                    let rate = |cur: &Reading<u64>, old: Option<&Reading<u64>>| -> Reading<f64> {
                        let (Some(c), Some(p)) = (cur.value(), old.and_then(Reading::value)) else {
                            return Reading::Unavailable(
                                cur.missing_reason().cloned().unwrap_or_else(hypsicare_core::Missing::not_sampled),
                            );
                        };
                        let dt = prev.as_ref().map_or(0.0, |p| now.saturating_duration_since(p.at).as_secs_f64());
                        if dt <= 0.0 || c < p {
                            Reading::missing_with(Unavailable::NotSampled, "counter reset or no elapsed time")
                        } else {
                            Reading::Value((c - p) as f64 / dt)
                        }
                    };
                    sample(
                        &mut out,
                        if_metric(&name, "rx_bps"),
                        rate(&i.counters.rx_bytes, prev.as_ref().map(|p| &p.counters.rx_bytes)),
                    );
                    sample(
                        &mut out,
                        if_metric(&name, "tx_bps"),
                        rate(&i.counters.tx_bytes, prev.as_ref().map(|p| &p.counters.tx_bytes)),
                    );

                    if prev.is_none() {
                        if self.gone.remove(&name) {
                            self.event(
                                ts,
                                Severity::Warning,
                                format!("{name}: interface reappeared after it had disappeared (device re-created or driver reloaded)"),
                                &name,
                                Some(EventTag::DriverReset),
                                "iface-recreated",
                            );
                        } else if self.primed {
                            self.event(
                                ts,
                                Severity::Notice,
                                format!("{name}: interface appeared"),
                                &name,
                                None,
                                "iface-added",
                            );
                        }
                    }
                    if let Some(p) = &prev {
                        // Counters running backwards cannot happen on a live netdev: it was unregistered and
                        // registered again between two samples (driver reset), which leaves no state change.
                        let went_back = |a: &Reading<u64>, b: &Reading<u64>| matches!((a.value(), b.value()), (Some(x), Some(y)) if y < x);
                        let reset = matches!((p.carrier_changes, cc), (Some(a), Some(b)) if b < a)
                            || went_back(&p.counters.rx_bytes, &i.counters.rx_bytes)
                            || went_back(&p.counters.tx_bytes, &i.counters.tx_bytes);
                        let was_up = p.oper.value() == Some(&OperState::Up);
                        let is_up = i.operstate.value() == Some(&OperState::Up);
                        let known = p.oper.is_value() && i.operstate.is_value();
                        if reset {
                            self.event(
                                ts,
                                Severity::Warning,
                                format!("{name}: interface was re-created between samples (statistics or carrier counter went backwards; driver reset or hot-replug)"),
                                &name,
                                Some(EventTag::DriverReset),
                                "iface-reset",
                            );
                        } else if known && was_up && !is_up {
                            self.event(
                                ts,
                                Severity::Warning,
                                format!(
                                    "{name}: link went down ({:?} -> {:?})",
                                    p.oper.value().unwrap_or(&OperState::Unknown),
                                    i.operstate.value().unwrap_or(&OperState::Unknown)
                                ),
                                &name,
                                Some(EventTag::NetLinkDown),
                                "link-down",
                            );
                        } else if known && !was_up && is_up {
                            self.event(ts, Severity::Notice, format!("{name}: link came up"), &name, None, "link-up");
                        } else if let (Some(a), Some(b)) = (p.carrier_changes, cc) {
                            // A flap that completed between two samples leaves the state unchanged but bumps the counter.
                            if b > a && known && was_up == is_up {
                                self.event(
                                    ts,
                                    Severity::Warning,
                                    format!(
                                        "{name}: carrier changed {} between samples (link flapped)",
                                        crate::util::counted(b - a, "time", "times")
                                    ),
                                    &name,
                                    Some(EventTag::NetLinkDown),
                                    "carrier-flap",
                                );
                            }
                        }
                    }
                    self.prev
                        .insert(name, IfSnap { at: now, oper: i.operstate, carrier_changes: cc, counters: i.counters });
                }
                self.primed = true;
            }
        }

        if self.config.probe_gateway && !cancel.is_cancelled() {
            self.probe_gateway(ts, cancel, &mut out);
        }
        if self.config.probe_dns && !cancel.is_cancelled() {
            self.probe_dns(ts, cancel, &mut out);
        }
        if self.config.probe_gateway {
            let watcher = self.watcher.get_or_insert_with(|| RouteWatcher::new(&self.root));
            let changes = watcher.poll();
            for c in changes {
                self.event(ts, Severity::Warning, c.detail, "routing", None, "route-change");
            }
        }
        out
    }

    fn probe_gateway(&mut self, ts: Timestamp, cancel: &CancelToken, out: &mut Vec<Sample>) {
        let target = RouteTable::read(&self.root).gateway_target(
            &self.root,
            self.config.gateway,
            self.config.gateway_iface.as_deref(),
        );
        let Reading::Value(target) = target else {
            out.push(Sample::new(
                ts,
                MetricId::new("net.gateway.reachable"),
                Reading::missing_with(Unavailable::NotPresent, "no default gateway"),
            ));
            return;
        };
        let addr = target.address;
        if self.gw_prober.as_ref().is_none_or(|(a, _)| *a != addr) {
            match make_prober_scoped(
                &self.root,
                addr,
                target.scope_id,
                self.config.probe_method,
                self.config.gateway_tcp_port,
            ) {
                Ok(c) => self.gw_prober = Some((addr, c.prober)),
                Err(m) => {
                    out.push(Sample::new(ts, MetricId::new("net.gateway.reachable"), Reading::Unavailable(m)));
                    return;
                }
            }
        }
        let timeout = self.config.probe_timeout;
        let r =
            self.gw_prober.as_mut().map_or(ProbeResult::Error("no prober".into()), |(_, p)| p.probe(timeout, cancel));
        if r == ProbeResult::Cancelled {
            return;
        }
        let rtt = r.rtt();
        out.push(Sample::new(
            ts,
            MetricId::new("net.gateway.reachable"),
            Reading::Value(if rtt.is_some() { 1.0 } else { 0.0 }),
        ));
        out.push(Sample::new(
            ts,
            MetricId::new("net.gateway.rtt"),
            rtt.map_or_else(
                || Reading::missing_with(Unavailable::NotSampled, "probe lost"),
                |d| Reading::finite(d.as_secs_f64() * 1000.0),
            ),
        ));
        let edge = self.gw_tracker.update(rtt.is_some(), ts, self.config.failure_threshold);
        match edge {
            Some(PeriodEdge::Started { since, failures }) => {
                self.event(
                    since,
                    Severity::Warning,
                    format!("gateway {addr} unreachable ({failures} consecutive probes lost)"),
                    "gateway",
                    None,
                    "gateway-unreachable",
                );
            }
            Some(PeriodEdge::Ended { since, failed_probes }) => {
                let secs = (ts.wall_ms - since.wall_ms) as f64 / 1000.0;
                self.event(
                    ts,
                    Severity::Notice,
                    format!("gateway {addr} reachable again after {secs:.1} s ({failed_probes} probes lost)"),
                    "gateway",
                    None,
                    "gateway-restored",
                );
            }
            None => {}
        }
    }

    fn probe_dns(&mut self, ts: Timestamp, cancel: &CancelToken, out: &mut Vec<Sample>) {
        let server =
            self.config.dns_servers.first().copied().or_else(|| {
                read_dns_config(&self.root, None).probe_socket_addrs(&self.root, 53).addrs.first().copied()
            });
        let Some(server) = server else {
            out.push(Sample::new(
                ts,
                MetricId::new("net.dns.ok"),
                Reading::missing_with(
                    Unavailable::NotPresent,
                    "no queryable DNS server configured (IPv6 link-local servers need a known interface)",
                ),
            ));
            return;
        };
        let name = self
            .config
            .dns_name
            .clone()
            .unwrap_or_else(|| format!("hypsicare-{:08x}.invalid", crate::dns::random_u32()));
        let r = query_udp(server, &name, RecordType::A, self.config.probe_timeout, cancel);
        if r.outcome == DnsOutcome::Cancelled {
            return;
        }
        // NXDOMAIN/NODATA is a healthy resolver answering. Timeout, SERVFAIL, garbage and local I/O errors are failures.
        let ok = r.outcome.server_responded() && !matches!(r.outcome, DnsOutcome::ServerError(_));
        out.push(Sample::new(ts, MetricId::new("net.dns.ok"), Reading::Value(if ok { 1.0 } else { 0.0 })));
        out.push(Sample::new(
            ts,
            MetricId::new("net.dns.resolve_ms"),
            if ok {
                Reading::finite(r.elapsed_ms)
            } else {
                Reading::missing_with(Unavailable::NotSampled, format!("query failed: {:?}", r.outcome))
            },
        ));
        match self.dns_tracker.update(ok, ts, self.config.failure_threshold) {
            Some(PeriodEdge::Started { since, failures }) => {
                self.event(
                    since,
                    Severity::Warning,
                    format!(
                        "DNS resolver {server} not answering ({failures} consecutive failures, last: {:?})",
                        r.outcome
                    ),
                    "dns",
                    None,
                    "dns-failing",
                );
            }
            Some(PeriodEdge::Ended { since, failed_probes }) => {
                let secs = (ts.wall_ms - since.wall_ms) as f64 / 1000.0;
                self.event(
                    ts,
                    Severity::Notice,
                    format!("DNS resolver {server} answering again after {secs:.1} s ({failed_probes} failures)"),
                    "dns",
                    None,
                    "dns-restored",
                );
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::ScriptedProber;
    use crate::testkit::{FakeDns, LossyUdpProxy};
    use std::net::Ipv4Addr;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn interface_names_that_embed_an_address_get_opaque_ids() {
        // the same helper the sysfs collector uses, so the two sources of one interface agree
        assert_eq!(if_metric("eth0", "rx_bps").as_str(), "net.eth0.rx_bps");
        for name in ["enx00e04c680123", "wlx0013ef123456", "alice-vpn"] {
            let id = if_metric(name, "rx_bps");
            assert!(
                !id.as_str().contains("00e04c") && !id.as_str().contains("0013ef") && !id.as_str().contains("alice")
            );
            assert_eq!(id.as_str(), format!("net.{}.rx_bps", MetricId::net_segment(name)));
        }
        let m = NetMonitor::new(&SysRoot::real());
        let d = m.metric_descs(&["enx00e04c680123".to_string()]);
        assert!(d.iter().any(|d| d.label.starts_with("enx00e04c680123 ")), "readable name stays in the label");
        assert!(d.iter().filter(|d| d.id.as_str().starts_with("net.if")).all(|d| !d.id.as_str().contains("00e04c")));
    }

    fn set_if(root: &Path, oper: &str, carrier: u64, changes: u64, rx: u64, tx: u64) {
        write(root, "sys/class/net/eth0/type", "1\n");
        write(root, "sys/class/net/eth0/device/x", "");
        write(root, "sys/class/net/eth0/operstate", oper);
        write(root, "sys/class/net/eth0/carrier", &format!("{carrier}\n"));
        write(root, "sys/class/net/eth0/carrier_changes", &format!("{changes}\n"));
        write(root, "sys/class/net/eth0/statistics/rx_bytes", &format!("{rx}\n"));
        write(root, "sys/class/net/eth0/statistics/tx_bytes", &format!("{tx}\n"));
        write(root, "sys/class/net/eth0/statistics/rx_errors", "3\n");
        write(root, "sys/class/net/lo/type", "772\n");
    }

    fn get<'a>(s: &'a [Sample], id: &str) -> &'a Reading<f64> {
        &s.iter().find(|x| x.metric.as_str() == id).unwrap_or_else(|| panic!("missing metric {id}")).value
    }

    fn ts(ms: i64) -> Timestamp {
        Timestamp::new(1_700_000_000_000 + ms, (ms as u64) * 1_000_000)
    }

    #[test]
    fn rates_link_events_and_flaps() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        set_if(r, "up\n", 1, 2, 1000, 500);
        let mut m = NetMonitor::new(&SysRoot::new(r));
        let t0 = Instant::now();
        let c = CancelToken::new();
        let s1 = m.sample_at(t0, ts(0), &c);
        assert_eq!(get(&s1, "net.eth0.link_up"), &Reading::Value(1.0));
        assert!(get(&s1, "net.eth0.rx_bps").is_unavailable(), "first sample has no rate");
        assert!(s1.iter().all(|s| !s.metric.as_str().contains(".lo.")), "loopback is skipped");
        assert!(m.drain_events().is_empty());

        set_if(r, "up\n", 1, 2, 3000, 500);
        let s2 = m.sample_at(t0 + Duration::from_secs(2), ts(2000), &c);
        assert_eq!(get(&s2, "net.eth0.rx_bps"), &Reading::Value(1000.0));
        assert_eq!(get(&s2, "net.eth0.tx_bps"), &Reading::Value(0.0));
        assert_eq!(get(&s2, "net.eth0.rx_errors"), &Reading::Value(3.0));
        assert!(get(&s2, "net.eth0.tx_errors").is_unavailable());

        // Flap between samples: state unchanged, counter +2.
        set_if(r, "up\n", 1, 4, 3500, 500);
        m.sample_at(t0 + Duration::from_secs(4), ts(4000), &c);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert!(ev[0].message.contains("flapped") && ev[0].tags.contains(&EventTag::NetLinkDown));
        assert_eq!(ev[0].source, EventSource::Network);
        assert_eq!(ev[0].component.as_deref(), Some("eth0"));

        // Link down.
        set_if(r, "down\n", 0, 5, 3500, 500);
        let s = m.sample_at(t0 + Duration::from_secs(6), ts(6000), &c);
        assert_eq!(get(&s, "net.eth0.link_up"), &Reading::Value(0.0));
        let ev = m.drain_events();
        assert_eq!(ev.len(), 1);
        assert!(
            ev[0].message.contains("went down")
                && ev[0].severity == Severity::Warning
                && ev[0].tags == vec![EventTag::NetLinkDown]
        );
        // And up again.
        set_if(r, "up\n", 1, 6, 3500, 500);
        m.sample_at(t0 + Duration::from_secs(8), ts(8000), &c);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 1);
        assert!(ev[0].message.contains("came up") && ev[0].tags.is_empty());
        // Event origins are unique so findings can point back at them.
        assert!(m.drain_events().is_empty());
    }

    #[test]
    fn a_vanishing_and_returning_interface_leaves_events() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        set_if(r, "up\n", 1, 5, 10_000, 5_000);
        let mut m = NetMonitor::new(&SysRoot::new(r));
        let (t0, c) = (Instant::now(), CancelToken::new());
        m.sample_at(t0, ts(0), &c);
        assert!(m.drain_events().is_empty());

        // The netdev is unregistered (USB NIC unplugged / driver reset).
        std::fs::remove_dir_all(r.join("sys/class/net/eth0")).unwrap();
        let s = m.sample_at(t0 + Duration::from_secs(2), ts(2000), &c);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert!(ev[0].message.contains("disappeared") && ev[0].tags == vec![EventTag::NetLinkDown]);
        assert_eq!(ev[0].component.as_deref(), Some("eth0"));
        assert!(s.iter().all(|x| !x.metric.as_str().starts_with("net.eth0.")), "no samples for a missing device");
        assert!(!m.prev.contains_key("eth0"), "vanished names are dropped from the state");
        // Still gone: no repeated event.
        m.sample_at(t0 + Duration::from_secs(4), ts(4000), &c);
        assert!(m.drain_events().is_empty());

        // It comes back with fresh counters.
        set_if(r, "up\n", 1, 1, 100, 50);
        m.sample_at(t0 + Duration::from_secs(6), ts(6000), &c);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert!(ev[0].message.contains("reappeared") && ev[0].tags == vec![EventTag::DriverReset], "{ev:?}");
        assert!(m.drain_events().is_empty());
    }

    #[test]
    fn re_creation_between_two_samples_is_detected_from_backwards_counters() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        set_if(r, "up\n", 1, 5, 10_000, 5_000);
        let mut m = NetMonitor::new(&SysRoot::new(r));
        let (t0, c) = (Instant::now(), CancelToken::new());
        m.sample_at(t0, ts(0), &c);
        // Unregistered and registered again inside one sampling interval: same name, state up, counters reset.
        set_if(r, "up\n", 1, 1, 100, 50);
        let s = m.sample_at(t0 + Duration::from_secs(2), ts(2000), &c);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert!(ev[0].message.contains("re-created") && ev[0].tags == vec![EventTag::DriverReset], "{ev:?}");
        assert!(get(&s, "net.eth0.rx_bps").is_unavailable(), "a reset is still not a negative rate");
    }

    #[test]
    fn hot_plugged_interfaces_are_announced_after_the_first_sample() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        set_if(r, "up\n", 1, 1, 1, 1);
        let mut m = NetMonitor::new(&SysRoot::new(r));
        let (t0, c) = (Instant::now(), CancelToken::new());
        m.sample_at(t0, ts(0), &c);
        assert!(m.drain_events().is_empty(), "the first listing only primes the state");
        write(r, "sys/class/net/usb0/type", "1\n");
        write(r, "sys/class/net/usb0/operstate", "up\n");
        m.sample_at(t0 + Duration::from_secs(2), ts(2000), &c);
        let ev = m.drain_events();
        assert!(ev.iter().any(|e| e.message.contains("usb0") && e.message.contains("appeared")), "{ev:?}");
    }

    #[test]
    fn unscoped_link_local_resolver_is_not_probed_and_never_a_dns_failure_period() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "etc/resolv.conf", "nameserver fe80::1\n");
        let cfg =
            MonitorConfig { probe_dns: true, probe_timeout: Duration::from_millis(100), ..MonitorConfig::default() };
        let mut m = NetMonitor::with_config(&SysRoot::new(d.path()), cfg);
        let c = CancelToken::new();
        let t0 = Instant::now();
        for i in 0..5 {
            let s = m.sample_at(t0 + Duration::from_secs(i), ts(i as i64 * 1000), &c);
            let ok = get(&s, "net.dns.ok");
            assert_eq!(ok.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent), "{ok:?}");
        }
        assert!(m.drain_events().is_empty(), "no spurious dns-failing event");
    }

    #[test]
    fn counter_reset_is_not_a_negative_rate() {
        let d = tempfile::tempdir().unwrap();
        set_if(d.path(), "up\n", 1, 1, 9_000_000, 0);
        let mut m = NetMonitor::new(&SysRoot::new(d.path()));
        let t0 = Instant::now();
        m.sample_at(t0, ts(0), &CancelToken::new());
        set_if(d.path(), "up\n", 1, 1, 100, 0);
        let s = m.sample_at(t0 + Duration::from_secs(1), ts(1000), &CancelToken::new());
        assert!(get(&s, "net.eth0.rx_bps").is_unavailable());
    }

    #[test]
    fn missing_sysfs_is_reported_not_swallowed() {
        let d = tempfile::tempdir().unwrap();
        let mut m = NetMonitor::new(&SysRoot::new(d.path()));
        let s = m.sample();
        assert_eq!(s.len(), 1);
        assert!(s[0].value.is_unavailable());
    }

    #[test]
    fn gateway_unreachable_period_start_and_end() {
        let d = tempfile::tempdir().unwrap();
        set_if(d.path(), "up\n", 1, 1, 0, 0);
        let script = vec![
            ProbeResult::Reply(Duration::from_millis(2)),
            ProbeResult::Timeout,
            ProbeResult::Timeout,
            ProbeResult::Timeout,
            ProbeResult::Timeout,
            ProbeResult::Reply(Duration::from_millis(3)),
        ];
        let cfg = MonitorConfig {
            probe_gateway: true,
            gateway: Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            ..MonitorConfig::default()
        };
        let gw = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let mut m = NetMonitor::with_config(&SysRoot::new(d.path()), cfg)
            .with_gateway_prober(gw, Box::new(ScriptedProber::new(script)));
        let t0 = Instant::now();
        let c = CancelToken::new();
        let mut reach = Vec::new();
        for i in 0..6 {
            let s = m.sample_at(t0 + Duration::from_secs(i), ts(i as i64 * 1000), &c);
            reach.push(get(&s, "net.gateway.reachable").value().copied());
            if i == 1 {
                assert!(get(&s, "net.gateway.rtt").is_unavailable(), "a lost probe has no RTT, not 0");
            }
        }
        assert_eq!(reach, vec![Some(1.0), Some(0.0), Some(0.0), Some(0.0), Some(0.0), Some(1.0)]);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert!(ev[0].message.contains("unreachable") && ev[0].message.contains("3 consecutive"));
        assert_eq!(ev[0].ts, ts(1000), "period starts at the first lost probe, not when the threshold was reached");
        assert!(ev[1].message.contains("reachable again after 4.0 s (4 probes lost)"), "{}", ev[1].message);
    }

    #[test]
    fn dns_failure_period_with_a_lossy_path() {
        let d = tempfile::tempdir().unwrap();
        set_if(d.path(), "up\n", 1, 1, 0, 0);
        let dns = FakeDns::start(&[]);
        let proxy = LossyUdpProxy::start(dns.addr());
        let cfg = MonitorConfig {
            probe_dns: true,
            dns_servers: vec![proxy.addr()],
            probe_timeout: Duration::from_millis(150),
            failure_threshold: 2,
            ..MonitorConfig::default()
        };
        let mut m = NetMonitor::with_config(&SysRoot::new(d.path()), cfg);
        let c = CancelToken::new();
        let t0 = Instant::now();
        let s = m.sample_at(t0, ts(0), &c);
        assert_eq!(get(&s, "net.dns.ok"), &Reading::Value(1.0), "NXDOMAIN is a healthy answer");
        assert!(get(&s, "net.dns.resolve_ms").is_value());
        proxy.knobs.blackhole.store(true, Ordering::Relaxed);
        m.sample_at(t0, ts(1000), &c);
        let s = m.sample_at(t0, ts(2000), &c);
        assert_eq!(get(&s, "net.dns.ok"), &Reading::Value(0.0));
        assert!(get(&s, "net.dns.resolve_ms").is_unavailable());
        proxy.knobs.blackhole.store(false, Ordering::Relaxed);
        m.sample_at(t0, ts(3000), &c);
        let ev = m.drain_events();
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert!(ev[0].message.contains("not answering") && ev[0].component.as_deref() == Some("dns"));
        assert!(ev[1].message.contains("answering again"));
    }

    #[test]
    fn passive_monitor_sends_nothing() {
        let d = tempfile::tempdir().unwrap();
        set_if(d.path(), "up\n", 1, 1, 0, 0);
        let dns = FakeDns::start(&[]);
        let mut m = NetMonitor::with_config(
            &SysRoot::new(d.path()),
            MonitorConfig { dns_servers: vec![dns.addr()], ..MonitorConfig::default() },
        );
        m.sample();
        m.sample();
        assert_eq!(dns.knobs.seen.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn metric_table_matches_emitted_ids() {
        let d = tempfile::tempdir().unwrap();
        set_if(d.path(), "up\n", 1, 1, 0, 0);
        let mut m = NetMonitor::new(&SysRoot::new(d.path()));
        let descs = m.metric_descs(&["eth0".to_string()]);
        let emitted = m.sample();
        for s in &emitted {
            assert!(descs.iter().any(|d| d.id == s.metric), "undescribed metric {}", s.metric);
            assert!(s.metric.is_well_formed());
        }
    }
}
