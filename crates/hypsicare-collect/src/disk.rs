//! Disk collector: block-device I/O from `/proc/diskstats` and filesystem usage from `mountinfo` + `statvfs`.
//!
//! Per whole block device `DEV` (partitions are not listed; `/sys/block` decides what is a whole device):
//!
//! | metric id | unit | notes |
//! |---|---|---|
//! | `disk.DEV.read_bps` / `write_bps` | B/s | sectors are always 512 bytes in diskstats |
//! | `disk.DEV.read_iops` / `write_iops` | /s | completed requests |
//! | `disk.DEV.await_ms` / `read_await_ms` / `write_await_ms` | ms | time spent per completed request; `NotSampled` when nothing completed in the interval (latency of zero requests is undefined, not 0) |
//! | `disk.DEV.util` | % | share of the interval with at least one request in flight (`io_ticks`), capped at 100 |
//! | `disk.DEV.queue_depth` | count | average queue size over the interval (`weighted io_ticks / interval`) |
//! | `disk.DEV.inflight` | count | requests in flight right now |
//!
//! Per mount `MP` (`root` for `/`, otherwise `m<hash of the mount point>`: a mount point names accounts, volume
//! labels and filesystem UUIDs, so it is in the metric label, never in the id):
//! `fs.MP.total`, `fs.MP.used`, `fs.MP.free`, `fs.MP.avail` (bytes) and `fs.MP.used_pct` (`df` semantics:
//! `used / (used + avail)`).
//!
//! # Blocking
//!
//! `statvfs` is only called for local filesystems; network and FUSE mounts, pseudo filesystems and read-only
//! images are skipped by [`DiskCollector::mounts`] because a stale network mount could block the thread forever.

use crate::collector::Collector;
use crate::delta::{CounterWidth, Delta, DeltaTracker};
use crate::util::{Out, desc, to_f64};
use hypsicare_core::{
    Confidence, MetricDesc, MetricId, Missing, Reading, Sample, SysRoot, Timestamp, Unavailable, Unit,
};
use std::collections::{HashMap, HashSet};

const MAX_MOUNTS: usize = 128;

/// Which block devices are reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskFilter {
    /// Include `loop*` devices (default: no).
    pub include_loop: bool,
    /// Include `ram*` devices (default: no).
    pub include_ram: bool,
    /// Include `zram*` devices (default: yes; they back swap and are relevant under memory pressure).
    pub include_zram: bool,
}

impl Default for DiskFilter {
    fn default() -> Self {
        Self { include_loop: false, include_ram: false, include_zram: true }
    }
}

impl DiskFilter {
    fn accepts(&self, name: &str) -> bool {
        if name.starts_with("zram") {
            return self.include_zram;
        }
        if name.starts_with("loop") {
            return self.include_loop;
        }
        if name.starts_with("ram") {
            return self.include_ram;
        }
        true
    }
}

/// Static facts about a block device.
#[derive(Debug, Clone, PartialEq)]
pub struct DiskInfo {
    /// Kernel name, for example `nvme0n1`.
    pub name: String,
    /// Capacity in bytes.
    pub size_bytes: Reading<u64>,
    /// `true` for spinning disks.
    pub rotational: Reading<bool>,
    /// `device/model` (not present for virtual devices).
    pub model: Reading<String>,
    /// `removable` flag.
    pub removable: Reading<bool>,
}

/// A mounted filesystem with its current usage.
#[derive(Debug, Clone, PartialEq)]
pub struct MountInfo {
    /// Mount point (octal escapes of `mountinfo` decoded).
    pub mount_point: String,
    /// Filesystem type, for example `ext4`.
    pub fs_type: String,
    /// Mount source, for example `/dev/nvme0n1p2`.
    pub source: String,
    /// `major:minor` of the backing device.
    pub device: String,
    /// Mounted read-only.
    pub read_only: bool,
    /// Total size in bytes.
    pub total_bytes: Reading<u64>,
    /// Used bytes (`total - free`).
    pub used_bytes: Reading<u64>,
    /// Free bytes including the root-reserved part.
    pub free_bytes: Reading<u64>,
    /// Bytes available to unprivileged users.
    pub avail_bytes: Reading<u64>,
}

