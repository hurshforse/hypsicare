//! Generic hwmon collector and the shared hwmon scanner.
//!
//! Every `temp*_input`, `fan*_input`, `in*_input`, `curr*_input`, `power*_input` / `power*_average` and
//! `freq*_input` of every chip under `/sys/class/hwmon` becomes a metric `hwmon.<chip>.<label>`. A sensor with a
//! `*_label` file is mapped with [`Confidence::Verified`]; an unlabelled one only with
//! [`Confidence::Uncertain`] because its meaning is a guess from the chip type.
//!
//! Chip name segments must be unique: when two chips share a name (two `nvme` drives, two `amdgpu`) the name of
//! the parent device (a PCI address, for example) is appended; the volatile `hwmonN` number is the last resort.

use crate::collector::Collector;
use crate::util::{Out, desc, scale_int};
use hypsicare_core::{Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Unit};
use std::collections::{HashMap, HashSet};

const HWMON_DIR: &str = "/sys/class/hwmon";
/// A rescan for newly appeared chips happens every this many samples.
const RESCAN_EVERY: u32 = 30;

/// The physical quantity an hwmon input measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HwmonKind {
    /// `temp*`: milli-degrees Celsius.
    Temp,
    /// `fan*`: revolutions per minute.
    Fan,
    /// `in*`: millivolts.
    Voltage,
    /// `curr*`: milliamps.
    Current,
    /// `power*`: microwatts.
    Power,
    /// `freq*`: hertz.
    Frequency,
}

impl HwmonKind {
    /// The unit after conversion from the sysfs scale.
    #[must_use]
    pub fn unit(self) -> Unit {
        match self {
            Self::Temp => Unit::Celsius,
            Self::Fan => Unit::Rpm,
            Self::Voltage => Unit::Volts,
            Self::Current => Unit::Amps,
            Self::Power => Unit::Watts,
            Self::Frequency => Unit::Hertz,
        }
    }

    /// Multiplier from the raw sysfs integer to [`HwmonKind::unit`].
    #[must_use]
    pub fn scale(self) -> f64 {
        match self {
            Self::Temp | Self::Voltage | Self::Current => 1e-3,
            Self::Power => 1e-6,
            Self::Fan | Self::Frequency => 1.0,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Temp => "temp",
            Self::Fan => "fan",
            Self::Voltage => "in",
            Self::Current => "curr",
            Self::Power => "power",
            Self::Frequency => "freq",
        }
    }
}

/// One readable input of a chip.
#[derive(Debug, Clone, PartialEq)]
pub struct HwmonInput {
    /// What it measures.
    pub kind: HwmonKind,
    /// File name inside the hwmon directory, for example `temp1_input`.
    pub file: String,
    /// The channel number (`1` for `temp1_input`).
    pub index: u32,
    /// Contents of the matching `*_label` file, if there is one.
    pub label: Option<String>,
}

/// One `/sys/class/hwmon/hwmonN` chip.
#[derive(Debug, Clone, PartialEq)]
pub struct HwmonChip {
    /// Directory name, for example `hwmon2` (not stable across boots).
    pub dir: String,
    /// Contents of `name`, for example `k10temp`.
    pub name: String,
    /// Basename of the `device` link target (PCI address, `nvme0`, ...), if any.
    pub device: Option<String>,
    /// Unique, sanitised id segment used in metric ids.
    pub id: String,
    /// All inputs found.
    pub inputs: Vec<HwmonInput>,
}

/// What makes a chip *this* chip regardless of the volatile `hwmonN` number: its `name` and the basename of its
/// `device` link (PCI address, `nvme0`, `coretemp.0`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChipIdentity {
    /// Contents of the `name` file (or the directory name when the chip has none).
    pub name: String,
    /// Basename of the `device` link target, if the chip has one.
    pub device: Option<String>,
}

