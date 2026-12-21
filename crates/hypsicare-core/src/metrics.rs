//! Metric identity, units, samples and statistics.

use crate::availability::Reading;
use crate::finding::Confidence;
use crate::time::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::LazyLock;

/// FNV-1a, 64 bit. Part of the recording format (see [`MetricId::short_hash`]): never change it.
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Plain kernel block-device names (and their partitions).
static BLOCK_SHAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?:sd|hd|vd|xvd)[a-z]{1,3}[0-9]{0,3}|nvme[0-9]{1,3}n[0-9]{1,4}(?:p[0-9]{1,3})?|mmcblk[0-9]{1,3}(?:p[0-9]{1,3})?|(?:loop|zram|nbd|rbd|drbd|bcache|ublkb)[0-9]{1,4}|md[0-9]{1,4}(?:p[0-9]{1,3})?|dm-[0-9]{1,4}|sr[0-9]{1,3}|ram[0-9]{1,3}|fd[0-9]|nullb[0-9]{1,3}|pmem[0-9]{1,3})$",
    )
    .expect("block shape regex")
});

/// Network interface names that carry only a kernel index or a bus slot (never an address or a free-form name).
static NET_SHAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:lo|(?:eth|wlan|wwan|usb|docker|virbr|br|tun|tap|wg|bond|vboxnet|vmnet|lxcbr|lxdbr|cni|ppp|ib|sit|dummy|ifb|vlan|can|vcan|tailscale)[0-9]{1,4}|en(?:[od][0-9]{1,5}|s[0-9]{1,5}|p[0-9]{1,4}s[0-9]{1,4}|P[0-9]{1,4}p[0-9]{1,4}s[0-9]{1,4})(?:[fudci][0-9]{1,4}){0,5}|wl(?:o[0-9]{1,5}|s[0-9]{1,5}|p[0-9]{1,4}s[0-9]{1,4})(?:[fudci][0-9]{1,4}){0,5}|ww(?:o[0-9]{1,5}|s[0-9]{1,5}|p[0-9]{1,4}s[0-9]{1,4})(?:[fudci][0-9]{1,4}){0,5})$",
    )
    .expect("net shape regex")
});

/// Mount-point segments of ids written by earlier builds that name no account: kept readable when read back.
const PLAIN_MOUNTS: [&str; 15] = [
    "root", "boot", "boot_efi", "efi", "home", "var", "tmp", "usr", "opt", "srv", "nix", "var_log", "var_lib", "run",
    "mnt",
];
const FS_LEAVES: [&str; 5] = ["total", "used", "free", "avail", "used_pct"];
const DISK_LEAVES: [&str; 11] = [
    "read_bps",
    "write_bps",
    "read_iops",
    "write_iops",
    "await_ms",
    "read_await_ms",
    "write_await_ms",
    "util",
    "queue_depth",
    "inflight",
    "smart",
];
const NET_LEAVES: [&str; 18] = [
    "rx_bps",
    "tx_bps",
    "rx_pps",
    "tx_pps",
    "rx_errs",
    "tx_errs",
    "rx_drops",
    "tx_drops",
    "carrier",
    "up",
    "carrier_changes",
    "speed",
    "duplex_full",
    "link_up",
    "rx_errors",
    "tx_errors",
    "rx_dropped",
    "tx_dropped",
];

