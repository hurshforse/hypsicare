//! Network interface collector: `/sys/class/net/<if>/...`.
//!
//! Per interface `IF` (name sanitised for the id):
//!
//! | metric id | unit | notes |
//! |---|---|---|
//! | `net.IF.rx_bps` / `tx_bps` | B/s | `statistics/{rx,tx}_bytes` deltas |
//! | `net.IF.rx_pps` / `tx_pps` | /s | packets |
//! | `net.IF.rx_errs` / `tx_errs` / `rx_drops` / `tx_drops` | /s | error and drop rates |
//! | `net.IF.carrier` | 0/1 | link detected (`carrier`; an administratively down interface reads as 0) |
//! | `net.IF.up` | 0/1 | `operstate == up`; `Unsupported` for `unknown` (tunnels, loopback) |
//! | `net.IF.carrier_changes` | count | `carrier_changes` |
//! | `net.IF.speed` | bit/s | `speed`; `Unsupported` when the driver reports none (virtual, no link) |
//! | `net.IF.duplex_full` | 0/1 | `duplex`; `Unsupported` when unknown |
//!
//! Interfaces that appear later are added; one that disappears keeps its metrics as `Unavailable(NotPresent)`.

use crate::collector::Collector;
use crate::delta::DeltaTracker;
use crate::util::{Out, desc, to_f64};
use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Unavailable, Unit};
use std::collections::HashSet;

const NET_DIR: &str = "/sys/class/net";
const COUNTERS: [&str; 8] =
    ["rx_bytes", "tx_bytes", "rx_packets", "tx_packets", "rx_errors", "tx_errors", "rx_dropped", "tx_dropped"];

/// Static facts about one interface.
#[derive(Debug, Clone, PartialEq)]
pub struct NetIfInfo {
    /// Interface name as the kernel reports it.
    pub name: String,
    /// `operstate` text (`up`, `down`, `unknown`, ...).
    pub operstate: Reading<String>,
    /// Link speed in Mbit/s.
    pub speed_mbps: Reading<u64>,
    /// `full`, `half` or `unknown`.
    pub duplex: Reading<String>,
    /// MTU in bytes.
    pub mtu: Reading<u64>,
    /// Whether `/sys/class/net/<if>/wireless` exists.
    pub wireless: bool,
}

#[derive(Debug)]
struct Iface {
    name: String,
    seg: String,
    tracker: DeltaTracker<8>,
}

impl Iface {
    fn id(&self, what: &str) -> MetricId {
        MetricId(format!("net.{}.{what}", self.seg))
    }
}

/// Samples every network interface under `/sys/class/net`.
#[derive(Debug)]
pub struct NetCollector {
    root: SysRoot,
    ifaces: Vec<Iface>,
}

const RATE_IDS: [(&str, usize, Unit, &str); 8] = [
    ("rx_bps", 0, Unit::BytesPerSec, "received bytes/s"),
    ("tx_bps", 1, Unit::BytesPerSec, "transmitted bytes/s"),
    ("rx_pps", 2, Unit::CountPerSec, "received packets/s"),
    ("tx_pps", 3, Unit::CountPerSec, "transmitted packets/s"),
    ("rx_errs", 4, Unit::CountPerSec, "receive errors/s"),
    ("tx_errs", 5, Unit::CountPerSec, "transmit errors/s"),
    ("rx_drops", 6, Unit::CountPerSec, "receive drops/s"),
    ("tx_drops", 7, Unit::CountPerSec, "transmit drops/s"),
];