impl ChipIdentity {
    /// Reads the identity of `/sys/class/hwmon/<dir>` right now. `Unavailable(NotPresent)` when the directory is
    /// gone.
    pub(crate) fn read(root: &SysRoot, dir: &str) -> Reading<ChipIdentity> {
        let base = format!("{HWMON_DIR}/{dir}");
        let name = match root.read_trimmed(format!("{base}/name")) {
            Reading::Value(n) if !n.is_empty() => n,
            // A chip without a `name` file is identified by its directory name when the directory still exists.
            _ if root.list_dir(&base).is_value() => dir.to_string(),
            Reading::Unavailable(m) => return Reading::Unavailable(m),
            Reading::Value(_) => return Reading::Unavailable(Missing::not_present(format!("{base} is gone"))),
        };
        let device = root
            .read_link(format!("{base}/device"))
            .into_value()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        Reading::Value(ChipIdentity { name, device })
    }
}

/// Verifies, once per sample and chip directory, that `hwmonN` still is the chip a metric was bound to.
///
/// The kernel hands out hwmon numbers lowest-free, so a number can be reused by a different chip after the first
/// one went away; reading the old path then returns another sensor's value.
#[derive(Debug, Default)]
pub(crate) struct IdentityGuard {
    seen: HashMap<String, Reading<ChipIdentity>>,
    mismatch: bool,
}

impl IdentityGuard {
    /// Starts a new sample (forgets what was verified in the last one).
    pub(crate) fn begin_sample(&mut self) {
        self.seen.clear();
        self.mismatch = false;
    }

    /// `Ok(())` when `/sys/class/hwmon/<dir>` is still `expected`; otherwise why it is not.
    pub(crate) fn check(&mut self, root: &SysRoot, dir: &str, expected: &ChipIdentity) -> Result<(), Missing> {
        let now = self.seen.entry(dir.to_string()).or_insert_with(|| ChipIdentity::read(root, dir));
        match now {
            Reading::Value(id) if id == expected => Ok(()),
            Reading::Value(id) => {
                self.mismatch = true;
                Err(Missing::not_present(format!(
                    "{dir} is now `{}`, not `{}`: the original chip is gone",
                    id.name, expected.name
                )))
            }
            Reading::Unavailable(m) => {
                self.mismatch = true;
                Err(m.clone())
            }
        }
    }

    /// True when a check in this sample failed (the caller should rescan soon: the chip may be back elsewhere).
    pub(crate) fn saw_mismatch(&self) -> bool {
        self.mismatch
    }
}

impl HwmonChip {
    /// The identity of this chip (name plus device).
    #[must_use]
    pub fn identity(&self) -> ChipIdentity {
        ChipIdentity { name: self.name.clone(), device: self.device.clone() }
    }

    /// Logical sysfs path of one of this chip's files.
    #[must_use]
    pub fn path(&self, file: &str) -> String {
        format!("{HWMON_DIR}/{}/{file}", self.dir)
    }
}

/// Classifies a file name such as `temp3_input` into `(kind, index, stem)`.
fn classify(file: &str) -> Option<(HwmonKind, u32, String)> {
    let (stem, suffix) = file.rsplit_once('_')?;
    for kind in [
        HwmonKind::Temp,
        HwmonKind::Fan,
        HwmonKind::Voltage,
        HwmonKind::Current,
        HwmonKind::Power,
        HwmonKind::Frequency,
    ] {
        let Some(num) = stem.strip_prefix(kind.prefix()) else { continue };
        let Ok(index) = num.parse::<u32>() else { continue };
        let ok = match kind {
            HwmonKind::Power => suffix == "input" || suffix == "average",
            _ => suffix == "input",
        };
        if ok {
            return Some((kind, index, stem.to_string()));
        }
    }
    None
}

