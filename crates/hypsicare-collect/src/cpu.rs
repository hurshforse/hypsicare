//! CPU collector.
//!
//! | metric id | unit | source |
//! |---|---|---|
//! | `cpu.total.util` / `.user` / `.system` / `.iowait` / `.steal` | % | `/proc/stat` deltas |
//! | `cpu.core.N.util` | % | per logical CPU, `/proc/stat` deltas |
//! | `cpu.core.N.freq` / `.freq_min` / `.freq_max` | Hz | cpufreq `scaling_cur_freq` / `scaling_min_freq` / `scaling_max_freq` |
//! | `cpu.package.P.temp`, `cpu.phys_core.C.temp`, `cpu.ccd.N.temp`, `cpu.package.P.tctl` | degC | hwmon `coretemp` / `k10temp` / `zenpower` |
//! | `thermal.throttle.core.count`, `thermal.throttle.package.P.count` | count | `thermal_throttle` sysfs (Intel) |
//! | `cpu.rapl.<domain>.power` | W | powercap `energy_uj` deltas (usually root-only: `PermissionDenied`) |
//! | `cpu.load.1` / `.5` / `.15` | none (runnable tasks) | `/proc/loadavg` |
//! | `cpu.ctxt_rate`, `cpu.intr_rate` | /s | `/proc/stat` `ctxt` and `intr` deltas |
//!
//! Governor and driver names are text, so they are not metrics; [`CpuCollector::freq_info`] returns them.

use crate::collector::Collector;
use crate::delta::{CounterWidth, Delta, DeltaTracker, rate0};
use crate::hwmon::{ChipIdentity, HwmonChip, IdentityGuard, scan_hwmon};
use crate::util::{Out, desc, id_of, not_present_as, parse_u64};
use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Unavailable, Unit};
use std::collections::{BTreeMap, HashMap};

const CPU_SYSFS: &str = "/sys/devices/system/cpu";
const RAPL_DIR: &str = "/sys/class/powercap";
const RESCAN_EVERY: u32 = 30;
/// user, nice, system, idle, iowait, irq, softirq, steal.
const STAT_FIELDS: usize = 8;

/// Static cpufreq information of one logical CPU (text values cannot be metrics).
#[derive(Debug, Clone, PartialEq)]
pub struct CpuFreqInfo {
    /// Logical CPU number.
    pub cpu: u32,
    /// Active scaling governor, for example `powersave`.
    pub governor: Reading<String>,
    /// cpufreq driver, for example `amd-pstate-epp` or `intel_pstate`.
    pub driver: Reading<String>,
    /// Lowest allowed frequency in hertz.
    pub min_hz: Reading<f64>,
    /// Highest allowed frequency in hertz.
    pub max_hz: Reading<f64>,
}

/// One parsed `/proc/stat`.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct StatSnapshot {
    pub(crate) total: Option<[u64; STAT_FIELDS]>,
    pub(crate) cores: BTreeMap<u32, [u64; STAT_FIELDS]>,
    pub(crate) ctxt: Option<u64>,
    pub(crate) intr: Option<u64>,
}

fn parse_cpu_line(rest: &str) -> Option<[u64; STAT_FIELDS]> {
    let mut it = rest.split_ascii_whitespace();
    let mut out = [0u64; STAT_FIELDS];
    for slot in &mut out {
        *slot = it.next()?.parse().ok()?;
    }
    Some(out)
}

/// Parses `/proc/stat`; lines that are malformed are skipped (the corresponding metric then reports an error
/// or `NotPresent`, never a number).
pub(crate) fn parse_stat(text: &str) -> StatSnapshot {
    let mut s = StatSnapshot::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(|c: char| c.is_ascii_whitespace()) else { continue };
        match key {
            "cpu" => s.total = parse_cpu_line(rest),
            "ctxt" => s.ctxt = parse_u64(rest),
            "intr" => s.intr = rest.split_ascii_whitespace().next().and_then(|t| t.parse().ok()),
            k => {
                if let Some(n) = k.strip_prefix("cpu").and_then(|n| n.parse::<u32>().ok())
                    && let Some(v) = parse_cpu_line(rest)
                {
                    s.cores.insert(n, v);
                }
            }
        }
    }
    s
}

/// Percentages derived from one [`Delta`] of the eight jiffy counters.
struct Pcts {
    util: f64,
    user: f64,
    system: f64,
    iowait: f64,
    steal: f64,
}

fn percentages(d: &Delta<STAT_FIELDS>) -> Reading<Pcts> {
    let x = d.delta;
    let total: u128 = x.iter().map(|&v| u128::from(v)).sum();
    if total == 0 {
        return Reading::missing_with(Unavailable::NotSampled, "no CPU time elapsed in interval");
    }
    let pct = |n: u128| n as f64 * 100.0 / total as f64;
    let idle = u128::from(x[3]) + u128::from(x[4]);
    Reading::Value(Pcts {
        util: pct(total - idle),
        user: pct(u128::from(x[0]) + u128::from(x[1])),
        system: pct(u128::from(x[2]) + u128::from(x[5]) + u128::from(x[6])),
        iowait: pct(u128::from(x[4])),
        steal: pct(u128::from(x[7])),
    })
}