/// `<prefix><8 hex>` with an optional `_N` collision suffix: a segment this module made.
fn is_hash_segment(seg: &str, prefix: &str) -> bool {
    seg.strip_prefix(prefix).is_some_and(|rest| {
        let rest = rest.split_once('_').map_or(rest, |(a, _)| a);
        rest.len() == 8 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn is_fs_hash_segment(seg: &str) -> bool {
    is_hash_segment(seg, "m")
}

/// Four or more consecutive two-digit hex tokens: a MAC address or a byte dump folded into a name.
fn has_hex_pair_run(s: &str) -> bool {
    let mut run = 0;
    for t in s.split('_') {
        if t.len() == 2 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            run += 1;
            if run >= 4 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// A `_`-separated token of a sanitised name that looks like an address, a serial number or a long code.
fn identifier_like_token(t: &str) -> bool {
    let digits = t.bytes().filter(u8::is_ascii_digit).count();
    let letters = t.bytes().filter(u8::is_ascii_alphabetic).count();
    let all_hex = !t.is_empty() && t.bytes().all(|b| b.is_ascii_hexdigit());
    (t.len() >= 6 && all_hex && digits >= 1) || digits >= 6 || (t.len() >= 10 && digits >= 3 && letters >= 3)
}

/// Stable dotted metric name, for example `cpu.total.util`, `cpu.core.7.freq`, `gpu.0.temp`,
/// `mem.used`, `gpu.0.vram.used`, `disk.nvme0n1.read_bps`, `net.enp5s0.rx_bps`,
/// `hwmon.<chip>.<label>`, `psi.cpu.some.avg10`, `thermal.throttle.core.count`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MetricId(pub String);

impl MetricId {
    /// Wraps a name. The caller is responsible for it being a stable dotted id.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// Joins already-sanitised segments with dots.
    #[must_use]
    pub fn from_parts(parts: &[&str]) -> Self {
        Self(parts.join("."))
    }

    /// Makes a free-form label (such as an hwmon label `"Package id 0"`) safe to use as one
    /// id segment: lowercase ASCII letters, digits and `_`; every run of other characters becomes
    /// a single `_`; leading/trailing `_` removed. Empty input yields `"unnamed"`.
    #[must_use]
    pub fn sanitize_segment(label: &str) -> String {
        let mut out = String::with_capacity(label.len());
        let mut pending_sep = false;
        for c in label.chars() {
            if c.is_ascii_alphanumeric() {
                if pending_sep && !out.is_empty() {
                    out.push('_');
                }
                pending_sep = false;
                out.push(c.to_ascii_lowercase());
            } else {
                pending_sep = true;
            }
        }
        if out.is_empty() { "unnamed".to_string() } else { out }
    }

    /// A short, stable, opaque tag for `s`: 8 hex digits of FNV-1a (64 bit, folded to 32). The algorithm is
    /// part of the recording format (ids written by one build are compared with another's) and must not change.
    /// It is not a secret: a guessable input (`/home/<name>`) can be confirmed by someone who already guesses it.
    #[must_use]
    pub fn short_hash(s: &str) -> String {
        let h = fnv1a64(s.as_bytes());
        format!("{:08x}", (h >> 32) as u32 ^ (h as u32))
    }

    /// Id segment of a filesystem: `root` for `/`, otherwise `m<short hash of the raw mount point>`. A mount
    /// point names accounts, volume labels and UUIDs (`/run/media/<account>/<label>`), so it never appears in
    /// an id; the readable path stays in the metric label.
    #[must_use]
    pub fn fs_segment(mount_point: &str) -> String {
        if mount_point == "/" { "root".to_string() } else { format!("m{}", Self::short_hash(mount_point)) }
    }

    /// Id segment of a block device. A plain kernel name (`sda`, `nvme0n1`, `dm-0`, `mmcblk0p1`) stays readable;
    /// anything else (a by-id style name with a model and serial, a path, a user-chosen alias) is `d<hash>`.
    /// A leading `/dev/` is ignored.
    #[must_use]
    pub fn block_segment(dev: &str) -> String {
        let name = dev.strip_prefix("/dev/").unwrap_or(dev);
        if BLOCK_SHAPE.is_match(name) { Self::sanitize_segment(name) } else { format!("d{}", Self::short_hash(dev)) }
    }

    /// `true` for a plain kernel block-device name (`sda`, `nvme0n1p2`, `mmcblk0`, `dm-3`, `md127`, `loop0`):
    /// a name that carries an index, never text that identifies the machine or its owner.
    #[must_use]
    pub fn is_kernel_block_name(name: &str) -> bool {
        BLOCK_SHAPE.is_match(name)
    }

    /// Id segment of a network interface. Kernel and udev names that carry only a slot or index (`lo`, `eth0`,
    /// `wlan0`, `enp4s0`, `wlp3s0`, `docker0`, `virbr0`) stay readable; every other name is `if<hash>`.
    /// Predictable names like `enx<mac>` embed the hardware address and a renamed interface may be named
    /// after anything, so only fixed shapes are kept (an allow-list, not a deny-list).
    #[must_use]
    pub fn net_segment(name: &str) -> String {
        if NET_SHAPE.is_match(name) { Self::sanitize_segment(name) } else { format!("if{}", Self::short_hash(name)) }
    }

    /// Id segment for a name a driver or a device provides (an hwmon chip, a sensor label, a device directory).
    /// The sanitised form is kept when it is short and has no token that looks like an address, a serial or
    /// another identifier (a run of six or more hex digits, six or more digits, a long letter-and-digit mix);
    /// otherwise `h<hash of the raw name>`.
    #[must_use]
    pub fn label_segment(raw: &str) -> String {
        let s = Self::sanitize_segment(raw);
        if s.len() > 40 || s.split('_').any(identifier_like_token) || has_hex_pair_run(&s) {
            format!("h{}", Self::short_hash(raw))
        } else {
            s
        }
    }

    /// `true` when `seg` is the opaque form (`<prefix><8 hex digits>`) a current build writes for a name that
    /// must not appear in an id.
    #[must_use]
    pub fn is_opaque_segment(seg: &str, prefix: &str) -> bool {
        is_hash_segment(seg, prefix)
    }

    /// Rewrites an id recorded by an earlier build, whose segments were built from mount points, interface and
    /// device names, to the form a current build would write: `fs.<mount path>.x` becomes `fs.m<hash>.x`, and a
    /// name that is not a plain kernel name becomes a hash in `net.`, `disk.` and `hwmon.` ids. `None` when the
    /// id needs no rewrite (or is not one of those families). The metric leaf (the last segment) decides
    /// whether an id belongs to a family, so sysctl names such as `fs.inotify.max_user_watches` are left alone.
    #[must_use]
    pub fn rewrite_legacy(id: &str) -> Option<String> {
        let parts: Vec<&str> = id.split('.').collect();
        let mut out: Vec<String> = parts.iter().map(|p| (*p).to_string()).collect();
        let leaf = *parts.last()?;
        match (parts.first().copied()?, parts.len()) {
            ("fs", 3) if FS_LEAVES.contains(&leaf) => {
                let seg = parts[1];
                if !(PLAIN_MOUNTS.contains(&seg) || is_fs_hash_segment(seg)) {
                    out[1] = format!("m{}", Self::short_hash(seg));
                }
            }
            ("net", 3) if NET_LEAVES.contains(&leaf) => {
                let seg = parts[1];
                if !NET_SHAPE.is_match(seg) && !is_hash_segment(seg, "if") {
                    out[1] = format!("if{}", Self::short_hash(seg));
                }
            }
            ("disk", 3 | 4) if DISK_LEAVES.contains(&leaf) || parts.get(2) == Some(&"smart") => {
                let seg = parts[1];
                if !BLOCK_SHAPE.is_match(&seg.replace('_', "-"))
                    && !BLOCK_SHAPE.is_match(seg)
                    && !is_hash_segment(seg, "d")
                {
                    out[1] = format!("d{}", Self::short_hash(seg));
                }
            }
            ("hwmon", n) if n >= 3 => {
                for i in 1..n {
                    let seg = parts[i];
                    if (seg.split('_').any(identifier_like_token) || has_hex_pair_run(seg))
                        && !is_hash_segment(seg, "h")
                    {
                        out[i] = format!("h{}", Self::short_hash(seg));
                    }
                }
            }
            // `cpu.hwmon.<chip>.<label>.temp` of earlier builds: the chip and label segments were raw names.
            ("cpu", n) if n >= 4 && parts[1] == "hwmon" => {
                for i in 2..n {
                    let seg = parts[i];
                    if (seg.split('_').any(identifier_like_token) || has_hex_pair_run(seg))
                        && !is_hash_segment(seg, "h")
                    {
                        out[i] = format!("h{}", Self::short_hash(seg));
                    }
                }
            }
            _ => {}
        }
        let new = out.join(".");
        (new != id).then_some(new)
    }

    /// The name as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `true` if the id is non-empty, has no empty segments and only `[A-Za-z0-9_-]` inside segments.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        !self.0.is_empty()
            && self
                .0
                .split('.')
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
    }
}

impl From<&str> for MetricId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl fmt::Display for MetricId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Physical unit of a metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub enum Unit {
    /// 0..100 percent.
    Percent,
    /// Hertz.
    Hertz,
    /// Degrees Celsius.
    Celsius,
    /// Watts.
    Watts,
    /// Volts.
    Volts,
    /// Amperes.
    Amps,
    /// Revolutions per minute.
    Rpm,
    /// Bytes.
    Bytes,
    /// Bytes per second.
    BytesPerSec,
    /// Bits per second.
    BitsPerSec,
    /// A plain count.
    Count,
    /// Events per second.
    CountPerSec,
    /// Seconds.
    Seconds,
    /// Milliseconds.
    Millis,
    /// Unitless ratio 0..1.
    Ratio,
    /// No unit.
    None,
    /// A unit written by a newer version.
    #[serde(other)]
    Unknown,
}
crate::compat::lenient_unit_enum!(Unit);

impl Unit {
    /// Short display symbol.
    #[must_use]
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Percent => "%",
            Self::Hertz => "Hz",
            Self::Celsius => "\u{b0}C",
            Self::Watts => "W",
            Self::Volts => "V",
            Self::Amps => "A",
            Self::Rpm => "RPM",
            Self::Bytes => "B",
            Self::BytesPerSec => "B/s",
            Self::BitsPerSec => "bit/s",
            Self::Count => "",
            Self::CountPerSec => "/s",
            Self::Seconds => "s",
            Self::Millis => "ms",
            Self::Ratio => "",
            Self::None | Self::Unknown => "",
        }
    }
}

/// Describes one metric: unit, label and where it came from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricDesc {
    /// Stable id.
    pub id: MetricId,
    /// Unit of the values.
    pub unit: Unit,
    /// Human label.
    pub label: String,
    /// Where the value is read from, for example `/sys/class/hwmon/hwmon2/temp1_input` or `nvml`.
    pub source: String,
    /// How sure the collector is that this id names what the label says (for example that a
    /// given hwmon channel really is the CPU package temperature).
    pub mapping_confidence: Confidence,
}

/// One measurement of one metric at one time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    /// When it was taken.
    pub ts: Timestamp,
    /// Which metric.
    pub metric: MetricId,
    /// The value, or why there is none.
    pub value: Reading<f64>,
}