/// Scans `/sys/class/hwmon` and returns every chip with its inputs, ordered by directory name.
///
/// Unreadable chips are skipped (a chip whose `name` cannot be read is kept under its directory name);
/// an absent hwmon class yields an empty list.
#[must_use]
pub fn scan_hwmon(root: &SysRoot) -> Vec<HwmonChip> {
    let Some(dirs) = root.list_dir(HWMON_DIR).into_value() else { return Vec::new() };
    let mut chips = Vec::new();
    for dir in dirs {
        let base = format!("{HWMON_DIR}/{dir}");
        let Some(files) = root.list_dir(&base).into_value() else { continue };
        let name = root.read_trimmed(format!("{base}/name")).into_value().filter(|n| !n.is_empty());
        let device = root
            .read_link(format!("{base}/device"))
            .into_value()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        let mut inputs: Vec<(String, HwmonInput)> = Vec::new();
        let mut have_input_stem: HashSet<String> = HashSet::new();
        for f in &files {
            if let Some((kind, index, stem)) = classify(f) {
                if f.ends_with("_input") {
                    have_input_stem.insert(stem.clone());
                }
                let label = root.read_trimmed(format!("{base}/{stem}_label")).into_value().filter(|l| !l.is_empty());
                inputs.push((stem, HwmonInput { kind, file: f.clone(), index, label }));
            }
        }
        // `powerN_average` is only used when there is no `powerN_input` for the same channel.
        inputs.retain(|(stem, i)| !(i.file.ends_with("_average") && have_input_stem.contains(stem)));
        let mut inputs: Vec<HwmonInput> = inputs.into_iter().map(|(_, i)| i).collect();
        inputs.sort_by(|a, b| (a.kind.prefix(), a.index, &a.file).cmp(&(b.kind.prefix(), b.index, &b.file)));
        chips.push(HwmonChip {
            id: MetricId::label_segment(name.as_deref().unwrap_or(&dir)),
            name: name.unwrap_or_else(|| dir.clone()),
            dir,
            device,
            inputs,
        });
    }
    assign_unique_ids(&mut chips);
    chips
}

/// Makes `HwmonChip::id` unique: device name first, then the hwmon directory.
fn assign_unique_ids(chips: &mut [HwmonChip]) {
    let mut count: HashMap<String, usize> = HashMap::new();
    for c in chips.iter() {
        *count.entry(c.id.clone()).or_default() += 1;
    }
    for c in chips.iter_mut() {
        if count[&c.id] > 1
            && let Some(dev) = &c.device
        {
            c.id = format!("{}.{}", c.id, MetricId::label_segment(dev));
        }
    }
    let mut count: HashMap<String, usize> = HashMap::new();
    for c in chips.iter() {
        *count.entry(c.id.clone()).or_default() += 1;
    }
    for c in chips.iter_mut() {
        if count[&c.id] > 1 {
            c.id = format!("{}.{}", c.id, c.dir);
        }
    }
}

/// The metric id segment of one input: its label when it has one, else the channel name; unique within a chip.
fn input_segments(chip: &HwmonChip) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for i in &chip.inputs {
        let stem = i.file.rsplit_once('_').map_or(i.file.as_str(), |(s, _)| s);
        let mut seg = match &i.label {
            Some(l) => MetricId::label_segment(l),
            None => MetricId::label_segment(stem),
        };
        if used.contains(&seg) {
            seg = format!("{seg}_{}", MetricId::label_segment(stem));
        }
        used.insert(seg.clone());
        out.push(seg);
    }
    out
}

#[derive(Debug, Clone)]
struct Entry {
    id: MetricId,
    dir: String,
    file: String,
    identity: ChipIdentity,
    kind: HwmonKind,
    label: String,
    confidence: Confidence,
}

impl Entry {
    fn path(&self) -> String {
        format!("{HWMON_DIR}/{}/{}", self.dir, self.file)
    }
}

/// Samples every input of every hwmon chip.
#[derive(Debug)]
pub struct HwmonCollector {
    root: SysRoot,
    entries: Vec<Entry>,
    index: HashMap<MetricId, usize>,
    /// Chip identity to the id segment it was given the first time it was seen (ids never change afterwards).
    chip_ids: HashMap<ChipIdentity, String>,
    guard: IdentityGuard,
    since_scan: u32,
    rescan_soon: bool,
    was_mismatch: bool,
    first_scan: bool,
}