#[derive(Debug)]
struct Core {
    util: MetricId,
    freq: MetricId,
    fmin: MetricId,
    fmax: MetricId,
    tracker: DeltaTracker<STAT_FIELDS>,
}

impl Core {
    fn new(n: u32) -> Self {
        let n = n.to_string();
        Self {
            util: id_of(&["cpu", "core", &n, "util"]),
            freq: id_of(&["cpu", "core", &n, "freq"]),
            fmin: id_of(&["cpu", "core", &n, "freq_min"]),
            fmax: id_of(&["cpu", "core", &n, "freq_max"]),
            tracker: DeltaTracker::new(),
        }
    }
}

#[derive(Debug)]
struct TempEntry {
    id: MetricId,
    dir: String,
    file: String,
    identity: ChipIdentity,
    label: String,
    confidence: Confidence,
}

impl TempEntry {
    fn path(&self) -> String {
        format!("/sys/class/hwmon/{}/{}", self.dir, self.file)
    }
}

#[derive(Debug)]
struct RaplDomain {
    id: MetricId,
    label: String,
    dir: String,
    tracker: DeltaTracker<1>,
}

#[derive(Debug)]
struct Topology {
    package: u32,
    core_id: u32,
}

/// Collects CPU utilisation, frequency, temperature, throttling, power and load.
#[derive(Debug)]
pub struct CpuCollector {
    root: SysRoot,
    cores: BTreeMap<u32, Core>,
    total: DeltaTracker<STAT_FIELDS>,
    ctxt: DeltaTracker<1>,
    intr: DeltaTracker<1>,
    temps: Vec<TempEntry>,
    guard: IdentityGuard,
    packages: HashMap<ChipIdentity, u32>,
    rescan_soon: bool,
    was_mismatch: bool,
    rapl: Vec<RaplDomain>,
    topology: HashMap<u32, Topology>,
    throttle_seen: bool,
    since_scan: u32,
}

const TOTAL_IDS: [(&str, &str); 5] = [
    ("util", "CPU utilisation (all cores)"),
    ("user", "CPU time in user mode"),
    ("system", "CPU time in kernel mode (incl. irq)"),
    ("iowait", "CPU time waiting for I/O"),
    ("steal", "CPU time stolen by hypervisor"),
];