/// Counter widths of the eight tracked `/proc/diskstats` fields. The kernel prints the time fields (ms reading,
/// ms writing, io_ticks, weighted ticks) as `unsigned int`, so they wrap at 2^32 ms (about 49.7 days of
/// accumulated time on a busy device) while counts and sectors are 64-bit. A wrap is a normal interval, not a reset.
const DISKSTATS_WIDTHS: [CounterWidth; 8] = {
    let t = CounterWidth::WrapAt(u32::MAX as u64);
    [CounterWidth::Reset, CounterWidth::Reset, t, CounterWidth::Reset, CounterWidth::Reset, t, t, t]
};

/// One parsed `diskstats` row: the 8 tracked counters and the instantaneous in-flight count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DiskRow {
    pub(crate) counters: [u64; 8],
    pub(crate) inflight: u64,
}

/// Parses `/proc/diskstats` into `name -> row`. Short or non-numeric lines are skipped.
pub(crate) fn parse_diskstats(text: &str) -> HashMap<String, DiskRow> {
    let mut m = HashMap::new();
    for line in text.lines() {
        let t: Vec<&str> = line.split_ascii_whitespace().collect();
        if t.len() < 14 {
            continue;
        }
        let nums: Option<Vec<u64>> = t[3..14].iter().map(|x| x.parse().ok()).collect();
        let Some(n) = nums else { continue };
        // reads, sectors read, ms reading, writes, sectors written, ms writing, io_ticks, weighted ticks
        m.insert(
            t[2].to_string(),
            DiskRow { counters: [n[0], n[2], n[3], n[4], n[6], n[7], n[9], n[10]], inflight: n[8] },
        );
    }
    m
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawMount {
    pub(crate) mount_point: String,
    pub(crate) root: String,
    pub(crate) fs_type: String,
    pub(crate) source: String,
    pub(crate) device: String,
    pub(crate) read_only: bool,
}

/// Decodes the `\040`-style octal escapes used in `mountinfo`.
pub(crate) fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses `/proc/self/mountinfo`.
pub(crate) fn parse_mountinfo(text: &str) -> Vec<RawMount> {
    let mut v = Vec::new();
    for line in text.lines() {
        let t: Vec<&str> = line.split_ascii_whitespace().collect();
        // id parent major:minor root mountpoint opts [optional...] - fstype source superopts
        let Some(sep) = t.iter().position(|x| *x == "-") else { continue };
        if sep < 6 || t.len() < sep + 3 {
            continue;
        }
        v.push(RawMount {
            device: t[2].to_string(),
            root: unescape_mount(t[3]),
            mount_point: unescape_mount(t[4]),
            read_only: t[5].split(',').any(|o| o == "ro"),
            fs_type: t[sep + 1].to_string(),
            source: unescape_mount(t[sep + 2]),
        });
    }
    v
}

const SKIP_FS: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "securityfs",
    "debugfs",
    "tracefs",
    "pstore",
    "bpf",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "binfmt_misc",
    "selinuxfs",
    "efivarfs",
    "ramfs",
    "rpc_pipefs",
    "nsfs",
    "squashfs",
    "erofs",
    "iso9660",
    "overlay",
    "nfs",
    "nfs4",
    "cifs",
    "smb3",
    "smbfs",
    "ncpfs",
    "afs",
    "9p",
    "ceph",
    "glusterfs",
    "lustre",
    "sshfs",
];

fn is_local_fs(fs: &str) -> bool {
    !SKIP_FS.contains(&fs) && !fs.starts_with("fuse.")
}

/// Id segment of a mount point: `/` is `root`, otherwise `m<hash>`. The path itself names accounts, volume
/// labels and filesystem UUIDs, so it stays out of the id and lives in the (redacted) metric label.
fn mount_segment(mp: &str) -> String {
    MetricId::fs_segment(mp)
}

#[derive(Debug)]
struct Disk {
    name: String,
    seg: String,
    tracker: DeltaTracker<8>,
}

impl Disk {
    fn id(&self, what: &str) -> MetricId {
        MetricId(format!("disk.{}.{what}", self.seg))
    }
}

#[derive(Debug)]
struct Fs {
    mount_point: String,
    seg: String,
}

impl Fs {
    fn id(&self, what: &str) -> MetricId {
        MetricId(format!("fs.{}.{what}", self.seg))
    }
}

