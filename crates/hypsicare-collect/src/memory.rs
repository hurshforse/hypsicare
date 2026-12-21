//! Memory collector: `/proc/meminfo`, zram, hugepages and pressure-stall information (PSI).
//!
//! | metric id | unit | notes |
//! |---|---|---|
//! | `mem.total`, `mem.free`, `mem.available`, `mem.buffers`, `mem.cached`, `mem.shmem`, `mem.slab` | B | `/proc/meminfo` |
//! | `mem.used` | B | `MemTotal - MemAvailable` (what applications and the kernel cannot give back) |
//! | `mem.dirty`, `mem.writeback` | B | pages waiting for / undergoing write-back |
//! | `swap.total`, `swap.free`, `swap.used`, `swap.cached` | B | |
//! | `mem.hugepages.total` / `.free` / `.reserved` / `.surplus` / `.size` | count / B | |
//! | `mem.zram.disksize` / `.orig_data` / `.compressed` / `.mem_used` | B | summed over all `/sys/block/zram*` |
//! | `psi.<cpu|memory|io>.<some|full>.avg10` / `.avg60` | % | `/proc/pressure/*`; `Unsupported` on kernels without PSI |
//! | `mem.edac.ce_count` / `.ue_count` | count | corrected / uncorrected ECC errors summed over all EDAC memory controllers; `Unsupported` without an EDAC driver (typical for non-ECC desktops) |
//! | `mem.edac.mc<N>.ce_count` / `.ue_count` | count | the same per memory controller (`/sys/devices/system/edac/mc/mc<N>`); a controller that disappears reports `NotPresent` |

use crate::collector::Collector;
use crate::util::{Out, desc, id_of, not_present_as};
use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Unavailable, Unit};
use std::collections::HashMap;

/// Parses `/proc/meminfo` into `key -> value` (values of `kB` lines are converted to bytes; plain counts such
/// as `HugePages_Total` are kept as they are). Lines that do not parse are skipped.
pub(crate) fn parse_meminfo(text: &str) -> HashMap<String, u64> {
    let mut m = HashMap::new();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else { continue };
        let mut it = rest.split_ascii_whitespace();
        let Some(num) = it.next().and_then(|t| t.parse::<u64>().ok()) else { continue };
        let v = match it.next() {
            Some("kB") => match num.checked_mul(1024) {
                Some(v) => v,
                None => continue,
            },
            _ => num,
        };
        m.insert(key.to_string(), v);
    }
    m
}

/// One `(avg10, avg60)` pair of a PSI line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PsiLine {
    pub(crate) avg10: f64,
    pub(crate) avg60: f64,
}

/// Parses `some avg10=0.00 avg60=0.00 avg300=0.00 total=0` style files into `("some"|"full") -> PsiLine`.
pub(crate) fn parse_psi(text: &str) -> HashMap<String, PsiLine> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let mut it = line.split_ascii_whitespace();
        let Some(kind) = it.next() else { continue };
        let (mut a10, mut a60) = (None, None);
        for tok in it {
            if let Some(v) = tok.strip_prefix("avg10=") {
                a10 = v.parse::<f64>().ok().filter(|v| v.is_finite());
            } else if let Some(v) = tok.strip_prefix("avg60=") {
                a60 = v.parse::<f64>().ok().filter(|v| v.is_finite());
            }
        }
        if let (Some(avg10), Some(avg60)) = (a10, a60) {
            out.insert(kind.to_string(), PsiLine { avg10, avg60 });
        }
    }
    out
}

const MEM_METRICS: [(&str, &str, &str); 7] = [
    ("mem.total", "MemTotal", "Total RAM"),
    ("mem.free", "MemFree", "Free RAM"),
    ("mem.available", "MemAvailable", "Available RAM"),
    ("mem.buffers", "Buffers", "Buffers"),
    ("mem.cached", "Cached", "Page cache"),
    ("mem.shmem", "Shmem", "Shared memory"),
    ("mem.slab", "Slab", "Kernel slab"),
];

const PSI_RES: [&str; 3] = ["cpu", "memory", "io"];

/// Samples memory, swap, hugepages, zram and PSI.
#[derive(Debug)]
pub struct MemoryCollector {
    root: SysRoot,
    /// EDAC memory controllers seen so far (`mc0`, ...); never forgotten, so a vanished one reports `NotPresent`.
    mcs: Vec<String>,
}