impl CpuCollector {
    /// Discovers cores, temperature sensors and RAPL domains.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        let mut c = Self {
            root: root.clone(),
            cores: BTreeMap::new(),
            total: DeltaTracker::new(),
            ctxt: DeltaTracker::new(),
            intr: DeltaTracker::new(),
            temps: Vec::new(),
            guard: IdentityGuard::default(),
            packages: HashMap::new(),
            rescan_soon: false,
            was_mismatch: false,
            rapl: Vec::new(),
            topology: HashMap::new(),
            throttle_seen: false,
            since_scan: 0,
        };
        if let Some(text) = root.read_to_string("/proc/stat").into_value() {
            for n in parse_stat(&text).cores.keys() {
                c.cores.insert(*n, Core::new(*n));
            }
        }
        if let Some(names) = root.list_dir(CPU_SYSFS).into_value() {
            for n in names.iter().filter_map(|n| n.strip_prefix("cpu")?.parse::<u32>().ok()) {
                c.cores.entry(n).or_insert_with(|| Core::new(n));
            }
        }
        c.rescan();
        c
    }

    /// Re-reads the hwmon chips, RAPL domains and topology (called periodically by `sample`).
    pub fn rescan(&mut self) {
        self.scan_temps();
        self.scan_rapl();
        let ids: Vec<u32> = self.cores.keys().copied().collect();
        for n in ids {
            if self.topology.contains_key(&n) {
                continue;
            }
            let base = format!("{CPU_SYSFS}/cpu{n}/topology");
            if let (Some(package), Some(core_id)) = (
                self.root.read_u64(format!("{base}/physical_package_id")).into_value(),
                self.root.read_u64(format!("{base}/core_id")).into_value(),
            ) {
                self.topology.insert(n, Topology { package: package as u32, core_id: core_id as u32 });
            }
        }
    }

    fn scan_temps(&mut self) {
        self.rescan_soon = false;
        let mut found: Vec<TempEntry> = Vec::new();
        let chips = scan_hwmon(&self.root);
        for name in ["coretemp", "k10temp", "zenpower"] {
            let mut same: Vec<&HwmonChip> = chips.iter().filter(|c| c.name == name).collect();
            same.sort_by(|a, b| (&a.device, &a.dir).cmp(&(&b.device, &b.dir)));
            for chip in same {
                // A chip keeps the package it was first assigned, even if chips around it come and go.
                let package = match self.packages.get(&chip.identity()) {
                    Some(&p) => p,
                    None => {
                        let used: Vec<u32> =
                            self.packages.iter().filter(|(k, _)| k.name == name).map(|(_, &p)| p).collect();
                        let p = package_of(chip).unwrap_or_else(|| (0..).find(|n| !used.contains(n)).unwrap_or(0));
                        self.packages.insert(chip.identity(), p);
                        p
                    }
                };
                map_cpu_chip(chip, package, &mut found);
            }
        }
        // Keep previously known entries (so a vanished sensor stays described). A known id is re-pointed only
        // when the chip is the same one (name and device), never to a different chip that maps to the same id.
        for new in found {
            match self.temps.iter_mut().find(|t| t.id == new.id) {
                Some(old) if old.identity == new.identity => *old = new,
                Some(_) => {}
                None => self.temps.push(new),
            }
        }
    }

    fn scan_rapl(&mut self) {
        let Some(names) = self.root.list_dir(RAPL_DIR).into_value() else { return };
        for n in names.iter().filter(|n| n.starts_with("intel-rapl:")) {
            let dir = format!("{RAPL_DIR}/{n}");
            let Some(name) = self.root.read_trimmed(format!("{dir}/name")).into_value() else { continue };
            // package domains are `intel-rapl:P`, sub-domains `intel-rapl:P:S`.
            let is_sub = n.matches(':').count() > 1;
            let seg = if is_sub {
                let pkg = n.split(':').nth(1).unwrap_or("0");
                format!("{}_{}", name, pkg)
            } else {
                name.clone()
            };
            let id = id_of(&["cpu", "rapl", &seg, "power"]);
            if self.rapl.iter().any(|d| d.id == id) {
                continue;
            }
            let width = match self.root.read_u64(format!("{dir}/max_energy_range_uj")).into_value() {
                Some(max) if max > 0 => CounterWidth::WrapAt(max),
                _ => CounterWidth::Reset,
            };
            self.rapl.push(RaplDomain {
                id,
                // A sub-domain is a part of the package (on AMD the `core` domain counts one core): never "CPU power".
                label: if is_sub {
                    format!("RAPL {name} sub-domain power (part of the package, not the whole CPU)")
                } else {
                    format!("RAPL {name} power (whole package)")
                },
                dir,
                tracker: DeltaTracker::with_widths([width]),
            });
        }
    }

    /// Static cpufreq facts (governor, driver, limits) of every logical CPU that has cpufreq.
    #[must_use]
    pub fn freq_info(&self) -> Vec<CpuFreqInfo> {
        self.cores
            .keys()
            .map(|&cpu| {
                let base = format!("{CPU_SYSFS}/cpu{cpu}/cpufreq");
                let khz = |f: &str| {
                    not_present_as(
                        self.root.read_u64(format!("{base}/{f}")),
                        Unavailable::Unsupported,
                        "no cpufreq for this CPU (offline or driver without cpufreq)",
                    )
                    .and_then(|v| Reading::finite(v as f64 * 1000.0))
                };
                let text = |f: &str| {
                    not_present_as(
                        self.root.read_trimmed(format!("{base}/{f}")),
                        Unavailable::Unsupported,
                        "no cpufreq for this CPU (offline or driver without cpufreq)",
                    )
                };
                CpuFreqInfo {
                    cpu,
                    governor: text("scaling_governor"),
                    driver: text("scaling_driver"),
                    min_hz: khz("scaling_min_freq"),
                    max_hz: khz("scaling_max_freq"),
                }
            })
            .collect()
    }
}

/// The CPU package a `coretemp.N` platform device belongs to (those are numbered by package). PCI based
/// drivers (`k10temp`, `zenpower`) do not say; the caller then ranks the chips by device address.
fn package_of(chip: &HwmonChip) -> Option<u32> {
    if chip.name == "coretemp" {
        return chip.device.as_deref()?.strip_prefix("coretemp.")?.parse().ok();
    }
    None
}

/// Id of a package scoped CPU temperature. Package 0 keeps the short historic ids (`cpu.phys_core.C.temp`);
/// other packages are namespaced (`cpu.package.P.phys_core.C.temp`) so a second socket never collides.
fn pkg_temp_id(package: u32, kind: &str, n: Option<&str>, leaf: &str) -> MetricId {
    let p = package.to_string();
    match (package, kind, n) {
        (0, "phys_core", Some(n)) => id_of(&["cpu", "phys_core", n, leaf]),
        (0, "ccd", Some(n)) => id_of(&["cpu", "ccd", n, leaf]),
        (_, "phys_core" | "ccd", Some(n)) => id_of(&["cpu", "package", &p, kind, n, leaf]),
        _ => id_of(&["cpu", "package", &p, leaf]),
    }
}