/// Samples block-device I/O and filesystem usage.
#[derive(Debug)]
pub struct DiskCollector {
    root: SysRoot,
    filter: DiskFilter,
    disks: Vec<Disk>,
    fs: Vec<Fs>,
}

impl DiskCollector {
    /// A collector with the default [`DiskFilter`].
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self::with_filter(root, DiskFilter::default())
    }

    /// A collector with an explicit device filter.
    #[must_use]
    pub fn with_filter(root: &SysRoot, filter: DiskFilter) -> Self {
        let mut c = Self { root: root.clone(), filter, disks: Vec::new(), fs: Vec::new() };
        c.discover_disks();
        c.discover_fs();
        c
    }

    fn discover_disks(&mut self) {
        let (Some(block), Some(stats)) =
            (self.root.list_dir("/sys/block").into_value(), self.root.read_to_string("/proc/diskstats").into_value())
        else {
            return;
        };
        let rows = parse_diskstats(&stats);
        let mut used: HashSet<String> = self.disks.iter().map(|d| d.seg.clone()).collect();
        for name in block {
            if !rows.contains_key(&name) || !self.filter.accepts(&name) || self.disks.iter().any(|d| d.name == name) {
                continue;
            }
            let base = MetricId::block_segment(&name);
            let mut seg = base.clone();
            let mut n = 2;
            while used.contains(&seg) {
                seg = format!("{base}_{n}");
                n += 1;
            }
            used.insert(seg.clone());
            self.disks.push(Disk { name, seg, tracker: DeltaTracker::with_widths(DISKSTATS_WIDTHS) });
        }
    }

    fn discover_fs(&mut self) {
        for m in self.local_mounts() {
            if self.fs.iter().any(|f| f.mount_point == m.mount_point) {
                continue;
            }
            let base = mount_segment(&m.mount_point);
            let mut seg = base.clone();
            let mut n = 2;
            while self.fs.iter().any(|f| f.seg == seg) {
                seg = format!("{base}_{n}");
                n += 1;
            }
            self.fs.push(Fs { mount_point: m.mount_point, seg });
        }
    }

    fn local_mounts(&self) -> Vec<RawMount> {
        let Some(text) = self.root.read_to_string("/proc/self/mountinfo").into_value() else { return Vec::new() };
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut out = Vec::new();
        for m in parse_mountinfo(&text) {
            if !is_local_fs(&m.fs_type)
                || m.mount_point.starts_with("/proc/")
                || m.mount_point.starts_with("/run/credentials/")
            {
                continue;
            }
            if !seen.insert((m.device.clone(), m.root.clone())) {
                continue; // bind mount of something already listed
            }
            out.push(m);
            if out.len() >= MAX_MOUNTS {
                break;
            }
        }
        out
    }

    fn statvfs(&self, mount_point: &str) -> Reading<[u64; 4]> {
        let path = if self.root.is_real() {
            std::path::PathBuf::from(mount_point)
        } else {
            let p = self.root.path(mount_point);
            if !p.exists() {
                return Reading::Unavailable(Missing::not_present(format!("{mount_point} (not in fixture tree)")));
            }
            p
        };
        match rustix::fs::statvfs(&path) {
            Ok(s) => {
                if s.f_blocks == 0 {
                    return Reading::Unavailable(Missing::unsupported("filesystem reports no block counts"));
                }
                let fr = s.f_frsize.max(1);
                let (Some(total), Some(free), Some(avail)) =
                    (s.f_blocks.checked_mul(fr), s.f_bfree.checked_mul(fr), s.f_bavail.checked_mul(fr))
                else {
                    return Reading::Unavailable(Missing::error("statvfs size overflow"));
                };
                let Some(used) = total.checked_sub(free) else {
                    return Reading::Unavailable(Missing::error("statvfs: free exceeds total"));
                };
                Reading::Value([total, used, free, avail])
            }
            Err(e) => Reading::Unavailable(Missing::from_io(&std::io::Error::from(e), mount_point)),
        }
    }

    /// Currently mounted local filesystems with usage.
    #[must_use]
    pub fn mounts(&self) -> Vec<MountInfo> {
        self.local_mounts()
            .into_iter()
            .map(|m| {
                let u = self.statvfs(&m.mount_point);
                let pick = |i: usize| u.as_ref().map(|v| v[i]);
                MountInfo {
                    total_bytes: pick(0),
                    used_bytes: pick(1),
                    free_bytes: pick(2),
                    avail_bytes: pick(3),
                    mount_point: m.mount_point,
                    fs_type: m.fs_type,
                    source: m.source,
                    device: m.device,
                    read_only: m.read_only,
                }
            })
            .collect()
    }

    /// Static information for every tracked device that currently exists.
    #[must_use]
    pub fn devices(&self) -> Vec<DiskInfo> {
        self.disks
            .iter()
            .filter(|d| self.root.is_dir(format!("/sys/block/{}", d.name)))
            .map(|d| {
                let b = format!("/sys/block/{}", d.name);
                let flag = |f: &str| {
                    self.root.read_u64(format!("{b}/{f}")).and_then(|v| match v {
                        0 => Reading::Value(false),
                        1 => Reading::Value(true),
                        _ => Reading::Unavailable(Missing::error(format!("{f}: unexpected value {v}"))),
                    })
                };
                DiskInfo {
                    name: d.name.clone(),
                    size_bytes: self.root.read_u64(format!("{b}/size")).map(|s| s.saturating_mul(512)),
                    rotational: flag("queue/rotational"),
                    model: self.root.read_trimmed(format!("{b}/device/model")),
                    removable: flag("removable"),
                }
            })
            .collect()
    }

    fn sample_disks(&mut self, out: &mut Out, ts: Timestamp) {
        let rows: Reading<HashMap<String, DiskRow>> =
            self.root.read_to_string("/proc/diskstats").map(|t| parse_diskstats(&t));
        for d in &mut self.disks {
            let present = self.root.is_dir(format!("/sys/block/{}", d.name));
            let row: Reading<DiskRow> = match (&rows, present) {
                (Reading::Unavailable(m), _) => Reading::Unavailable(m.clone()),
                (_, false) => Reading::Unavailable(Missing::not_present(format!("{} removed", d.name))),
                (Reading::Value(map), true) => map.get(&d.name).map_or_else(
                    || Reading::Unavailable(Missing::not_present(format!("{} not in /proc/diskstats", d.name))),
                    |r| Reading::Value(*r),
                ),
            };
            let delta = d.tracker.update_reading(ts, row.as_ref().map(|r| r.counters));
            put_disk(out, d, &delta, &row);
        }
    }

    fn sample_fs(&self, out: &mut Out) {
        let mounted: HashSet<String> = self.local_mounts().into_iter().map(|m| m.mount_point).collect();
        for f in &self.fs {
            let u = if mounted.contains(&f.mount_point) {
                self.statvfs(&f.mount_point)
            } else {
                Reading::Unavailable(Missing::not_present(format!("{} not mounted", f.mount_point)))
            };
            for (i, what) in ["total", "used", "free", "avail"].into_iter().enumerate() {
                out.put(&f.id(what), u.as_ref().and_then(|v| Reading::finite(v[i] as f64)));
            }
            let pct = u.and_then(|v| {
                let denom = v[1] as f64 + v[3] as f64;
                if denom <= 0.0 {
                    Reading::Unavailable(Missing::unsupported("filesystem has no usable blocks"))
                } else {
                    Reading::finite(v[1] as f64 * 100.0 / denom)
                }
            });
            out.put(&f.id("used_pct"), pct);
        }
    }
}