impl Sample {
    /// Builds a sample.
    #[must_use]
    pub fn new(ts: Timestamp, metric: impl Into<MetricId>, value: Reading<f64>) -> Self {
        Self { ts, metric: metric.into(), value }
    }
}

/// Summary of the *present* values of a series. Never exists for an all-missing series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Most recent present value.
    #[serde(with = "crate::availability::wire_float::float64")]
    pub current: f64,
    /// Minimum present value.
    #[serde(with = "crate::availability::wire_float::float64")]
    pub min: f64,
    /// Maximum present value.
    #[serde(with = "crate::availability::wire_float::float64")]
    pub max: f64,
    /// Arithmetic mean of present values.
    #[serde(with = "crate::availability::wire_float::float64")]
    pub avg: f64,
    /// Number of present values (always at least 1).
    pub n: u64,
    /// Number of missing samples that were seen and not counted in the statistics.
    pub missing: u64,
}

/// Incrementally computes [`Stats`]. Missing samples are never mixed into the numbers: they
/// are counted separately. Non-finite floats count as missing.
#[derive(Debug, Clone, PartialEq)]
pub struct StatsAccumulator {
    current: Option<f64>,
    min: f64,
    max: f64,
    mean: f64,
    n: u64,
    missing: u64,
}

impl StatsAccumulator {
    /// An empty accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self { current: None, min: f64::INFINITY, max: f64::NEG_INFINITY, mean: 0.0, n: 0, missing: 0 }
    }

    /// Adds a reading (present values update the statistics, others bump the missing count).
    pub fn push(&mut self, r: &Reading<f64>) {
        match r {
            Reading::Value(v) => self.push_value(*v),
            Reading::Unavailable(_) => self.push_missing(),
        }
    }

    /// Adds a present value. `NaN`/infinite values are counted as missing.
    pub fn push_value(&mut self, v: f64) {
        if !v.is_finite() {
            self.push_missing();
            return;
        }
        self.n += 1;
        self.current = Some(v);
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        // Incremental mean: stable for long series.
        self.mean += (v - self.mean) / self.n as f64;
    }

    /// Counts one missing sample.
    pub fn push_missing(&mut self) {
        self.missing += 1;
    }

    /// Number of present values so far.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.n
    }

    /// Number of missing samples so far.
    #[must_use]
    pub fn missing(&self) -> u64 {
        self.missing
    }

    /// The statistics so far, or `None` if no present value has been seen (so an all-missing
    /// series can never be displayed as zero).
    #[must_use]
    pub fn finish(&self) -> Option<Stats> {
        let current = self.current?;
        Some(Stats { current, min: self.min, max: self.max, avg: self.mean, n: self.n, missing: self.missing })
    }
}