impl HwmonCollector {
    /// Scans the hwmon class once.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        let mut c = Self {
            root: root.clone(),
            entries: Vec::new(),
            index: HashMap::new(),
            chip_ids: HashMap::new(),
            guard: IdentityGuard::default(),
            since_scan: 0,
            rescan_soon: false,
            was_mismatch: false,
            first_scan: true,
        };
        c.rescan();
        c
    }

    /// The id segment for a chip: the one it already has, else its scan-time id, else (when that segment belongs
    /// to another chip) one disambiguated by device and finally by directory.
    fn chip_segment(&mut self, chip: &HwmonChip) -> String {
        let identity = chip.identity();
        if let Some(s) = self.chip_ids.get(&identity) {
            return s.clone();
        }
        let taken = |s: &str, ids: &HashMap<ChipIdentity, String>| ids.values().any(|v| v == s);
        let base = MetricId::label_segment(&chip.name);
        let mut seg = if self.first_scan { chip.id.clone() } else { base.clone() };
        if taken(&seg, &self.chip_ids) {
            if let Some(dev) = &chip.device {
                seg = format!("{base}.{}", MetricId::label_segment(dev));
            }
            if taken(&seg, &self.chip_ids) {
                seg = format!("{base}.{}", chip.dir);
            }
        }
        self.chip_ids.insert(identity, seg.clone());
        seg
    }

    /// Looks for chips that appeared since the last scan. Known metrics are never removed and keep their ids; a
    /// metric whose chip came back under a new `hwmonN` number is re-pointed at the new path, but only when the
    /// chip's name and device match exactly.
    pub fn rescan(&mut self) {
        self.rescan_soon = false;
        let chips = scan_hwmon(&self.root);
        // Scan-time ids are unique among the chips present right now; use them for the first scan only.
        for chip in chips {
            let seg_chip = self.chip_segment(&chip);
            let segs = input_segments(&chip);
            for (inp, seg) in chip.inputs.iter().zip(segs) {
                let id = MetricId(format!("hwmon.{seg_chip}.{seg}"));
                let (label, confidence) = match &inp.label {
                    Some(l) => (format!("{} {}", chip.name, l), Confidence::Verified),
                    None => (format!("{} {}", chip.name, inp.file.trim_end_matches("_input")), Confidence::Uncertain),
                };
                let entry = Entry {
                    id: id.clone(),
                    dir: chip.dir.clone(),
                    file: inp.file.clone(),
                    identity: chip.identity(),
                    kind: inp.kind,
                    label,
                    confidence,
                };
                match self.index.get(&id) {
                    Some(&i) => self.entries[i] = entry,
                    None => {
                        self.index.insert(id, self.entries.len());
                        self.entries.push(entry);
                    }
                }
            }
        }
        self.first_scan = false;
    }
}

