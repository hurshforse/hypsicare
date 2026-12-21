//! hwmon-wide sensors, grouped by kind, with chip identification and an honest statement of how sure
//! the label/mapping is. Nominal-rail guesses for unlabelled voltages are always `Uncertain`.

use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Timestamp, Unit};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::util::clean_text;

/// Kind of sensor channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SensorKind {
    /// `temp*` (degrees Celsius).
    Temperature,
    /// `fan*` (RPM).
    Fan,
    /// `in*` (volts).
    Voltage,
    /// `power*` (watts).
    Power,
    /// `curr*` (amps).
    Current,
}

impl SensorKind {
    /// All kinds in display order.
    pub const ALL: [SensorKind; 5] = [Self::Temperature, Self::Fan, Self::Voltage, Self::Power, Self::Current];

    fn prefix(self) -> &'static str {
        match self {
            Self::Temperature => "temp",
            Self::Fan => "fan",
            Self::Voltage => "in",
            Self::Power => "power",
            Self::Current => "curr",
        }
    }

    /// Unit of converted values.
    #[must_use]
    pub fn unit(self) -> Unit {
        match self {
            Self::Temperature => Unit::Celsius,
            Self::Fan => Unit::Rpm,
            Self::Voltage => Unit::Volts,
            Self::Power => Unit::Watts,
            Self::Current => Unit::Amps,
        }
    }

    /// Divider from the kernel's integer unit (m degC, RPM, mV, uW, mA) to [`SensorKind::unit`].
    fn divisor(self) -> f64 {
        match self {
            Self::Temperature | Self::Voltage | Self::Current => 1000.0,
            Self::Fan => 1.0,
            Self::Power => 1_000_000.0,
        }
    }

    /// Human heading.
    #[must_use]
    pub fn heading(self) -> &'static str {
        match self {
            Self::Temperature => "Temperatures",
            Self::Fan => "Fans",
            Self::Voltage => "Voltages",
            Self::Power => "Power",
            Self::Current => "Current",
        }
    }
}

/// A guess at which supply rail an unlabelled voltage channel is. **Always uncertain.**
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RailGuess {
    /// Nominal rail voltage the reading is closest to.
    pub nominal_volts: f64,
    /// Always [`Confidence::Uncertain`].
    pub confidence: Confidence,
    /// Wording for the UI.
    pub note: String,
}

/// One sensor channel of a chip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorChannel {
    /// Kind.
    pub kind: SensorKind,
    /// Channel number (`temp3` has 3).
    pub index: u32,
    /// Stable metric id `hwmon.<chip>.<label>`.
    pub metric: MetricId,
    /// Driver-provided label (`Tctl`, `SYSTIN`, `Composite`) when the driver supplies one.
    pub label: Reading<String>,
    /// Name to show: the label, or `temp3`-style when there is none.
    pub display_name: String,
    /// How sure it is that `display_name` says what the sensor physically measures.
    pub mapping_confidence: Confidence,
    /// Why that confidence.
    pub mapping_note: String,
    /// Current value in SI-ish units (degC, RPM, V, W, A).
    pub value: Reading<f64>,
    /// `*_min` limit.
    pub min: Reading<f64>,
    /// `*_max` limit.
    pub max: Reading<f64>,
    /// `*_crit` limit.
    pub crit: Reading<f64>,
    /// `*_alarm` flag.
    pub alarm: Reading<bool>,
    /// Logical sysfs path of the input file.
    pub source: String,
    /// Nominal-rail guess for unlabelled voltages (`Uncertain`).
    pub rail_guess: Option<RailGuess>,
}

/// One hwmon chip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HwmonChip {
    /// Stable id segment (`k10temp`, `nct6798`, `nvme_0000_01_00_0`); not the unstable `hwmonN` number.
    pub id: String,
    /// Chip name from the `name` attribute.
    pub name: String,
    /// The `hwmonN` directory (unstable across boots).
    pub hwmon_dir: String,
    /// Resolved device path of the `device` link.
    pub device_path: Reading<String>,
    /// Last component of the device path (PCI address, platform device, `nvme0`).
    pub device_name: Option<String>,
    /// Bus guess from the path: `pci`, `platform`, `i2c`, `acpi`, `usb`, `virtual`, `nvme`, `other`.
    pub bus: String,
    /// Kernel driver bound to the device.
    pub driver: Reading<String>,
    /// Channels.
    pub channels: Vec<SensorChannel>,
}