impl NetCollector {
    /// Lists the interfaces present now.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        let mut c = Self { root: root.clone(), ifaces: Vec::new() };
        c.discover();
        c
    }

    fn discover(&mut self) {
        let Some(names) = self.root.list_dir(NET_DIR).into_value() else { return };
        let mut used: HashSet<String> = self.ifaces.iter().map(|i| i.seg.clone()).collect();
        for name in names {
            if self.ifaces.iter().any(|i| i.name == name) {
                continue;
            }
            let base = MetricId::net_segment(&name);
            let mut seg = base.clone();
            let mut n = 2;
            while used.contains(&seg) {
                seg = format!("{base}_{n}");
                n += 1;
            }
            used.insert(seg.clone());
            self.ifaces.push(Iface { name, seg, tracker: DeltaTracker::new() });
        }
    }

    /// Static information (state, speed, duplex, MTU) for every interface currently present.
    #[must_use]
    pub fn interfaces(&self) -> Vec<NetIfInfo> {
        self.ifaces
            .iter()
            .filter(|i| self.root.is_dir(format!("{NET_DIR}/{}", i.name)))
            .map(|i| {
                let base = format!("{NET_DIR}/{}", i.name);
                NetIfInfo {
                    name: i.name.clone(),
                    operstate: self.root.read_trimmed(format!("{base}/operstate")),
                    speed_mbps: self.speed_mbps(&base),
                    duplex: self.duplex(&base),
                    mtu: self.root.read_u64(format!("{base}/mtu")),
                    wireless: self.root.exists(format!("{base}/wireless")),
                }
            })
            .collect()
    }

    fn speed_mbps(&self, base: &str) -> Reading<u64> {
        match self.root.read_i64(format!("{base}/speed")) {
            Reading::Value(v) if v > 0 => Reading::Value(v as u64),
            Reading::Value(_) => Reading::Unavailable(Missing::unsupported("driver reports no link speed")),
            // EINVAL: no link or virtual device
            Reading::Unavailable(m) if m.kind == Unavailable::Error => {
                Reading::Unavailable(Missing::unsupported("link speed not available (no link or virtual device)"))
            }
            Reading::Unavailable(m) => Reading::Unavailable(m),
        }
    }

    fn duplex(&self, base: &str) -> Reading<String> {
        match self.root.read_trimmed(format!("{base}/duplex")) {
            Reading::Value(v) if v == "full" || v == "half" => Reading::Value(v),
            Reading::Value(_) => Reading::Unavailable(Missing::unsupported("duplex unknown")),
            Reading::Unavailable(m) if m.kind == Unavailable::Error => {
                Reading::Unavailable(Missing::unsupported("duplex not available (no link or virtual device)"))
            }
            Reading::Unavailable(m) => Reading::Unavailable(m),
        }
    }

    fn read_counters(&self, name: &str) -> Reading<[u64; 8]> {
        let mut v = [0u64; 8];
        for (slot, f) in v.iter_mut().zip(COUNTERS) {
            match self.root.read_u64(format!("{NET_DIR}/{name}/statistics/{f}")) {
                Reading::Value(x) => *slot = x,
                Reading::Unavailable(m) => return Reading::Unavailable(m),
            }
        }
        Reading::Value(v)
    }

    fn sample_state(&self, out: &mut Out, i: &Iface) {
        let base = format!("{NET_DIR}/{}", i.name);
        let oper = self.root.read_trimmed(format!("{base}/operstate"));
        let up = oper.as_ref().and_then(|s| match s.as_str() {
            "up" => Reading::Value(1.0),
            "down" | "lowerlayerdown" | "notpresent" | "dormant" | "testing" => Reading::Value(0.0),
            _ => Reading::Unavailable(Missing::unsupported("operstate `unknown` (no carrier detection)")),
        });
        out.put(&i.id("up"), up);
        let carrier = match self.root.read_u64(format!("{base}/carrier")) {
            Reading::Value(v) => Reading::Value(if v == 0 { 0.0 } else { 1.0 }),
            // reading `carrier` fails with EINVAL while the interface is administratively down
            Reading::Unavailable(m) if m.kind == Unavailable::Error && oper.value().is_some_and(|s| s == "down") => {
                Reading::Value(0.0)
            }
            Reading::Unavailable(m) => Reading::Unavailable(m),
        };
        out.put(&i.id("carrier"), carrier);
        out.put(&i.id("carrier_changes"), to_f64(self.root.read_u64(format!("{base}/carrier_changes"))));
        out.put(&i.id("speed"), self.speed_mbps(&base).and_then(|m| Reading::finite(m as f64 * 1e6)));
        out.put(&i.id("duplex_full"), self.duplex(&base).map(|d| if d == "full" { 1.0 } else { 0.0 }));
    }

    fn sample_rates(&mut self, out: &mut Out) {
        for idx in 0..self.ifaces.len() {
            // stamped right before this interface's counters are read
            let read_ts = crate::util::now();
            let counters = self.read_counters(&self.ifaces[idx].name);
            let delta = self.ifaces[idx].tracker.update_reading(read_ts, counters);
            let i = &self.ifaces[idx];
            for (id, n, _, _) in RATE_IDS {
                let r = match &delta {
                    Reading::Value(d) => Reading::finite(d.rate(n)),
                    Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
                };
                out.put(&i.id(id), r);
            }
        }
    }
}