const EDAC_MC: &str = "/sys/devices/system/edac/mc";

impl MemoryCollector {
    /// Creates the collector (no state: everything is an instantaneous read).
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        let mut c = Self { root: root.clone(), mcs: Vec::new() };
        c.scan_edac();
        c
    }

    /// Remembers EDAC memory controllers that appeared (`mc` followed by digits only).
    fn scan_edac(&mut self) {
        for n in self.root.list_dir(EDAC_MC).into_value().unwrap_or_default() {
            let is_mc = n.strip_prefix("mc").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
            if is_mc && !self.mcs.contains(&n) {
                self.mcs.push(n);
            }
        }
        self.mcs.sort_by_key(|n| n[2..].parse::<u32>().unwrap_or(u32::MAX));
    }

    /// One EDAC counter file of one controller.
    fn edac_counter(&self, mc: &str, file: &str) -> Reading<u64> {
        self.root.read_u64(format!("{EDAC_MC}/{mc}/{file}"))
    }

    fn zram(&self) -> Reading<[u64; 4]> {
        let names = match self.root.list_dir("/sys/block") {
            Reading::Value(n) => n,
            Reading::Unavailable(m) => return Reading::Unavailable(m),
        };
        let devs: Vec<&String> = names.iter().filter(|n| n.starts_with("zram")).collect();
        if devs.is_empty() {
            return Reading::Unavailable(Missing::not_present("no zram device"));
        }
        let mut acc = [0u64; 4];
        for d in devs {
            let disksize = self.root.read_u64(format!("/sys/block/{d}/disksize"));
            let mm = self.root.read_trimmed(format!("/sys/block/{d}/mm_stat"));
            let (Reading::Value(disksize), Reading::Value(mm)) = (disksize, mm) else {
                return Reading::Unavailable(Missing::with_detail(
                    Unavailable::Error,
                    format!("cannot read /sys/block/{d}/{{disksize,mm_stat}}"),
                ));
            };
            let f: Vec<u64> = mm.split_ascii_whitespace().filter_map(|t| t.parse().ok()).collect();
            if f.len() < 3 {
                return Reading::Unavailable(Missing::error(format!("malformed /sys/block/{d}/mm_stat")));
            }
            acc[0] = acc[0].saturating_add(disksize);
            acc[1] = acc[1].saturating_add(f[0]);
            acc[2] = acc[2].saturating_add(f[1]);
            acc[3] = acc[3].saturating_add(f[2]);
        }
        Reading::Value(acc)
    }
}