/// All hwmon chips.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HwmonSnapshot {
    /// Chips sorted by id.
    pub chips: Vec<HwmonChip>,
}

impl HwmonSnapshot {
    /// Channels grouped by kind, in display order; empty groups omitted.
    #[must_use]
    pub fn grouped(&self) -> Vec<(SensorKind, Vec<(&HwmonChip, &SensorChannel)>)> {
        SensorKind::ALL
            .iter()
            .filter_map(|k| {
                let v: Vec<_> = self
                    .chips
                    .iter()
                    .flat_map(|c| c.channels.iter().filter(|ch| ch.kind == *k).map(move |ch| (c, ch)))
                    .collect();
                (!v.is_empty()).then_some((*k, v))
            })
            .collect()
    }

    /// Metric descriptors for every channel.
    #[must_use]
    pub fn descriptors(&self) -> Vec<MetricDesc> {
        self.chips
            .iter()
            .flat_map(|c| {
                c.channels.iter().map(move |ch| MetricDesc {
                    id: ch.metric.clone(),
                    unit: ch.kind.unit(),
                    label: format!("{} {}", c.name, ch.display_name),
                    source: ch.source.clone(),
                    mapping_confidence: ch.mapping_confidence,
                })
            })
            .collect()
    }

    /// One sample per channel at `ts` (missing readings stay missing).
    #[must_use]
    pub fn samples(&self, ts: Timestamp) -> Vec<Sample> {
        self.chips
            .iter()
            .flat_map(|c| c.channels.iter().map(|ch| Sample::new(ts, ch.metric.clone(), ch.value.clone())))
            .collect()
    }
}

fn bus_of(path: &str) -> String {
    let comps: Vec<&str> = path.split('/').collect();
    let has = |f: &dyn Fn(&str) -> bool| comps.iter().any(|c| f(c));
    if has(&|c| c.starts_with("nvme") && c != "nvme-subsystem") {
        "nvme"
    } else if has(&|c| c.starts_with("i2c-")) {
        "i2c"
    } else if has(&|c| c.starts_with("usb")) {
        "usb"
    } else if has(&|c| c == "virtual") {
        "virtual"
    } else if has(&|c| c.starts_with("LNX") || c.starts_with("ACPI") || c.starts_with("PNP")) {
        "acpi"
    } else if has(&|c| c == "platform") {
        "platform"
    } else if has(&|c| c.len() == 12 && c.as_bytes().get(4) == Some(&b':')) {
        "pci"
    } else {
        "other"
    }
    .to_string()
}

/// Chips whose driver-supplied labels are well established (CPU/GPU/NVMe/drive sensors).
fn label_is_authoritative(chip: &str) -> bool {
    matches!(
        chip,
        "k10temp"
            | "coretemp"
            | "zenpower"
            | "amdgpu"
            | "nvme"
            | "drivetemp"
            | "i915"
            | "xe"
            | "nouveau"
            | "radeon"
            | "cpu_thermal"
    ) || chip.starts_with("nvme")
}

fn is_superio(chip: &str) -> bool {
    ["nct", "it8", "w836", "w837", "f71", "sch5", "fintek", "asus", "gigabyte_wmi", "dell", "thinkpad", "applesmc"]
        .iter()
        .any(|p| chip.starts_with(p))
}

fn conv(root: &SysRoot, path: &str, kind: SensorKind) -> Reading<f64> {
    root.read_i64(path).and_then(|v| Reading::finite(v as f64 / kind.divisor()))
}