/// Maps the inputs of one `coretemp` / `k10temp` / `zenpower` chip of CPU package `package` to metric ids.
fn map_cpu_chip(chip: &HwmonChip, package: u32, out: &mut Vec<TempEntry>) {
    let has_tdie = chip.inputs.iter().any(|i| i.label.as_deref().is_some_and(|l| l.eq_ignore_ascii_case("tdie")));
    for i in chip.inputs.iter().filter(|i| i.kind == crate::hwmon::HwmonKind::Temp) {
        let label = i.label.clone().unwrap_or_default();
        let l = label.to_ascii_lowercase();
        let num = |s: &str| s.trim().parse::<u32>().ok();
        let (id, conf) = if let Some(n) = l.strip_prefix("package id ").and_then(num) {
            (pkg_temp_id(n, "package", None, "temp"), Confidence::Verified)
        } else if let Some(n) = l.strip_prefix("core ").and_then(num) {
            (pkg_temp_id(package, "phys_core", Some(&n.to_string()), "temp"), Confidence::Verified)
        } else if l == "tdie" {
            (pkg_temp_id(package, "package", None, "temp"), Confidence::Verified)
        } else if l == "tctl" && has_tdie {
            (pkg_temp_id(package, "package", None, "tctl"), Confidence::Verified)
        } else if l == "tctl" {
            // Tctl may include a fixed offset on some Ryzen parts, so this is only a likely package temperature.
            (pkg_temp_id(package, "package", None, "temp"), Confidence::Suspected)
        } else if let Some(n) = l.strip_prefix("tccd").and_then(num) {
            (pkg_temp_id(package, "ccd", Some(&n.to_string()), "temp"), Confidence::Verified)
        } else if i.label.is_none() && chip.name == "k10temp" && i.index == 1 {
            (pkg_temp_id(package, "package", None, "temp"), Confidence::Uncertain)
        } else {
            let seg = if label.is_empty() { format!("temp{}", i.index) } else { label.clone() };
            (id_of(&["cpu", "hwmon", &chip.id, &MetricId::label_segment(&seg), "temp"]), Confidence::Uncertain)
        };
        if out.iter().any(|e| e.id == id) {
            continue; // first chip wins (several chips can map to the same package sensor)
        }
        let what = if label.is_empty() { format!("temp{}", i.index) } else { label };
        out.push(TempEntry {
            id,
            dir: chip.dir.clone(),
            file: i.file.clone(),
            identity: chip.identity(),
            label: format!("CPU {} ({})", what, chip.name),
            confidence: conf,
        });
    }
}

impl Collector for CpuCollector {
    fn name(&self) -> &'static str {
        "cpu"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        let mut d = Vec::new();
        for (k, label) in TOTAL_IDS {
            d.push(desc(&id_of(&["cpu", "total", k]), Unit::Percent, label, "/proc/stat", Confidence::Verified));
        }
        for (n, c) in &self.cores {
            d.push(desc(&c.util, Unit::Percent, format!("CPU {n} utilisation"), "/proc/stat", Confidence::Verified));
            let base = format!("{CPU_SYSFS}/cpu{n}/cpufreq");
            d.push(desc(
                &c.freq,
                Unit::Hertz,
                format!("CPU {n} frequency"),
                format!("{base}/scaling_cur_freq"),
                Confidence::Verified,
            ));
            d.push(desc(
                &c.fmin,
                Unit::Hertz,
                format!("CPU {n} min frequency"),
                format!("{base}/scaling_min_freq"),
                Confidence::Verified,
            ));
            d.push(desc(
                &c.fmax,
                Unit::Hertz,
                format!("CPU {n} max frequency"),
                format!("{base}/scaling_max_freq"),
                Confidence::Verified,
            ));
        }
        for t in &self.temps {
            d.push(desc(&t.id, Unit::Celsius, &t.label, t.path(), t.confidence));
        }
        d.push(desc(
            &id_of(&["thermal", "throttle", "core", "count"]),
            Unit::Count,
            "Core thermal throttle events (sum over physical cores)",
            format!("{CPU_SYSFS}/cpu*/thermal_throttle/core_throttle_count"),
            Confidence::Verified,
        ));
        let mut pkgs: Vec<u32> = self.topology.values().map(|t| t.package).collect();
        pkgs.sort_unstable();
        pkgs.dedup();
        for p in pkgs {
            d.push(desc(
                &package_throttle_id(p),
                Unit::Count,
                format!("Package {p} thermal throttle events"),
                format!("{CPU_SYSFS}/cpu*/thermal_throttle/package_throttle_count"),
                Confidence::Verified,
            ));
        }
        for r in &self.rapl {
            d.push(desc(&r.id, Unit::Watts, &r.label, format!("{}/energy_uj", r.dir), Confidence::Verified));
        }
        for (k, label) in [("1", "1 minute"), ("5", "5 minute"), ("15", "15 minute")] {
            d.push(desc(
                &id_of(&["cpu", "load", k]),
                Unit::None,
                format!("Load average ({label})"),
                "/proc/loadavg",
                Confidence::Verified,
            ));
        }
        d.push(desc(
            &id_of(&["cpu", "ctxt_rate"]),
            Unit::CountPerSec,
            "Context switches per second",
            "/proc/stat",
            Confidence::Verified,
        ));
        d.push(desc(
            &id_of(&["cpu", "intr_rate"]),
            Unit::CountPerSec,
            "Interrupts per second",
            "/proc/stat",
            Confidence::Verified,
        ));
        d
    }

    fn sample(&mut self) -> Vec<Sample> {
        self.since_scan += 1;
        if self.since_scan >= RESCAN_EVERY || self.rescan_soon {
            self.since_scan = 0;
            self.rescan();
        }
        let mut out = Out::new();
        let ts = out.ts;
        self.sample_stat(&mut out, ts);
        self.sample_freq(&mut out);
        self.guard.begin_sample();
        for t in &self.temps {
            let v = match self.guard.check(&self.root, &t.dir, &t.identity) {
                Ok(()) => self.root.read_i64(t.path()).and_then(|raw| Reading::finite(raw as f64 / 1000.0)),
                Err(m) => Reading::Unavailable(m),
            };
            out.put(&t.id, v);
        }
        let mismatch = self.guard.saw_mismatch();
        self.rescan_soon = mismatch && !self.was_mismatch;
        self.was_mismatch = mismatch;
        self.sample_throttle(&mut out);
        for r in &mut self.rapl {
            // Stamp right before the counter read: the temperature reads above must not widen the interval.
            let read_ts = hypsicare_core::Timestamp::now();
            let counters = not_present_as(
                self.root.read_u64(format!("{}/energy_uj", r.dir)),
                Unavailable::NotPresent,
                "RAPL domain vanished",
            )
            .map(|v| [v]);
            let d = r.tracker.update_reading(read_ts, counters);
            out.put(&r.id, rate0(&d, 1e-6));
        }
        match self.root.read_to_string("/proc/loadavg") {
            Reading::Value(text) => {
                let mut it = text.split_ascii_whitespace();
                for k in ["1", "5", "15"] {
                    let v = it.next().and_then(|t| t.parse::<f64>().ok());
                    out.put(
                        &id_of(&["cpu", "load", k]),
                        v.map_or_else(
                            || Reading::Unavailable(Missing::error("malformed /proc/loadavg")),
                            Reading::finite,
                        ),
                    );
                }
            }
            Reading::Unavailable(m) => {
                for k in ["1", "5", "15"] {
                    out.put(&id_of(&["cpu", "load", k]), Reading::Unavailable(m.clone()));
                }
            }
        }
        out.samples
    }
}