impl Collector for MemoryCollector {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        let mut d = Vec::new();
        let src = "/proc/meminfo";
        let v = Confidence::Verified;
        for (id, key, label) in MEM_METRICS {
            d.push(desc(&MetricId::new(id), Unit::Bytes, label, format!("{src}:{key}"), v));
        }
        d.push(desc(&MetricId::new("mem.used"), Unit::Bytes, "Used RAM (total - available)", src, v));
        d.push(desc(&MetricId::new("mem.dirty"), Unit::Bytes, "Dirty pages", format!("{src}:Dirty"), v));
        d.push(desc(
            &MetricId::new("mem.writeback"),
            Unit::Bytes,
            "Pages under write-back",
            format!("{src}:Writeback"),
            v,
        ));
        for (id, key, label) in [
            ("swap.total", "SwapTotal", "Swap total"),
            ("swap.free", "SwapFree", "Swap free"),
            ("swap.cached", "SwapCached", "Swap cached"),
        ] {
            d.push(desc(&MetricId::new(id), Unit::Bytes, label, format!("{src}:{key}"), v));
        }
        d.push(desc(&MetricId::new("swap.used"), Unit::Bytes, "Swap used", src, v));
        for (id, key, label, unit) in [
            ("mem.hugepages.total", "HugePages_Total", "Hugepages total", Unit::Count),
            ("mem.hugepages.free", "HugePages_Free", "Hugepages free", Unit::Count),
            ("mem.hugepages.reserved", "HugePages_Rsvd", "Hugepages reserved", Unit::Count),
            ("mem.hugepages.surplus", "HugePages_Surp", "Hugepages surplus", Unit::Count),
            ("mem.hugepages.size", "Hugepagesize", "Hugepage size", Unit::Bytes),
        ] {
            d.push(desc(&MetricId::new(id), unit, label, format!("{src}:{key}"), v));
        }
        for (id, label) in [
            ("disksize", "zram configured size"),
            ("orig_data", "zram uncompressed data"),
            ("compressed", "zram compressed data"),
            ("mem_used", "zram RAM used"),
        ] {
            d.push(desc(&id_of(&["mem", "zram", id]), Unit::Bytes, label, "/sys/block/zram*", v));
        }
        for res in PSI_RES {
            for kind in ["some", "full"] {
                for w in ["avg10", "avg60"] {
                    d.push(desc(
                        &id_of(&["psi", res, kind, w]),
                        Unit::Percent,
                        format!("{res} pressure ({kind}, {w})"),
                        format!("/proc/pressure/{res}"),
                        v,
                    ));
                }
            }
        }
        for (k, what) in [("ce_count", "corrected"), ("ue_count", "uncorrected")] {
            d.push(desc(
                &id_of(&["mem", "edac", k]),
                Unit::Count,
                format!("ECC {what} memory errors (all controllers)"),
                format!("{EDAC_MC}/mc*/{k}"),
                v,
            ));
            for mc in &self.mcs {
                d.push(desc(
                    &id_of(&["mem", "edac", mc, k]),
                    Unit::Count,
                    format!("ECC {what} memory errors ({mc})"),
                    format!("{EDAC_MC}/{mc}/{k}"),
                    v,
                ));
            }
        }
        d
    }

    fn sample(&mut self) -> Vec<Sample> {
        self.scan_edac();
        let mut out = Out::new();
        let info: Reading<HashMap<String, u64>> = self.root.read_to_string("/proc/meminfo").map(|t| parse_meminfo(&t));
        let get = |key: &str| -> Reading<u64> {
            match &info {
                Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
                Reading::Value(map) => map.get(key).map_or_else(
                    || {
                        Reading::Unavailable(Missing::unsupported(format!(
                            "`{key}` not in /proc/meminfo (kernel too old?)"
                        )))
                    },
                    |v| Reading::Value(*v),
                ),
            }
        };
        for (id, key, _) in MEM_METRICS {
            out.put(&MetricId::new(id), crate::util::to_f64(get(key)));
        }
        let used = get("MemTotal").zip(get("MemAvailable")).and_then(|(t, a)| {
            t.checked_sub(a)
                .map_or_else(|| Reading::Unavailable(Missing::error("MemAvailable exceeds MemTotal")), Reading::Value)
        });
        out.put(&MetricId::new("mem.used"), crate::util::to_f64(used));
        out.put(&MetricId::new("mem.dirty"), crate::util::to_f64(get("Dirty")));
        out.put(&MetricId::new("mem.writeback"), crate::util::to_f64(get("Writeback")));
        out.put(&MetricId::new("swap.total"), crate::util::to_f64(get("SwapTotal")));
        out.put(&MetricId::new("swap.free"), crate::util::to_f64(get("SwapFree")));
        out.put(&MetricId::new("swap.cached"), crate::util::to_f64(get("SwapCached")));
        let swap_used = get("SwapTotal").zip(get("SwapFree")).and_then(|(t, f)| {
            t.checked_sub(f)
                .map_or_else(|| Reading::Unavailable(Missing::error("SwapFree exceeds SwapTotal")), Reading::Value)
        });
        out.put(&MetricId::new("swap.used"), crate::util::to_f64(swap_used));
        for (id, key) in [
            ("mem.hugepages.total", "HugePages_Total"),
            ("mem.hugepages.free", "HugePages_Free"),
            ("mem.hugepages.reserved", "HugePages_Rsvd"),
            ("mem.hugepages.surplus", "HugePages_Surp"),
            ("mem.hugepages.size", "Hugepagesize"),
        ] {
            out.put(&MetricId::new(id), crate::util::to_f64(get(key)));
        }
        let z = self.zram();
        for (i, id) in ["disksize", "orig_data", "compressed", "mem_used"].into_iter().enumerate() {
            out.put(&id_of(&["mem", "zram", id]), z.as_ref().and_then(|v| Reading::finite(v[i] as f64)));
        }
        for res in PSI_RES {
            let text = not_present_as(
                self.root.read_to_string(format!("/proc/pressure/{res}")),
                Unavailable::Unsupported,
                "kernel without PSI (CONFIG_PSI) or booted with psi=0",
            );
            let parsed = text.map(|t| parse_psi(&t));
            for kind in ["some", "full"] {
                let line: Reading<PsiLine> = match &parsed {
                    Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
                    Reading::Value(map) => map.get(kind).map_or_else(
                        || {
                            Reading::Unavailable(Missing::unsupported(format!(
                                "/proc/pressure/{res} has no `{kind}` line on this kernel"
                            )))
                        },
                        |l| Reading::Value(*l),
                    ),
                };
                out.put(&id_of(&["psi", res, kind, "avg10"]), line.as_ref().and_then(|l| Reading::finite(l.avg10)));
                out.put(&id_of(&["psi", res, kind, "avg60"]), line.as_ref().and_then(|l| Reading::finite(l.avg60)));
            }
        }
        for k in ["ce_count", "ue_count"] {
            let mut total: Reading<u64> = if self.mcs.is_empty() {
                Reading::Unavailable(Missing::unsupported(
                    "no EDAC memory controller (no EDAC driver loaded, or RAM without ECC reporting)",
                ))
            } else {
                Reading::Value(0)
            };
            for mc in &self.mcs {
                let r = self.edac_counter(mc, k);
                out.put(&id_of(&["mem", "edac", mc, k]), crate::util::to_f64(r.clone()));
                total = match (total, r) {
                    (Reading::Value(a), Reading::Value(b)) => Reading::Value(a.saturating_add(b)),
                    (Reading::Unavailable(m), _) | (_, Reading::Unavailable(m)) => Reading::Unavailable(m),
                };
            }
            out.put(&id_of(&["mem", "edac", k]), crate::util::to_f64(total));
        }
        out.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    const MEMINFO: &str = "MemTotal:       16000000 kB\nMemFree:         1000000 kB\nMemAvailable:    8000000 kB\nBuffers:          100000 kB\nCached:          5000000 kB\nSwapCached:            0 kB\nDirty:               120 kB\nWriteback:             0 kB\nShmem:            200000 kB\nSlab:             300000 kB\nSwapTotal:       4000000 kB\nSwapFree:        3000000 kB\nHugePages_Total:       4\nHugePages_Free:        3\nHugePages_Rsvd:        0\nHugePages_Surp:        0\nHugepagesize:       2048 kB\n";

    fn val(s: &[Sample], id: &str) -> Reading<f64> {
        s.iter().find(|x| x.metric.0 == id).unwrap_or_else(|| panic!("no sample {id}")).value.clone()
    }

    #[test]
    fn meminfo_values() {
        let f = Fixture::empty();
        f.put("/proc/meminfo", MEMINFO);
        let mut c = MemoryCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "mem.total"), Reading::Value(16_000_000.0 * 1024.0));
        assert_eq!(val(&s, "mem.used"), Reading::Value(8_000_000.0 * 1024.0));
        assert_eq!(val(&s, "swap.used"), Reading::Value(1_000_000.0 * 1024.0));
        assert_eq!(val(&s, "mem.hugepages.total"), Reading::Value(4.0));
        assert_eq!(val(&s, "mem.hugepages.size"), Reading::Value(2048.0 * 1024.0));
        // everything else absent in this fixture
        assert_eq!(val(&s, "psi.cpu.some.avg10").missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(val(&s, "mem.zram.disksize").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn missing_available_is_unsupported_not_zero() {
        let f = Fixture::empty();
        f.put("/proc/meminfo", "MemTotal: 100 kB\nMemFree: 50 kB\n");
        let mut c = MemoryCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "mem.available").missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert!(val(&s, "mem.used").is_unavailable());
    }

    #[test]
    fn inconsistent_numbers_are_errors() {
        let f = Fixture::empty();
        f.put("/proc/meminfo", "MemTotal: 100 kB\nMemAvailable: 200 kB\nSwapTotal: 1 kB\nSwapFree: 2 kB\n");
        let mut c = MemoryCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "mem.used").missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        assert_eq!(val(&s, "swap.used").missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    }

    #[test]
    fn psi_and_zram() {
        let f = Fixture::empty();
        f.put("/proc/meminfo", MEMINFO);
        f.put("/proc/pressure/cpu", "some avg10=1.50 avg60=0.75 avg300=0.10 total=1234\n");
        f.put(
            "/proc/pressure/memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=2.00 avg60=1.00 avg300=0.00 total=5\n",
        );
        f.put("/sys/block/zram0/disksize", "8589934592\n");
        f.put("/sys/block/zram0/mm_stat", "1000 400 600 0 800 0 0 0\n");
        let mut c = MemoryCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "psi.cpu.some.avg10"), Reading::Value(1.5));
        // cpu `full` is absent on older kernels: Unsupported, not 0
        assert_eq!(val(&s, "psi.cpu.full.avg10").missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(val(&s, "psi.memory.full.avg60"), Reading::Value(1.0));
        assert_eq!(val(&s, "mem.zram.mem_used"), Reading::Value(600.0));
        assert_eq!(val(&s, "mem.zram.compressed"), Reading::Value(400.0));
    }

    #[test]
    fn edac_counters_per_controller_and_total() {
        let f = Fixture::empty();
        f.put("/proc/meminfo", "MemTotal: 1000 kB\n");
        // no EDAC at all: Unsupported, never 0
        let mut c = MemoryCollector::new(&f.root());
        let s = c.sample();
        let r = val(&s, "mem.edac.ce_count");
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        f.put("/sys/devices/system/edac/mc/mc0/ce_count", "3\n");
        f.put("/sys/devices/system/edac/mc/mc0/ue_count", "0\n");
        f.put("/sys/devices/system/edac/mc/mc1/ce_count", "4\n");
        f.put("/sys/devices/system/edac/mc/mc1/ue_count", "1\n");
        f.put("/sys/devices/system/edac/mc/mc10/ce_count", "5\n");
        f.put("/sys/devices/system/edac/mc/mc10/ue_count", "0\n");
        f.put("/sys/devices/system/edac/mc/mcx/ce_count", "99\n");
        let s = c.sample();
        assert_eq!(val(&s, "mem.edac.ce_count"), Reading::Value(12.0));
        assert_eq!(val(&s, "mem.edac.ue_count"), Reading::Value(1.0));
        assert_eq!(val(&s, "mem.edac.mc1.ce_count"), Reading::Value(4.0));
        assert!(!s.iter().any(|x| x.metric.0.contains("mcx")));
        // a controller whose file vanishes makes the total unavailable (not a partial sum) and itself NotPresent
        f.remove("/sys/devices/system/edac/mc/mc1/ce_count");
        let s = c.sample();
        assert_eq!(val(&s, "mem.edac.mc1.ce_count").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert!(val(&s, "mem.edac.ce_count").is_unavailable());
        assert_eq!(val(&s, "mem.edac.ue_count"), Reading::Value(1.0));
        assert!(c.describe().iter().any(|d| d.id.0 == "mem.edac.mc10.ue_count"));
    }

    #[test]
    fn hostile_input() {
        let m = parse_meminfo("MemTotal: 99999999999999999999999 kB\nX: 18446744073709551615 kB\n::\n");
        assert!(!m.contains_key("MemTotal") && !m.contains_key("X"));
        assert!(parse_psi("some avg10=nan avg60=inf\nfull avg10=1\n\u{0}").is_empty());
    }

    #[test]
    fn ids_are_well_formed_and_unique() {
        let f = Fixture::empty();
        let c = MemoryCollector::new(&f.root());
        let d = c.describe();
        let set: std::collections::HashSet<_> = d.iter().map(|d| &d.id).collect();
        assert_eq!(set.len(), d.len());
        assert!(d.iter().all(|d| d.id.is_well_formed()));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn meminfo_never_panics(text in "\\PC{0,600}") {
            let _ = parse_meminfo(&text);
            let _ = parse_psi(&text);
        }

        #[test]
        fn meminfo_kb_is_multiplied(kb in 0u64..(u64::MAX / 1024)) {
            let m = parse_meminfo(&format!("MemTotal: {kb} kB\n"));
            prop_assert_eq!(m.get("MemTotal"), Some(&(kb * 1024)));
        }

        #[test]
        fn psi_values_roundtrip(a in 0.0f64..100.0, b in 0.0f64..100.0) {
            let m = parse_psi(&format!("some avg10={a:.2} avg60={b:.2} avg300=0.00 total=1\n"));
            let l = m.get("some").expect("line");
            prop_assert!((l.avg10 - a).abs() < 0.006 && (l.avg60 - b).abs() < 0.006);
        }
    }
}