fn rail_guess(v: f64) -> Option<RailGuess> {
    const NOMINALS: [f64; 8] = [12.0, 5.0, 3.3, 1.8, 1.5, 1.2, 1.0, 0.9];
    let (nominal, dist) = NOMINALS.iter().map(|n| (*n, ((v - n) / n).abs())).min_by(|a, b| a.1.total_cmp(&b.1))?;
    (dist <= 0.10).then(|| RailGuess {
        nominal_volts: nominal,
        confidence: Confidence::Uncertain,
        note: format!(
            "Guess only: the reading {v:.2} V is within 10% of a nominal {nominal} V rail. Super-I/O chips scale channels \
             with board-specific dividers, so this may be a different rail."
        ),
    })
}

fn is_generic_label(label: &str, kind: SensorKind, idx: u32) -> bool {
    let l = label.trim().to_ascii_lowercase();
    l == format!("{}{idx}", kind.prefix()) || l.is_empty()
}

fn read_chip(root: &SysRoot, dir_name: &str) -> Option<HwmonChip> {
    let base = format!("/sys/class/hwmon/{dir_name}");
    let name =
        root.read_trimmed(format!("{base}/name")).into_value().map(|n| clean_text(&n)).filter(|n| !n.is_empty())?;
    let device_path = root.resolve_link(format!("{base}/device")).map(|p| p.display().to_string());
    // Some kernels put the sensors one level below (`hwmonN` inside the device); the class link covers that.
    let device_name = device_path.value().and_then(|p| p.rsplit('/').next().map(str::to_string));
    let bus = device_path.value().map_or_else(|| "other".to_string(), |p| bus_of(p));
    let driver = device_path
        .value()
        .map(|p| {
            root.resolve_link(format!("{p}/driver"))
                .into_value()
                .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        })
        .map_or_else(
            || Reading::Unavailable(Missing::not_present("no device link")),
            |d| d.map_or_else(|| Reading::Unavailable(Missing::not_present("no driver bound")), Reading::Value),
        );

    let files = root.list_dir(&base).into_value().unwrap_or_default();
    let mut channels = Vec::new();
    for kind in SensorKind::ALL {
        let suffix = "_input";
        let mut indices: Vec<u32> = files
            .iter()
            .filter_map(|f| {
                let rest = f.strip_prefix(kind.prefix())?.strip_suffix(suffix)?;
                if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) { None } else { rest.parse().ok() }
            })
            .collect();
        // Power sensors may only expose `_average`.
        if kind == SensorKind::Power {
            for f in &files {
                if let Some(rest) = f.strip_prefix("power").and_then(|r| r.strip_suffix("_average"))
                    && let Ok(i) = rest.parse::<u32>()
                    && !indices.contains(&i)
                {
                    indices.push(i);
                }
            }
        }
        indices.sort_unstable();
        for i in indices {
            let p = format!("{base}/{}{i}", kind.prefix());
            let input_path =
                if root.exists(format!("{p}_input")) { format!("{p}_input") } else { format!("{p}_average") };
            let mut value = conv(root, &input_path, kind);
            if root.read_u64(format!("{p}_fault")).value() == Some(&1) {
                value = Reading::Unavailable(Missing::error("driver reports a sensor fault"));
            }
            let label = root.read_trimmed(format!("{p}_label")).and_then(|l| {
                let c = clean_text(&l);
                if c.is_empty() { Reading::Unavailable(Missing::unsupported("empty label")) } else { Reading::Value(c) }
            });
            let generic = label.value().is_none_or(|l| is_generic_label(l, kind, i));
            let display_name =
                label.value().filter(|_| !generic).cloned().unwrap_or_else(|| format!("{}{i}", kind.prefix()));
            let (conf, note) = if generic {
                (
                    Confidence::Uncertain,
                    "the driver provides no label; what this sensor measures is board-specific".to_string(),
                )
            } else if label_is_authoritative(&name) {
                (Confidence::Verified, format!("label comes from the {name} driver, which defines its meaning"))
            } else {
                (
                    Confidence::Suspected,
                    "label comes from the driver or firmware; board vendors may wire channels differently".to_string(),
                )
            };
            let guess = (kind == SensorKind::Voltage && generic && is_superio(&name))
                .then(|| value.value().and_then(|v| rail_guess(*v)))
                .flatten();
            let rd = |suffix: &str| conv(root, &format!("{p}_{suffix}"), kind);
            channels.push(SensorChannel {
                kind,
                index: i,
                metric: MetricId::new("unset"), // assigned below once chip ids are unique
                label,
                display_name,
                mapping_confidence: conf,
                mapping_note: note,
                value,
                min: rd("min"),
                max: rd("max"),
                crit: rd("crit"),
                alarm: root.read_u64(format!("{p}_alarm")).map(|v| v != 0),
                source: input_path,
                rail_guess: guess,
            });
        }
    }
    Some(HwmonChip {
        id: MetricId::label_segment(&name),
        name,
        hwmon_dir: base,
        device_path,
        device_name,
        bus,
        driver,
        channels,
    })
}