fn package_throttle_id(p: u32) -> MetricId {
    id_of(&["thermal", "throttle", "package", &p.to_string(), "count"])
}

impl CpuCollector {
    fn sample_stat(&mut self, out: &mut Out, ts: hypsicare_core::Timestamp) {
        let text = self.root.read_to_string("/proc/stat");
        let snap = text.as_ref().map(|t| parse_stat(t));
        let (stat, why): (Option<&StatSnapshot>, Option<Missing>) = match &snap {
            Reading::Value(s) => (Some(s), None),
            Reading::Unavailable(m) => (None, Some(m.clone())),
        };
        let mismatch = |what: &str| Missing::error(format!("/proc/stat has no usable `{what}` line"));
        // totals
        let total_counters = match (stat, &why) {
            (Some(s), _) => s.total.map_or_else(|| Reading::Unavailable(mismatch("cpu")), Reading::Value),
            (None, Some(m)) => Reading::Unavailable(m.clone()),
            (None, None) => Reading::Unavailable(Missing::error("unreachable")),
        };
        let pcts = self.total.update_reading(ts, total_counters).and_then(|d| percentages(&d));
        let get = |f: fn(&Pcts) -> f64| pcts.as_ref().and_then(|p| Reading::finite(f(p)));
        // `as_ref` clones the Missing, so build each reading separately.
        out.put(&id_of(&["cpu", "total", "util"]), get(|p| p.util));
        out.put(&id_of(&["cpu", "total", "user"]), get(|p| p.user));
        out.put(&id_of(&["cpu", "total", "system"]), get(|p| p.system));
        out.put(&id_of(&["cpu", "total", "iowait"]), get(|p| p.iowait));
        out.put(&id_of(&["cpu", "total", "steal"]), get(|p| p.steal));
        // cores (new ones show up when hot-plugged)
        if let Some(s) = stat {
            for n in s.cores.keys() {
                self.cores.entry(*n).or_insert_with(|| Core::new(*n));
            }
        }
        for (n, core) in &mut self.cores {
            let counters = match (stat, &why) {
                (Some(s), _) => s.cores.get(n).map_or_else(
                    || Reading::Unavailable(Missing::not_present(format!("cpu{n} not in /proc/stat (offline?)"))),
                    |v| Reading::Value(*v),
                ),
                (None, Some(m)) => Reading::Unavailable(m.clone()),
                (None, None) => Reading::Unavailable(Missing::error("unreachable")),
            };
            let p = core.tracker.update_reading(ts, counters).and_then(|d| percentages(&d));
            out.put(&core.util, p.and_then(|p| Reading::finite(p.util)));
        }
        // ctxt / intr
        let ctxt = stat.map_or_else(
            || Reading::Unavailable(why.clone().unwrap_or_else(|| Missing::error("unreachable"))),
            |s| s.ctxt.map_or_else(|| Reading::Unavailable(mismatch("ctxt")), |v| Reading::Value([v])),
        );
        out.put(&id_of(&["cpu", "ctxt_rate"]), rate0(&self.ctxt.update_reading(ts, ctxt), 1.0));
        let intr = stat.map_or_else(
            || Reading::Unavailable(why.clone().unwrap_or_else(|| Missing::error("unreachable"))),
            |s| s.intr.map_or_else(|| Reading::Unavailable(mismatch("intr")), |v| Reading::Value([v])),
        );
        out.put(&id_of(&["cpu", "intr_rate"]), rate0(&self.intr.update_reading(ts, intr), 1.0));
    }