impl Collector for NetCollector {
    fn name(&self) -> &'static str {
        "net"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        let mut d = Vec::new();
        for i in &self.ifaces {
            let src = format!("{NET_DIR}/{}", i.name);
            for (id, _, unit, what) in RATE_IDS {
                d.push(desc(
                    &i.id(id),
                    unit,
                    format!("{} {what}", i.name),
                    format!("{src}/statistics"),
                    Confidence::Verified,
                ));
            }
            for (id, unit, what, file) in [
                ("carrier", Unit::None, "link detected", "carrier"),
                ("up", Unit::None, "operationally up", "operstate"),
                ("carrier_changes", Unit::Count, "carrier changes", "carrier_changes"),
                ("speed", Unit::BitsPerSec, "negotiated speed", "speed"),
                ("duplex_full", Unit::None, "full duplex", "duplex"),
            ] {
                d.push(desc(
                    &i.id(id),
                    unit,
                    format!("{} {what}", i.name),
                    format!("{src}/{file}"),
                    Confidence::Verified,
                ));
            }
        }
        d
    }

    fn sample(&mut self) -> Vec<Sample> {
        self.discover();
        let mut out = Out::new();
        self.sample_rates(&mut out);
        for i in &self.ifaces {
            self.sample_state(&mut out, i);
        }
        out.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    fn val(s: &[Sample], id: &str) -> Reading<f64> {
        s.iter().find(|x| x.metric.0 == id).unwrap_or_else(|| panic!("no sample {id}")).value.clone()
    }

    fn put_if(f: &Fixture, name: &str, rx: u64, tx: u64) {
        let b = format!("/sys/class/net/{name}");
        for (k, v) in [
            ("rx_bytes", rx),
            ("tx_bytes", tx),
            ("rx_packets", rx / 100),
            ("tx_packets", tx / 100),
            ("rx_errors", 0),
            ("tx_errors", 0),
            ("rx_dropped", 0),
            ("tx_dropped", 0),
        ] {
            f.put(&format!("{b}/statistics/{k}"), &format!("{v}\n"));
        }
    }

    #[test]
    fn rates_reset_and_unplug() {
        let f = Fixture::empty();
        put_if(&f, "enp5s0", 1_000, 2_000);
        f.put("/sys/class/net/enp5s0/operstate", "up\n");
        f.put("/sys/class/net/enp5s0/carrier", "1\n");
        f.put("/sys/class/net/enp5s0/carrier_changes", "3\n");
        f.put("/sys/class/net/enp5s0/speed", "2500\n");
        f.put("/sys/class/net/enp5s0/duplex", "full\n");
        let mut c = NetCollector::new(&f.root());
        let a = c.sample();
        assert_eq!(val(&a, "net.enp5s0.rx_bps").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        assert_eq!(val(&a, "net.enp5s0.speed"), Reading::Value(2.5e9));
        assert_eq!(val(&a, "net.enp5s0.carrier_changes"), Reading::Value(3.0));
        assert_eq!(val(&a, "net.enp5s0.duplex_full"), Reading::Value(1.0));
        put_if(&f, "enp5s0", 1_000_000, 2_000);
        std::thread::sleep(std::time::Duration::from_millis(25));
        let b = c.sample();
        let rx = val(&b, "net.enp5s0.rx_bps").into_value().expect("rx");
        assert!(rx > 1e6 && rx < 1e8, "{rx}");
        assert_eq!(val(&b, "net.enp5s0.tx_bps"), Reading::Value(0.0)); // idle but readable: a real zero
        // counter reset
        put_if(&f, "enp5s0", 10, 10);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(
            val(&c.sample(), "net.enp5s0.rx_bps").missing_reason().map(|m| m.kind),
            Some(Unavailable::NotSampled)
        );
        // unplug: remove the whole interface
        std::fs::remove_dir_all(f.root().path("/sys/class/net/enp5s0")).expect("rm");
        let g = c.sample();
        assert_eq!(val(&g, "net.enp5s0.rx_bps").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert_eq!(val(&g, "net.enp5s0.carrier").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn virtual_and_down_interfaces() {
        let f = Fixture::empty();
        put_if(&f, "lo", 0, 0);
        f.put("/sys/class/net/lo/operstate", "unknown\n");
        f.put("/sys/class/net/lo/speed", "-1\n");
        put_if(&f, "wlan0", 0, 0);
        f.put("/sys/class/net/wlan0/operstate", "down\n");
        let mut c = NetCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "net.lo.up").missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(val(&s, "net.lo.speed").missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(val(&s, "net.wlan0.up"), Reading::Value(0.0));
        // carrier file absent entirely: not present, never 0
        assert_eq!(val(&s, "net.wlan0.carrier").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        let info = c.interfaces();
        assert_eq!(info.len(), 2);
    }

    #[test]
    fn identifying_interface_names_never_reach_ids() {
        let f = Fixture::empty();
        for n in ["enx00e04c680123", "wlx0013ef123456", "alice-vpn", "enp4s0", "eth0"] {
            put_if(&f, n, 1, 1);
        }
        let mut c = NetCollector::new(&f.root());
        let ids: Vec<String> = c.sample().into_iter().map(|x| x.metric.0).collect();
        let descs = c.describe();
        for bad in ["00e04c", "0013ef", "alice", "enx", "wlx"] {
            assert!(!ids.iter().any(|i| i.contains(bad)), "{bad} in an id");
            assert!(!descs.iter().any(|d| d.id.0.contains(bad)), "{bad} in a described id");
        }
        // plain kernel names stay readable, and the readable name is in the label
        assert!(ids.iter().any(|i| i.starts_with("net.enp4s0.")) && ids.iter().any(|i| i.starts_with("net.eth0.")));
        let seg = MetricId::net_segment("enx00e04c680123");
        assert!(descs.iter().any(|d| d.id.0 == format!("net.{seg}.rx_bps") && d.label.contains("enx00e04c680123")));
    }

    #[test]
    fn hotplug_adds_interface_and_ids_unique() {
        let f = Fixture::empty();
        put_if(&f, "eth0.100", 1, 1);
        put_if(&f, "eth0_100", 1, 1);
        let mut c = NetCollector::new(&f.root());
        put_if(&f, "usb0", 1, 1);
        let s = c.sample();
        assert!(s.iter().any(|x| x.metric.0.starts_with("net.usb0.")));
        let d = c.describe();
        let set: HashSet<_> = d.iter().map(|d| &d.id).collect();
        assert_eq!(set.len(), d.len());
        assert!(d.iter().all(|d| d.id.is_well_formed()));
    }

    #[test]
    fn garbage_counter_is_error() {
        let f = Fixture::empty();
        put_if(&f, "eth0", 1, 1);
        f.put("/sys/class/net/eth0/statistics/rx_bytes", "lots\n");
        let mut c = NetCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "net.eth0.rx_bps").missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    }

    mod garbage {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]
            #[test]
            fn arbitrary_file_contents_never_panic_or_yield_bad_numbers(
                counter in ".{0,40}", oper in ".{0,20}", speed in ".{0,20}", duplex in ".{0,20}", carrier in ".{0,10}",
            ) {
                let f = Fixture::empty();
                put_if(&f, "eth0", 5, 5);
                f.put("/sys/class/net/eth0/statistics/rx_bytes", &counter);
                f.put("/sys/class/net/eth0/operstate", &oper);
                f.put("/sys/class/net/eth0/speed", &speed);
                f.put("/sys/class/net/eth0/duplex", &duplex);
                f.put("/sys/class/net/eth0/carrier", &carrier);
                let mut c = NetCollector::new(&f.root());
                for _ in 0..2 {
                    for s in c.sample() {
                        if let Reading::Value(v) = s.value {
                            prop_assert!(v.is_finite() && v >= 0.0, "{} = {v}", s.metric.0);
                        }
                    }
                }
            }
        }
    }
}