/// Reads every hwmon chip.
///
/// # Errors
/// `NotPresent` when `/sys/class/hwmon` does not exist or is empty, otherwise the listing error.
#[must_use]
pub fn read_hwmon(root: &SysRoot) -> Reading<HwmonSnapshot> {
    let names = match root.list_dir("/sys/class/hwmon") {
        Reading::Value(n) => n,
        Reading::Unavailable(m) => return Reading::Unavailable(m),
    };
    let mut chips: Vec<HwmonChip> = names.iter().filter_map(|n| read_chip(root, n)).collect();
    if chips.is_empty() {
        return Reading::Unavailable(Missing::not_present("no hwmon chips registered"));
    }
    // Unique, boot-stable ids: duplicates are told apart by device name, never by hwmonN.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for c in &chips {
        *counts.entry(c.id.clone()).or_default() += 1;
    }
    let mut used: HashMap<String, usize> = HashMap::new();
    chips.sort_by_key(|a| (a.id.clone(), a.device_name.clone()));
    for c in &mut chips {
        if counts.get(&c.id).copied().unwrap_or(0) > 1
            && let Some(d) = &c.device_name
        {
            c.id = format!("{}_{}", c.id, MetricId::label_segment(d));
        }
        let n = used.entry(c.id.clone()).or_default();
        *n += 1;
        if *n > 1 {
            c.id = format!("{}_{}", c.id, n);
        }
    }
    for c in &mut chips {
        let mut seg_count: HashMap<String, usize> = HashMap::new();
        let segs: Vec<String> = c
            .channels
            .iter()
            .map(|ch| {
                let s = if ch.label.is_value() && ch.display_name != format!("{}{}", ch.kind.prefix(), ch.index) {
                    MetricId::label_segment(&ch.display_name)
                } else {
                    format!("{}{}", ch.kind.prefix(), ch.index)
                };
                *seg_count.entry(s.clone()).or_default() += 1;
                s
            })
            .collect();
        for (ch, s) in c.channels.iter_mut().zip(segs) {
            let seg = if seg_count.get(&s).copied().unwrap_or(0) > 1 {
                format!("{s}_{}{}", ch.kind.prefix(), ch.index)
            } else {
                s
            };
            ch.metric = MetricId::from_parts(&["hwmon", &c.id, &seg]);
        }
    }
    Reading::Value(HwmonSnapshot { chips })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rail_guess_is_uncertain_and_bounded() {
        let g = rail_guess(12.1).expect("near 12 V");
        assert_eq!(g.nominal_volts, 12.0);
        assert_eq!(g.confidence, Confidence::Uncertain);
        assert!(rail_guess(7.9).is_none());
        assert_eq!(rail_guess(3.28).map(|g| g.nominal_volts), Some(3.3));
    }

    #[test]
    fn bus_detection() {
        assert_eq!(bus_of("/sys/devices/platform/nct6775.656"), "platform");
        assert_eq!(bus_of("/sys/devices/pci0000:00/0000:00:18.3"), "pci");
        assert_eq!(bus_of("/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0"), "nvme");
        assert_eq!(bus_of("/sys/devices/LNXSYSTM:00/LNXTHERM:00/thermal_zone"), "acpi");
    }
}