    fn sample_freq(&self, out: &mut Out) {
        for (n, c) in &self.cores {
            let base = format!("{CPU_SYSFS}/cpu{n}/cpufreq");
            for (id, file) in
                [(&c.freq, "scaling_cur_freq"), (&c.fmin, "scaling_min_freq"), (&c.fmax, "scaling_max_freq")]
            {
                let r = not_present_as(
                    self.root.read_u64(format!("{base}/{file}")),
                    Unavailable::Unsupported,
                    "no cpufreq for this CPU (offline or driver without cpufreq)",
                );
                out.put(id, r.and_then(|khz| Reading::finite(khz as f64 * 1000.0)));
            }
        }
    }

    fn sample_throttle(&mut self, out: &mut Out) {
        let core_id = id_of(&["thermal", "throttle", "core", "count"]);
        let mut core_sum: Reading<u64> = Reading::Value(0);
        let mut pkg: BTreeMap<u32, Reading<u64>> = BTreeMap::new();
        let mut seen_cores: Vec<(u32, u32)> = Vec::new();
        let mut any_dir = false;
        for (n, t) in &self.topology {
            let base = format!("{CPU_SYSFS}/cpu{n}/thermal_throttle");
            let c = self.root.read_u64(format!("{base}/core_throttle_count"));
            let p = self.root.read_u64(format!("{base}/package_throttle_count"));
            if c.is_value() || p.is_value() {
                any_dir = true;
            }
            if !seen_cores.contains(&(t.package, t.core_id)) {
                seen_cores.push((t.package, t.core_id));
                core_sum = match (core_sum, c) {
                    (Reading::Value(a), Reading::Value(b)) => Reading::Value(a.saturating_add(b)),
                    (Reading::Unavailable(m), _) | (_, Reading::Unavailable(m)) => Reading::Unavailable(m),
                };
            }
            pkg.entry(t.package).or_insert(p);
        }
        if any_dir {
            self.throttle_seen = true;
        }
        let unsupported = Reading::Unavailable(Missing::unsupported(
            "no thermal_throttle counters (non-Intel CPU or kernel without them)",
        ));
        if self.topology.is_empty() || (!any_dir && !self.throttle_seen) {
            out.put(&core_id, unsupported);
            for p in pkg.keys() {
                let r: Reading<f64> = Reading::Unavailable(Missing::unsupported("no thermal_throttle counters"));
                out.put(&package_throttle_id(*p), r);
            }
            return;
        }
        out.put(&core_id, crate::util::to_f64(core_sum));
        for (p, v) in pkg {
            out.put(&package_throttle_id(p), crate::util::to_f64(v));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    const STAT_A: &str = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 50 0 50 400 0 0 0 0 0 0\ncpu1 50 0 50 400 0 0 0 0 0 0\nintr 1000 1 2\nctxt 5000\nbtime 1\n";
    const STAT_B: &str = "cpu  200 0 200 1000 0 0 0 0 0 0\ncpu0 150 0 50 400 0 0 0 0 0 0\ncpu1 50 0 150 600 0 0 0 0 0 0\nintr 3000 1 2\nctxt 9000\nbtime 1\n";

    fn val(s: &[Sample], id: &str) -> Reading<f64> {
        s.iter().find(|x| x.metric.0 == id).unwrap_or_else(|| panic!("no sample {id}")).value.clone()
    }

    fn two_samples(f: &Fixture, c: &mut CpuCollector, b: &str) -> (Vec<Sample>, Vec<Sample>) {
        let a = c.sample();
        f.put("/proc/stat", b);
        std::thread::sleep(std::time::Duration::from_millis(20));
        (a, c.sample())
    }

    #[test]
    fn parses_garbage_without_panicking() {
        let s = parse_stat("cpu\ncpu0 a b c\nintr\nctxt x\ncpuX 1 2 3 4 5 6 7 8\n\u{0}\u{1f}");
        assert_eq!(s, StatSnapshot::default());
        let s = parse_stat(STAT_A);
        assert_eq!(s.cores.len(), 2);
        assert_eq!(s.ctxt, Some(5000));
        assert_eq!(s.intr, Some(1000));
    }

    #[test]
    fn utilisation_from_deltas_and_first_sample() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        f.put("/proc/loadavg", "0.50 1.00 2.50 1/100 99\n");
        let mut c = CpuCollector::new(&f.root());
        let (a, b) = two_samples(&f, &mut c, STAT_B);
        assert_eq!(val(&a, "cpu.total.util").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        // total delta: 100+100+200 = 400 busy of 400+... compute: user+100 system+100 idle+200 => busy 200/400
        let u = val(&b, "cpu.total.util").into_value().expect("util");
        assert!((u - 50.0).abs() < 1e-9, "{u}");
        let c0 = val(&b, "cpu.core.0.util").into_value().expect("c0");
        assert!((c0 - 100.0).abs() < 1e-9);
        let c1 = val(&b, "cpu.core.1.util").into_value().expect("c1");
        assert!((c1 - 100.0 * 100.0 / 300.0).abs() < 1e-6, "{c1}");
        assert!(val(&b, "cpu.ctxt_rate").into_value().expect("ctxt") > 0.0);
        assert_eq!(val(&b, "cpu.load.15"), Reading::Value(2.5));
        // no cpufreq in this fixture: Unsupported, never zero
        assert_eq!(val(&b, "cpu.core.0.freq").missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
        assert_eq!(
            val(&b, "thermal.throttle.core.count").missing_reason().map(|m| m.kind),
            Some(Unavailable::Unsupported)
        );
    }

    #[test]
    fn counter_reset_and_offline_core() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_B);
        let mut c = CpuCollector::new(&f.root());
        let _ = c.sample();
        // counters go backwards (reset) and cpu1 disappears
        f.put("/proc/stat", "cpu  1 0 1 1 0 0 0 0 0 0\ncpu0 1 0 1 1 0 0 0 0 0 0\nintr 1\nctxt 1\n");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let s = c.sample();
        assert_eq!(val(&s, "cpu.total.util").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        assert_eq!(val(&s, "cpu.core.1.util").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert_eq!(val(&s, "cpu.ctxt_rate").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
    }

    #[test]
    fn missing_proc_stat_is_unavailable_everywhere() {
        let f = Fixture::empty();
        let mut c = CpuCollector::new(&f.root());
        let s = c.sample();
        assert!(val(&s, "cpu.total.util").is_unavailable());
        assert!(c.describe().iter().all(|d| d.id.is_well_formed()));
    }

    /// A desktop Ryzen has a package domain and a `core` sub-domain that counts one core: the two must never be
    /// described alike, or "CPU power" reads 4 W on a 70 W package.
    #[test]
    fn rapl_sub_domains_are_labelled_as_parts_not_as_the_cpu() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        for (dir, name) in [("intel-rapl:0", "package-0"), ("intel-rapl:0:0", "core")] {
            f.put(&format!("/sys/class/powercap/{dir}/name"), &format!("{name}\n"));
            f.put(&format!("/sys/class/powercap/{dir}/max_energy_range_uj"), "1000000\n");
            f.put(&format!("/sys/class/powercap/{dir}/energy_uj"), "1000\n");
        }
        let c = CpuCollector::new(&f.root());
        let descs = c.describe();
        let label = |id: &str| descs.iter().find(|d| d.id.0 == id).map(|d| d.label.clone()).expect(id);
        assert!(label("cpu.rapl.package_0.power").contains("whole package"), "{}", label("cpu.rapl.package_0.power"));
        let core = label("cpu.rapl.core_0.power");
        assert!(core.contains("sub-domain") && core.contains("not the whole CPU"), "{core}");
    }

    #[test]
    fn rapl_permission_and_wrap_and_temps() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        f.put("/sys/class/powercap/intel-rapl:0/name", "package-0\n");
        f.put("/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "1000000\n");
        f.put("/sys/class/powercap/intel-rapl:0/energy_uj", "990000\n");
        f.put("/sys/class/hwmon/hwmon0/name", "coretemp\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "61000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Package id 0\n");
        f.put("/sys/class/hwmon/hwmon0/temp2_input", "58000\n");
        f.put("/sys/class/hwmon/hwmon0/temp2_label", "Core 0\n");
        f.put("/sys/class/hwmon/hwmon1/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_input", "70000\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_label", "Tctl\n");
        let mut c = CpuCollector::new(&f.root());
        let a = c.sample();
        assert_eq!(val(&a, "cpu.rapl.package_0.power").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        assert_eq!(val(&a, "cpu.package.0.temp"), Reading::Value(61.0));
        assert_eq!(val(&a, "cpu.phys_core.0.temp"), Reading::Value(58.0));
        // Tctl alone on a second chip does not displace the coretemp package sensor
        let descs = c.describe();
        let pkg = descs.iter().find(|d| d.id.0 == "cpu.package.0.temp").expect("pkg");
        assert_eq!(pkg.mapping_confidence, Confidence::Verified);
        // energy wraps: 990000 -> 10000 over >= 20 ms means 20000 uJ elapsed
        f.put("/sys/class/powercap/intel-rapl:0/energy_uj", "10000\n");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = c.sample();
        let w = val(&b, "cpu.rapl.package_0.power").into_value().expect("watts");
        assert!(w > 0.0 && w < 1.1, "{w}");
    }

    #[test]
    fn tctl_without_tdie_is_suspected_package() {
        let f = Fixture::empty();
        f.put("/sys/class/hwmon/hwmon0/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "70000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Tctl\n");
        let c = CpuCollector::new(&f.root());
        let d = c.describe();
        let t = d.iter().find(|d| d.id.0 == "cpu.package.0.temp").expect("pkg temp");
        assert_eq!(t.mapping_confidence, Confidence::Suspected);
    }

    #[test]
    fn reused_hwmon_number_does_not_become_the_cpu_temperature() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        f.put("/sys/class/hwmon/hwmon0/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "90000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Tctl\n");
        let mut c = CpuCollector::new(&f.root());
        assert_eq!(val(&c.sample(), "cpu.package.0.temp"), Reading::Value(90.0));
        std::fs::remove_dir_all(f.root().path("/sys/class/hwmon/hwmon0")).expect("rm");
        f.put("/sys/class/hwmon/hwmon0/name", "acpitz\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "27800\n");
        for _ in 0..35 {
            let r = val(&c.sample(), "cpu.package.0.temp");
            assert_eq!(r.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent), "{r:?}");
        }
    }

    #[test]
    fn second_socket_temperatures_are_kept() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        for (hw, pkg, t) in [(0, 0, 50000), (1, 1, 60000)] {
            let b = format!("/sys/class/hwmon/hwmon{hw}");
            f.put(&format!("{b}/name"), "coretemp\n");
            f.symlink(&format!("{b}/device"), &format!("../../../coretemp.{pkg}"));
            f.put(&format!("{b}/temp1_input"), &format!("{t}\n"));
            f.put(&format!("{b}/temp1_label"), &format!("Package id {pkg}\n"));
            f.put(&format!("{b}/temp2_input"), &format!("{}\n", t + 1000));
            f.put(&format!("{b}/temp2_label"), "Core 0\n");
        }
        for (hw, dev, t) in [(2, "0000:00:18.3", 41000), (3, "0000:80:18.3", 42000)] {
            let b = format!("/sys/class/hwmon/hwmon{hw}");
            f.put(&format!("{b}/name"), "k10temp\n");
            f.symlink(&format!("{b}/device"), &format!("../../../{dev}"));
            f.put(&format!("{b}/temp1_input"), &format!("{t}\n"));
            f.put(&format!("{b}/temp1_label"), "Tctl\n");
        }
        let mut c = CpuCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "cpu.package.0.temp"), Reading::Value(50.0));
        assert_eq!(val(&s, "cpu.package.1.temp"), Reading::Value(60.0));
        assert_eq!(val(&s, "cpu.phys_core.0.temp"), Reading::Value(51.0));
        assert_eq!(val(&s, "cpu.package.1.phys_core.0.temp"), Reading::Value(61.0));
        assert!(c.describe().iter().all(|d| d.id.is_well_formed()));
    }

    #[test]
    fn second_k10temp_socket_gets_its_own_package() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        for (hw, dev, t) in [(0, "0000:00:18.3", 41000), (1, "0000:80:18.3", 42000)] {
            let b = format!("/sys/class/hwmon/hwmon{hw}");
            f.put(&format!("{b}/name"), "k10temp\n");
            f.symlink(&format!("{b}/device"), &format!("../../../{dev}"));
            f.put(&format!("{b}/temp1_input"), &format!("{t}\n"));
            f.put(&format!("{b}/temp1_label"), "Tctl\n");
        }
        let mut c = CpuCollector::new(&f.root());
        let s = c.sample();
        assert_eq!(val(&s, "cpu.package.0.temp"), Reading::Value(41.0));
        assert_eq!(val(&s, "cpu.package.1.temp"), Reading::Value(42.0));
    }

    #[test]
    fn load_average_is_not_a_ratio() {
        let f = Fixture::empty();
        let c = CpuCollector::new(&f.root());
        let d = c.describe();
        let l = d.iter().find(|d| d.id.0 == "cpu.load.1").expect("load");
        assert_eq!(l.unit, Unit::None);
    }

    #[test]
    fn freq_info_reports_governor() {
        let f = Fixture::empty();
        f.put("/proc/stat", STAT_A);
        f.put("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor", "powersave\n");
        f.put("/sys/devices/system/cpu/cpu0/cpufreq/scaling_min_freq", "400000\n");
        f.put("/sys/devices/system/cpu/cpu0/cpufreq/scaling_max_freq", "4800000\n");
        f.put("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq", "1234567\n");
        let mut c = CpuCollector::new(&f.root());
        let info = c.freq_info();
        assert_eq!(info[0].governor, Reading::Value("powersave".into()));
        assert_eq!(info[0].max_hz, Reading::Value(4.8e9));
        assert!(info[0].driver.is_unavailable());
        assert_eq!(val(&c.sample(), "cpu.core.0.freq"), Reading::Value(1_234_567_000.0));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn stat_parser_never_panics(text in "\\PC{0,600}") {
            let _ = parse_stat(&text);
        }

        #[test]
        fn stat_parser_roundtrips_valid_lines(v in proptest::array::uniform8(0u64..u64::MAX / 16), n in 0u32..512) {
            let line = |name: &str| format!("{name} {} {} {} {} {} {} {} {} 0 0\n", v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7]);
            let text = format!("{}{}ctxt 7\nintr 9 1\n", line("cpu"), line(&format!("cpu{n}")));
            let s = parse_stat(&text);
            prop_assert_eq!(s.total, Some(v));
            prop_assert_eq!(s.cores.get(&n), Some(&v));
            prop_assert_eq!((s.ctxt, s.intr), (Some(7), Some(9)));
        }

        #[test]
        fn percentages_are_within_bounds(d in proptest::array::uniform8(0u64..u64::MAX)) {
            let delta = Delta::<8> { delta: d, secs: 1.0 };
            if let Reading::Value(p) = percentages(&delta) {
                for x in [p.util, p.user, p.system, p.iowait, p.steal] {
                    prop_assert!((0.0..=100.0000001).contains(&x), "{x}");
                }
            }
        }
    }
}