impl Default for StatsAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> Extend<&'a Reading<f64>> for StatsAccumulator {
    fn extend<I: IntoIterator<Item = &'a Reading<f64>>>(&mut self, iter: I) {
        for r in iter {
            self.push(r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::availability::Unavailable;
    use proptest::prelude::*;

    #[test]
    fn empty_and_all_missing_have_no_stats() {
        let mut a = StatsAccumulator::new();
        assert!(a.finish().is_none());
        a.push(&Reading::missing(Unavailable::NotSampled));
        a.push(&Reading::missing(Unavailable::Error));
        assert!(a.finish().is_none());
        assert_eq!(a.missing(), 2);
        assert_eq!(a.count(), 0);
    }

    #[test]
    fn stats_ignore_missing_and_count_them() {
        let mut a = StatsAccumulator::new();
        for r in [
            Reading::Value(10.0),
            Reading::missing(Unavailable::PermissionDenied),
            Reading::Value(30.0),
            Reading::Value(20.0),
            Reading::missing(Unavailable::NotSampled),
        ] {
            a.push(&r);
        }
        let s = a.finish().unwrap();
        assert_eq!(s.n, 3);
        assert_eq!(s.missing, 2);
        assert_eq!(s.current, 20.0);
        assert_eq!(s.min, 10.0);
        assert_eq!(s.max, 30.0);
        assert!((s.avg - 20.0).abs() < 1e-12);
    }

    #[test]
    fn non_finite_counts_as_missing() {
        let mut a = StatsAccumulator::new();
        a.push_value(f64::NAN);
        a.push_value(f64::INFINITY);
        a.push_value(1.0);
        let s = a.finish().unwrap();
        assert_eq!((s.n, s.missing), (1, 2));
    }

    #[test]
    fn sanitize_and_wellformed() {
        assert_eq!(MetricId::sanitize_segment("Package id 0"), "package_id_0");
        assert_eq!(MetricId::sanitize_segment("  --  "), "unnamed");
        assert_eq!(MetricId::sanitize_segment("Tctl"), "tctl");
        assert!(MetricId::new("cpu.core.7.freq").is_well_formed());
        assert!(!MetricId::new("cpu..x").is_well_formed());
        assert!(!MetricId::new("").is_well_formed());
        assert_eq!(MetricId::from_parts(&["net", "enp5s0", "rx_bps"]).as_str(), "net.enp5s0.rx_bps");
    }

    #[test]
    fn unit_unknown_forward_compat() {
        let u: Unit = serde_json::from_str("\"Parsecs\"").unwrap();
        assert_eq!(u, Unit::Unknown);
        assert_eq!(Unit::Celsius.symbol(), "\u{b0}C");
    }

    proptest! {
        #[test]
        fn stats_bounds_hold(vals in proptest::collection::vec(proptest::option::of(-1e6_f64..1e6), 0..200)) {
            let mut a = StatsAccumulator::new();
            let mut present = Vec::new();
            for v in &vals {
                match v {
                    Some(x) => { a.push(&Reading::Value(*x)); present.push(*x); }
                    None => a.push(&Reading::missing(Unavailable::NotSampled)),
                }
            }
            match a.finish() {
                None => prop_assert!(present.is_empty()),
                Some(s) => {
                    prop_assert_eq!(s.n as usize, present.len());
                    prop_assert_eq!(s.missing as usize, vals.len() - present.len());
                    prop_assert!(s.min <= s.avg + 1e-6 && s.avg <= s.max + 1e-6);
                    prop_assert_eq!(s.current, *present.last().unwrap());
                }
            }
        }

        #[test]
        fn sanitize_is_wellformed(s in ".{0,60}") {
            let seg = MetricId::sanitize_segment(&s);
            prop_assert!(MetricId::new(seg).is_well_formed());
        }
    }
}