fn put_disk(out: &mut Out, d: &Disk, delta: &Reading<Delta<8>>, row: &Reading<DiskRow>) {
    let from = |f: &dyn Fn(&Delta<8>) -> Reading<f64>| match delta {
        Reading::Value(x) => f(x),
        Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
    };
    out.put(&d.id("read_bps"), from(&|x| Reading::finite(x.delta[1] as f64 * 512.0 / x.secs)));
    out.put(&d.id("write_bps"), from(&|x| Reading::finite(x.delta[4] as f64 * 512.0 / x.secs)));
    out.put(&d.id("read_iops"), from(&|x| Reading::finite(x.rate(0))));
    out.put(&d.id("write_iops"), from(&|x| Reading::finite(x.rate(3))));
    let wait = |ios: u128, ms: u128| -> Reading<f64> {
        if ios == 0 {
            Reading::missing_with(Unavailable::NotSampled, "no request completed in interval; latency undefined")
        } else {
            Reading::finite(ms as f64 / ios as f64)
        }
    };
    let g = |x: &Delta<8>, i: usize| u128::from(x.delta[i]);
    out.put(&d.id("read_await_ms"), from(&|x| wait(g(x, 0), g(x, 2))));
    out.put(&d.id("write_await_ms"), from(&|x| wait(g(x, 3), g(x, 5))));
    out.put(&d.id("await_ms"), from(&|x| wait(g(x, 0) + g(x, 3), g(x, 2) + g(x, 5))));
    out.put(&d.id("util"), from(&|x| Reading::finite((x.delta[6] as f64 / (x.secs * 1000.0) * 100.0).min(100.0))));
    out.put(&d.id("queue_depth"), from(&|x| Reading::finite(x.delta[7] as f64 / (x.secs * 1000.0))));
    out.put(&d.id("inflight"), to_f64(row.as_ref().map(|r| r.inflight)));
}