impl Collector for HwmonCollector {
    fn name(&self) -> &'static str {
        "hwmon"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        self.entries.iter().map(|e| desc(&e.id, e.kind.unit(), &e.label, e.path(), e.confidence)).collect()
    }

    fn sample(&mut self) -> Vec<Sample> {
        self.since_scan += 1;
        if self.since_scan >= RESCAN_EVERY || self.rescan_soon {
            self.since_scan = 0;
            self.rescan();
        }
        self.guard.begin_sample();
        let mut out = Out::new();
        for e in &self.entries {
            let v = match self.guard.check(&self.root, &e.dir, &e.identity) {
                Ok(()) => self.root.read_i64(e.path()).and_then(|raw| scale_int(raw, e.kind.scale())),
                Err(m) => Reading::Unavailable(m),
            };
            out.put(&e.id, v);
        }
        let mismatch = self.guard.saw_mismatch();
        self.rescan_soon = mismatch && !self.was_mismatch;
        self.was_mismatch = mismatch;
        out.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use hypsicare_core::{Reading, Unavailable};

    #[test]
    fn classify_names() {
        assert!(matches!(classify("temp1_input"), Some((HwmonKind::Temp, 1, _))));
        assert!(matches!(classify("power1_average"), Some((HwmonKind::Power, 1, _))));
        assert!(classify("temp1_max").is_none());
        assert!(classify("tempx_input").is_none());
        assert!(classify("fan_input").is_none());
        assert!(classify("name").is_none());
    }

    #[test]
    fn labelled_is_verified_unlabelled_uncertain_and_ids_unique() {
        let f = Fixture::empty();
        f.put("/sys/class/hwmon/hwmon0/name", "nvme\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "41850\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Composite\n");
        f.put("/sys/class/hwmon/hwmon0/temp2_input", "30000\n");
        f.put("/sys/class/hwmon/hwmon1/name", "nvme\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_input", "50000\n");
        f.put("/sys/class/hwmon/hwmon1/power1_average", "5000000\n");
        let mut c = HwmonCollector::new(&f.root());
        let d = c.describe();
        let ids: HashSet<_> = d.iter().map(|d| d.id.0.clone()).collect();
        assert_eq!(ids.len(), d.len(), "ids unique: {d:?}");
        assert!(d.iter().all(|d| d.id.is_well_formed()));
        let comp = d.iter().find(|d| d.label.contains("Composite")).expect("composite");
        assert_eq!(comp.mapping_confidence, Confidence::Verified);
        let t2 = d.iter().find(|d| d.source.ends_with("hwmon0/temp2_input")).expect("temp2");
        assert_eq!(t2.mapping_confidence, Confidence::Uncertain);
        let s = c.sample();
        let v = |needle: &str| {
            let desc = d.iter().find(|d| d.source.contains(needle)).expect("desc");
            s.iter().find(|x| x.metric == desc.id).expect("sample").value.clone()
        };
        assert_eq!(v("hwmon0/temp1_input"), Reading::Value(41.85));
        assert_eq!(v("hwmon1/power1_average"), Reading::Value(5.0));
    }

    #[test]
    fn names_that_identify_a_device_never_reach_ids() {
        let f = Fixture::empty();
        // a Bluetooth peripheral's battery registers a chip named after its address; its sensor label carries a serial
        f.put("/sys/class/hwmon/hwmon0/name", "hid_a4c138abcdef_battery\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "30000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "S4EWNX0M999999\n");
        f.put("/sys/class/hwmon/hwmon1/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_input", "50000\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_label", "Tctl\n");
        let c = HwmonCollector::new(&f.root());
        let d = c.describe();
        let bad = |id: &str| ["a4c138", "abcdef", "s4ewnx", "999999"].iter().any(|b| id.to_lowercase().contains(b));
        assert!(d.iter().all(|d| !bad(&d.id.0)), "{d:?}");
        assert!(d.iter().any(|d| d.id.0 == "hwmon.k10temp.tctl"), "ordinary names stay readable: {d:?}");
        // the readable name is kept in the label, which the boundary redacts
        assert!(d.iter().any(|d| d.label.contains("hid_a4c138abcdef_battery")));
    }

    #[test]
    fn sensor_loss_and_permission() {
        let f = Fixture::empty();
        f.put("/sys/class/hwmon/hwmon0/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "55000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Tctl\n");
        let mut c = HwmonCollector::new(&f.root());
        assert!(c.sample()[0].value.is_value());
        f.remove("/sys/class/hwmon/hwmon0/temp1_input");
        let s = c.sample();
        assert_eq!(s[0].value.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        // describe still lists it
        assert_eq!(c.describe().len(), 1);
    }

    #[test]
    fn reused_hwmon_number_is_not_another_chips_sensor() {
        let f = Fixture::empty();
        f.put("/sys/class/hwmon/hwmon0/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "90000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Tctl\n");
        let mut c = HwmonCollector::new(&f.root());
        assert_eq!(c.sample()[0].value, Reading::Value(90.0));
        // k10temp goes away; the kernel gives hwmon0 to acpitz
        std::fs::remove_dir_all(f.root().path("/sys/class/hwmon/hwmon0")).expect("rm");
        f.put("/sys/class/hwmon/hwmon0/name", "acpitz\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "27800\n");
        for _ in 0..35 {
            let s = c.sample();
            let t = s.iter().find(|x| x.metric.0 == "hwmon.k10temp.tctl").expect("tctl");
            assert_eq!(t.value.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent), "{t:?}");
        }
        // the acpitz sensor is discovered under its own id
        assert!(c.describe().iter().any(|d| d.id.0 == "hwmon.acpitz.temp1"));
        // k10temp returns as hwmon3 and the old id is re-pointed by exact identity
        f.put("/sys/class/hwmon/hwmon3/name", "k10temp\n");
        f.put("/sys/class/hwmon/hwmon3/temp1_input", "61000\n");
        f.put("/sys/class/hwmon/hwmon3/temp1_label", "Tctl\n");
        let mut seen = false;
        for _ in 0..40 {
            let s = c.sample();
            let t = s.iter().find(|x| x.metric.0 == "hwmon.k10temp.tctl").expect("tctl");
            if t.value == Reading::Value(61.0) {
                seen = true;
                break;
            }
        }
        assert!(seen, "old id follows the chip to its new hwmon number");
    }

    #[test]
    fn metric_id_stays_when_a_second_same_named_chip_appears() {
        let f = Fixture::empty();
        f.put("/sys/class/hwmon/hwmon0/name", "nvme\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "41000\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_label", "Composite\n");
        f.symlink("/sys/class/hwmon/hwmon0/device", "../../../nvme0");
        let mut c = HwmonCollector::new(&f.root());
        assert!(c.describe().iter().any(|d| d.id.0 == "hwmon.nvme.composite"));
        f.put("/sys/class/hwmon/hwmon1/name", "nvme\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_input", "52000\n");
        f.put("/sys/class/hwmon/hwmon1/temp1_label", "Composite\n");
        f.symlink("/sys/class/hwmon/hwmon1/device", "../../../nvme1");
        c.rescan();
        let ids: Vec<String> = c.describe().into_iter().map(|d| d.id.0).collect();
        assert!(ids.contains(&"hwmon.nvme.composite".to_string()), "{ids:?}");
        assert!(ids.contains(&"hwmon.nvme.nvme1.composite".to_string()), "{ids:?}");
        assert_eq!(ids.len(), 2, "no duplicate series for the first chip: {ids:?}");
        let s = c.sample();
        let v = |id: &str| s.iter().find(|x| x.metric.0 == id).expect("sample").value.clone();
        assert_eq!(v("hwmon.nvme.composite"), Reading::Value(41.0));
        assert_eq!(v("hwmon.nvme.nvme1.composite"), Reading::Value(52.0));
    }

    #[test]
    fn garbage_value_is_error_not_zero() {
        let f = Fixture::empty();
        f.put("/sys/class/hwmon/hwmon0/name", "x\n");
        f.put("/sys/class/hwmon/hwmon0/temp1_input", "N/A\n");
        let mut c = HwmonCollector::new(&f.root());
        assert_eq!(c.sample()[0].value.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn classify_never_panics(name in "\\PC{0,40}") {
            let _ = classify(&name);
        }

        #[test]
        fn classify_accepts_all_real_names(i in 0u32..100) {
            for (p, kind) in [("temp", HwmonKind::Temp), ("fan", HwmonKind::Fan), ("in", HwmonKind::Voltage), ("curr", HwmonKind::Current), ("power", HwmonKind::Power), ("freq", HwmonKind::Frequency)] {
                let got = classify(&format!("{p}{i}_input")).expect("classified");
                prop_assert_eq!((got.0, got.1), (kind, i));
            }
        }
    }
}