impl Collector for DiskCollector {
    fn name(&self) -> &'static str {
        "disk"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        let mut d = Vec::new();
        for disk in &self.disks {
            let l = |w: &str| format!("{} {w}", disk.name);
            let v = Confidence::Verified;
            for (id, unit, what) in [
                ("read_bps", Unit::BytesPerSec, "read throughput"),
                ("write_bps", Unit::BytesPerSec, "write throughput"),
                ("read_iops", Unit::CountPerSec, "read IOPS"),
                ("write_iops", Unit::CountPerSec, "write IOPS"),
                ("await_ms", Unit::Millis, "average request latency"),
                ("read_await_ms", Unit::Millis, "average read latency"),
                ("write_await_ms", Unit::Millis, "average write latency"),
                ("util", Unit::Percent, "utilisation (time busy)"),
                ("queue_depth", Unit::Count, "average queue depth"),
                ("inflight", Unit::Count, "requests in flight"),
            ] {
                d.push(desc(&disk.id(id), unit, l(what), "/proc/diskstats", v));
            }
        }
        for f in &self.fs {
            let l = |w: &str| format!("{} {w}", f.mount_point);
            let src = "/proc/self/mountinfo + statvfs";
            for (id, unit, what) in [
                ("total", Unit::Bytes, "size"),
                ("used", Unit::Bytes, "used"),
                ("free", Unit::Bytes, "free"),
                ("avail", Unit::Bytes, "available to users"),
                ("used_pct", Unit::Percent, "used"),
            ] {
                d.push(desc(&f.id(id), unit, l(what), src, Confidence::Verified));
            }
        }
        d
    }

    fn sample(&mut self) -> Vec<Sample> {
        self.discover_disks();
        self.discover_fs();
        let mut out = Out::new();
        let ts = out.ts;
        self.sample_disks(&mut out, ts);
        self.sample_fs(&mut out);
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

    #[allow(clippy::too_many_arguments)]
    fn stats(reads: u64, rsect: u64, rms: u64, writes: u64, wsect: u64, wms: u64, io: u64, w: u64) -> String {
        format!(
            "   8       0 sda {reads} 0 {rsect} {rms} {writes} 0 {wsect} {wms} 2 {io} {w} 0 0 0 0 0 0\n   8       1 sda1 1 0 8 1 1 0 8 1 0 1 1 0 0 0 0 0 0\n   7       0 loop0 1 0 8 1 0 0 0 0 0 1 1 0 0 0 0 0 0\n"
        )
    }

    fn fixture() -> Fixture {
        let f = Fixture::empty();
        f.put("/sys/block/sda/size", "2000\n");
        f.put("/sys/block/sda/queue/rotational", "0\n");
        f.put("/sys/block/loop0/size", "0\n");
        f
    }

    #[test]
    fn io_rates_and_latency() {
        let f = fixture();
        f.put("/proc/diskstats", &stats(100, 2000, 50, 10, 400, 20, 100, 200));
        let mut c = DiskCollector::new(&f.root());
        let a = c.sample();
        assert_eq!(val(&a, "disk.sda.read_bps").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        assert!(!c.describe().iter().any(|d| d.id.0.contains("loop0") || d.id.0.contains("sda1")));
        f.put("/proc/diskstats", &stats(200, 4000, 150, 10, 400, 20, 600, 1200));
        std::thread::sleep(std::time::Duration::from_millis(30));
        let b = c.sample();
        let bps = val(&b, "disk.sda.read_bps").into_value().expect("bps");
        assert!(bps > 0.0);
        // 100 reads took 100 ms => 1 ms each
        assert_eq!(val(&b, "disk.sda.read_await_ms"), Reading::Value(1.0));
        // no writes completed: latency undefined, not zero
        assert_eq!(val(&b, "disk.sda.write_await_ms").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        assert_eq!(val(&b, "disk.sda.util"), Reading::Value(100.0)); // 500 ms busy in ~30 ms: capped
        assert!(val(&b, "disk.sda.queue_depth").into_value().expect("qd") > 1.0);
        assert_eq!(val(&b, "disk.sda.inflight"), Reading::Value(2.0));
        let info = c.devices();
        assert_eq!(info[0].size_bytes, Reading::Value(2000 * 512));
        assert_eq!(info[0].rotational, Reading::Value(false));
        assert!(info[0].model.is_unavailable());
    }

    #[test]
    fn thirty_two_bit_time_counters_wrap_instead_of_resetting() {
        let f = fixture();
        // ms reading, ms writing, io_ticks and weighted ticks sit just below 2^32
        f.put(
            "/proc/diskstats",
            &stats(100, 2000, 4_294_967_000, 10, 400, 4_294_967_000, 4_294_967_100, 4_294_967_200),
        );
        let mut c = DiskCollector::new(&f.root());
        let _ = c.sample();
        // 100 more reads that took 346 ms in total: the 32-bit counter wrapped to 50
        f.put("/proc/diskstats", &stats(200, 4000, 50, 10, 400, 4_294_967_000, 4_294_967_100, 4_294_967_200));
        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = c.sample();
        let v = val(&b, "disk.sda.read_await_ms");
        assert!((v.into_value().expect("computed, not NotSampled") - 3.46).abs() < 1e-9);
        assert!(val(&b, "disk.sda.read_iops").is_value());
        // a genuine reset (small to smaller) is still a reset
        f.put("/proc/diskstats", &stats(1, 1, 1, 1, 1, 1, 1, 1));
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(val(&c.sample(), "disk.sda.read_iops").is_unavailable());
    }

    #[test]
    fn counter_reset_and_unplug() {
        let f = fixture();
        f.put("/proc/diskstats", &stats(100, 2000, 50, 10, 400, 20, 100, 200));
        let mut c = DiskCollector::new(&f.root());
        let _ = c.sample();
        f.put("/proc/diskstats", &stats(1, 1, 1, 1, 1, 1, 1, 1));
        std::thread::sleep(std::time::Duration::from_millis(5));
        let r = c.sample();
        assert_eq!(val(&r, "disk.sda.read_iops").missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        std::fs::remove_dir_all(f.root().path("/sys/block/sda")).expect("rm");
        f.put("/proc/diskstats", "");
        let g = c.sample();
        assert_eq!(val(&g, "disk.sda.read_iops").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert_eq!(val(&g, "disk.sda.inflight").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn mountinfo_parsing_and_statvfs_in_fixture() {
        let text = "36 35 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw\n\
                    40 36 0:30 / /proc rw - proc proc rw\n\
                    41 36 8:3 / /mnt/with\\040space rw,ro - ext4 /dev/sda3 ro\n\
                    42 36 0:50 / /net rw - nfs4 srv:/x rw\n\
                    43 36 8:2 / /bindmount rw - ext4 /dev/sda2 rw\n\
                    44 36 0:60 / /mnt/fuse rw - fuse.sshfs u@h:/ rw\n\
                    bad line\n";
        let m = parse_mountinfo(text);
        assert_eq!(m.len(), 6);
        assert_eq!(m[2].mount_point, "/mnt/with space");
        let f = fixture();
        f.put("/proc/diskstats", &stats(1, 1, 1, 1, 1, 1, 1, 1));
        f.put("/proc/self/mountinfo", text);
        std::fs::create_dir_all(f.root().path("/")).expect("mkdir");
        let mut c = DiskCollector::new(&f.root());
        let mounts = c.mounts();
        // proc, nfs4, fuse and the bind mount of the same device+root are skipped
        let mps: Vec<_> = mounts.iter().map(|m| m.mount_point.as_str()).collect();
        assert_eq!(mps, ["/", "/mnt/with space"]);
        assert!(mounts[0].total_bytes.is_value());
        assert_eq!(mounts[1].total_bytes.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        let s = c.sample();
        assert!(val(&s, "fs.root.used_pct").into_value().expect("pct") >= 0.0);
        assert!(val(&s, "fs.root.total").into_value().expect("total") > 0.0);
        let spaced = format!("fs.{}.total", MetricId::fs_segment("/mnt/with space"));
        assert!(val(&s, &spaced).is_unavailable());
        // the id carries no part of the mount point (it names accounts, labels and UUIDs); the label does
        assert!(!spaced.contains("mnt") && !spaced.contains("space"), "{spaced}");
        let described = c.describe();
        let d = described.iter().find(|d| d.id.as_str() == spaced).expect("described");
        assert!(d.label.contains("/mnt/with space"), "{}", d.label);
        // unmounted later
        f.put("/proc/self/mountinfo", "");
        let s = c.sample();
        assert_eq!(val(&s, "fs.root.used").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
    }

    #[test]
    fn mount_points_with_accounts_and_uuids_never_reach_ids() {
        let text = "36 35 8:2 / / rw - ext4 /dev/sda2 rw\n\
                    41 36 8:3 / /home/plantuser rw - ext4 /dev/sda3 rw\n\
                    42 36 8:4 / /run/media/plantuser/3f1d2c4b-1111-2222-3333-444455556666 rw - ext4 /dev/sda4 rw\n\
                    43 36 8:5 / /run/media/plantuser/Games rw - ext4 /dev/sda5 rw\n";
        let f = fixture();
        f.put("/proc/diskstats", &stats(1, 1, 1, 1, 1, 1, 1, 1));
        f.put("/proc/self/mountinfo", text);
        let mut c = DiskCollector::new(&f.root());
        let d = c.describe();
        let fs_ids: Vec<&str> = d.iter().map(|d| d.id.as_str()).filter(|i| i.starts_with("fs.")).collect();
        assert_eq!(fs_ids.len(), 4 * 5, "{fs_ids:?}");
        for id in fs_ids.iter().chain(c.sample().iter().map(|s| s.metric.as_str()).collect::<Vec<_>>().iter()) {
            for bad in ["plantuser", "3f1d", "1111", "games", "media", "home"] {
                assert!(!id.contains(bad), "{id} contains {bad}");
            }
        }
        // the readable path is in the label
        assert!(d.iter().any(|d| d.label == "/run/media/plantuser/Games used"));
        // ids are unique and stable across a rebuild
        let again: Vec<String> = DiskCollector::new(&f.root()).describe().into_iter().map(|d| d.id.0).collect();
        let first: Vec<String> = d.into_iter().map(|d| d.id.0).collect();
        assert_eq!(first, again);
    }

    #[test]
    fn hostile_diskstats() {
        assert!(
            parse_diskstats(
                "a b c d\n8 0 sda x y z 1 2 3 4 5 6 7\n8 0 sdb 1 2 3 4 5 6 7 8 9 10 99999999999999999999999\n"
            )
            .is_empty()
        );
        assert_eq!(unescape_mount("a\\134b\\9z\\0"), "a\\b\\9z\\0");
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn parsers_never_panic(text in "\\PC{0,800}") {
            let _ = parse_diskstats(&text);
            let _ = parse_mountinfo(&text);
            let _ = unescape_mount(&text);
        }

        #[test]
        fn unescape_inverts_escape(s in "[ -~\\t]{0,40}") {
            let escaped: String = s
                .chars()
                .map(|c| match c {
                    ' ' => "\\040".to_string(),
                    '\\' => "\\134".to_string(),
                    '\t' => "\\011".to_string(),
                    c => c.to_string(),
                })
                .collect();
            prop_assert_eq!(unescape_mount(&escaped), s);
        }

        #[test]
        fn diskstats_roundtrip(n in proptest::collection::vec(0u64..u64::MAX, 11)) {
            let line = format!("8 0 sda {}\n", n.iter().map(u64::to_string).collect::<Vec<_>>().join(" "));
            let m = parse_diskstats(&line);
            let r = m.get("sda").expect("row");
            prop_assert_eq!(r.inflight, n[8]);
            prop_assert_eq!(r.counters[0], n[0]);
            prop_assert_eq!(r.counters[7], n[10]);
        }
    }
}
