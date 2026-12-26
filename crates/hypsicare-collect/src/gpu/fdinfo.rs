//! DRM `fdinfo` per-process GPU accounting (amdgpu, i915, xe, nouveau and others that implement
//! `drm-usage-stats`).
//!
//! Finding which processes hold a DRM file descriptor means listing every `/proc/<pid>/fd`, which costs tens of
//! thousands of `readlink`s on a busy desktop. The scanner therefore looks for clients only every
//! [`SCAN_INTERVAL`] and, in between, re-reads the `fdinfo` files it already knows. A scan looks at the descriptors
//! of new processes and of those whose number of open files changed, plus a share of the others so that each gets
//! its turn every [`TURNS`] scans. How long a new client can go unseen:
//!
//! * at most 10 s when its process is new or has more or fewer files open than at the last scan;
//! * at most 60 s when the process closed exactly as many files as it opened, or when it could not be read before;
//! * where the kernel does not tell the number of open files (before Linux 6.2), always at most 10 s.
//!
//! Drivers without usage statistics (NVIDIA's writes none) make every scan useless. When all GPUs belong to such a
//! driver and a scan has confirmed it, the next one is only [`SILENT_SCAN_INTERVAL`] later.
//!
//! Processes of other users are invisible without privileges; their number is in [`FdinfoScanner::denied`].

use crate::delta::DeltaTracker;
use crate::procfs::ProcFs;
use hypsicare_core::{Missing, Reading, SysRoot, Timestamp, Unavailable};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Time between two scans for new DRM clients.
pub(crate) const SCAN_INTERVAL: Duration = Duration::from_secs(10);
/// A process whose number of open files stays the same is looked at every this many scans.
const TURNS: u32 = 6;
/// Time between two scans when the drivers of all GPUs are known to write no usage statistics.
const SILENT_SCAN_INTERVAL: Duration = Duration::from_secs(300);
const MAX_PIDS: usize = 8192;
/// Where the device files of DRM clients are.
const DRM_DEVICES: &str = "/dev/dri/";

/// Parsed contents of one DRM `fdinfo` file.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct FdInfo {
    pub(crate) driver: Option<String>,
    pub(crate) pdev: Option<String>,
    pub(crate) client_id: Option<u64>,
    /// `(engine, busy nanoseconds)` (`drm-engine-*`: amdgpu, i915, panfrost, ...).
    pub(crate) engines: Vec<(String, u64)>,
    /// `(engine class, cycles used, total cycles)` (`drm-cycles-*` with `drm-total-cycles-*`: xe, and
    /// drivers that cannot report time).
    pub(crate) cycles: Vec<(String, u64, u64)>,
    /// Device-local memory in bytes.
    pub(crate) vram_bytes: Option<u64>,
}

fn kib_or_bytes(v: &str) -> Option<u64> {
    let mut it = v.split_ascii_whitespace();
    let n: u64 = it.next()?.parse().ok()?;
    let mul = match it.next() {
        None | Some("B") => 1,
        Some("KiB") => 1024,
        Some("MiB") => 1024 * 1024,
        Some("GiB") => 1024 * 1024 * 1024,
        Some(_) => return None,
    };
    n.checked_mul(mul)
}

/// Sum of the memory lines of one group (`drm-resident-*`, `drm-total-*`). One line that cannot be parsed makes
/// the whole group unusable: a partial sum would understate, and `0` would claim the process holds nothing.
#[derive(Debug, Default, Clone, Copy)]
struct MemGroup {
    sum: Option<u64>,
    poisoned: bool,
}

impl MemGroup {
    fn add(&mut self, v: &str) {
        match kib_or_bytes(v) {
            Some(b) => self.sum = Some(self.sum.unwrap_or(0).saturating_add(b)),
            None => self.poisoned = true,
        }
    }

    fn get(self) -> Option<u64> {
        if self.poisoned { None } else { self.sum }
    }
}

/// First whitespace separated token as an integer (`"12 ns"` -> 12).
fn first_u64(v: &str) -> Option<u64> {
    v.split_ascii_whitespace().next().and_then(|n| n.parse().ok())
}

/// Parses an `fdinfo` file. Returns `None` if it is not a DRM file (`drm-driver` absent).
pub(crate) fn parse_fdinfo(text: &str) -> Option<FdInfo> {
    let mut f = FdInfo::default();
    let (mut resident, mut total) = (MemGroup::default(), MemGroup::default());
    let mut memory = None::<u64>;
    let mut used: HashMap<String, u64> = HashMap::new();
    let mut totals: HashMap<String, u64> = HashMap::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim();
        match k {
            "drm-driver" => f.driver = Some(v.to_string()),
            "drm-pdev" => f.pdev = Some(v.to_lowercase()),
            "drm-client-id" => f.client_id = v.parse().ok(),
            _ => {
                if let Some(e) = k.strip_prefix("drm-engine-") {
                    if !e.starts_with("capacity-")
                        && let Some(ns) = first_u64(v)
                    {
                        f.engines.push((e.to_string(), ns));
                    }
                } else if let Some(e) = k.strip_prefix("drm-total-cycles-") {
                    if let Some(n) = first_u64(v) {
                        totals.insert(e.to_string(), n);
                    }
                } else if let Some(e) = k.strip_prefix("drm-cycles-") {
                    if let Some(n) = first_u64(v) {
                        used.insert(e.to_string(), n);
                    }
                } else if k.starts_with("drm-resident-vram") || k.starts_with("drm-resident-local") {
                    resident.add(v);
                } else if k == "drm-memory-vram" {
                    memory = kib_or_bytes(v);
                } else if k.starts_with("drm-total-vram") || k.starts_with("drm-total-local") {
                    total.add(v);
                }
            }
        }
    }
    f.driver.as_ref()?;
    f.vram_bytes = resident.get().or(memory).or(total.get());
    let mut cycles: Vec<(String, u64, u64)> =
        used.into_iter().filter_map(|(e, c)| totals.get(&e).map(|&t| (e, c, t))).collect();
    cycles.sort();
    f.cycles = cycles;
    Some(f)
}

/// One process's usage of one GPU as seen through fdinfo.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FdUsage {
    pub(crate) pid: u32,
    pub(crate) pdev: Option<String>,
    pub(crate) vram_bytes: Option<u64>,
    pub(crate) gpu_percent: Reading<f64>,
}

/// An open DRM file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrmFile {
    pid: u32,
    fd: u32,
    /// The client it belonged to when it was last read; several descriptors can share one.
    client: Option<u64>,
}

/// What the last look at the descriptors of a process found.
#[derive(Debug, Clone, Copy)]
struct Looked {
    open_files: Option<u64>,
    denied: bool,
}

/// Incremental scanner. Owns the per-client engine-time trackers.
#[derive(Debug)]
pub(crate) struct FdinfoScanner {
    fs: Option<ProcFs>,
    /// Open DRM files, by pid and descriptor.
    known: Vec<DrmFile>,
    looked: HashMap<u32, Looked>,
    last_scan: Option<Instant>,
    scans: u32,
    /// Every GPU belongs to a driver that is not expected to write usage statistics.
    all_expected_silent: bool,
    /// The DRM files read last had no usage statistics, none of them.
    silent: bool,
    trackers: HashMap<(u32, u64, String), DeltaTracker<1>>,
    cycle_trackers: HashMap<(u32, u64, String), DeltaTracker<2>>,
    /// Processes whose fd directory could not be listed.
    pub(crate) denied: usize,
    devices: String,
}

impl Default for FdinfoScanner {
    fn default() -> Self {
        Self {
            fs: None,
            known: Vec::new(),
            looked: HashMap::new(),
            last_scan: None,
            scans: 0,
            all_expected_silent: false,
            silent: false,
            trackers: HashMap::new(),
            cycle_trackers: HashMap::new(),
            denied: 0,
            devices: DRM_DEVICES.to_string(),
        }
    }
}

impl FdinfoScanner {
    /// Says whether every GPU belongs to a driver that is not expected to write usage statistics.
    pub(crate) fn expect_silence(&mut self, all: bool) {
        self.all_expected_silent = all;
    }

    /// The GPUs or their drivers changed: what was learned about them no longer counts.
    pub(crate) fn devices_changed(&mut self) {
        self.silent = false;
    }

    fn scan_interval(&self) -> Duration {
        if self.all_expected_silent && self.silent { SILENT_SCAN_INTERVAL } else { SCAN_INTERVAL }
    }

    /// Reads the current usage of every known DRM client. `force_full` looks at every process, whatever is known.
    ///
    /// Every counter is stamped immediately before its own `fdinfo` file is read, so neither the (slow) scan of
    /// `/proc/*/fd` nor the other files widen or shrink the interval a rate is divided by.
    pub(crate) fn scan(&mut self, root: &SysRoot, force_full: bool) -> Vec<FdUsage> {
        let mut fs = self.fs.take().unwrap_or_else(|| ProcFs::new(root));
        if force_full || self.last_scan.is_none_or(|t| t.elapsed() >= self.scan_interval()) {
            self.find_clients(&mut fs, force_full || self.silent);
            self.last_scan = Some(Instant::now());
        }
        // one client may be reachable through several (dup'd) fds: read only the first per (pid, client id)
        let mut seen: HashSet<(u32, u64)> = HashSet::new();
        let mut per_client: Vec<(u32, u64, FdInfo, Timestamp)> = Vec::new();
        let mut without_stats = false;
        self.known.retain_mut(|f| {
            if f.client.is_some_and(|c| seen.contains(&(f.pid, c))) {
                return true;
            }
            let read_ts = crate::util::now();
            let Ok(text) = fs.read(f.pid, &format!("fdinfo/{}", f.fd)) else {
                self.looked.remove(&f.pid); // closed, or the process is gone: look at it again next time
                return false;
            };
            let Some(info) = parse_fdinfo(&String::from_utf8_lossy(text)) else {
                without_stats = true;
                return false;
            };
            f.client = info.client_id;
            let client = info.client_id.unwrap_or(u64::from(f.fd) | (1 << 63));
            if seen.insert((f.pid, client)) {
                per_client.push((f.pid, client, info, read_ts));
            }
            true
        });
        self.fs = Some(fs);
        if without_stats || !per_client.is_empty() {
            self.silent = per_client.is_empty();
        }
        let mut engine_pct: HashMap<(u32, Option<String>), HashMap<String, f64>> = HashMap::new();
        let mut vram: HashMap<(u32, Option<String>), Option<u64>> = HashMap::new();
        let mut live_keys: HashSet<(u32, u64, String)> = HashSet::new();
        let mut live_cycle_keys: HashSet<(u32, u64, String)> = HashSet::new();
        for (pid, client, info, ts) in per_client {
            let who = (pid, info.pdev.clone());
            let v = vram.entry(who.clone()).or_insert(None);
            if let Some(b) = info.vram_bytes {
                *v = Some(v.unwrap_or(0).saturating_add(b));
            }
            let per_engine = engine_pct.entry(who).or_default();
            for (engine, ns) in &info.engines {
                let key = (pid, client, engine.clone());
                live_keys.insert(key.clone());
                let d = self.trackers.entry(key).or_default().update(ts, [*ns]);
                if let Reading::Value(d) = d {
                    // busy ns / elapsed ns
                    *per_engine.entry(engine.clone()).or_insert(0.0) += d.delta[0] as f64 / (d.secs * 1e9) * 100.0;
                }
            }
            for (engine, used, total) in &info.cycles {
                let key = (pid, client, engine.clone());
                live_cycle_keys.insert(key.clone());
                let d = self.cycle_trackers.entry(key).or_default().update(ts, [*used, *total]);
                if let Reading::Value(d) = d
                    && d.delta[1] > 0
                {
                    // cycles used / cycles elapsed on the GPU timestamp counter
                    *per_engine.entry(engine.clone()).or_insert(0.0) += d.delta[0] as f64 / d.delta[1] as f64 * 100.0;
                }
            }
        }
        self.trackers.retain(|k, _| live_keys.contains(k));
        self.cycle_trackers.retain(|k, _| live_cycle_keys.contains(k));
        let mut out = Vec::new();
        for ((pid, pdev), v) in vram {
            let pct = engine_pct.get(&(pid, pdev.clone())).filter(|m| !m.is_empty());
            let gpu_percent = match pct {
                Some(m) => Reading::finite(m.values().copied().fold(0.0, f64::max).min(100.0)),
                None => Reading::Unavailable(Missing::with_detail(
                    Unavailable::NotSampled,
                    "engine busy time or cycle counters need two samples, or the driver reports none",
                )),
            };
            out.push(FdUsage { pid, pdev, vram_bytes: v, gpu_percent });
        }
        out.sort_by(|a, b| (a.pid, &a.pdev).cmp(&(b.pid, &b.pdev)));
        out
    }

    /// Brings `known` up to date. `everyone`: look at every process, else only where something may have changed.
    fn find_clients(&mut self, fs: &mut ProcFs, everyone: bool) {
        self.scans = self.scans.wrapping_add(1);
        let old = std::mem::take(&mut self.known);
        let mut looked = HashMap::with_capacity(self.looked.len());
        for pid in fs.list_pids().unwrap_or_default().into_iter().take(MAX_PIDS) {
            let open_files = fs.open_files(pid);
            let turn = everyone || pid % TURNS == self.scans % TURNS;
            let unchanged = |l: &&Looked| l.open_files == open_files && (open_files.is_some() || l.denied);
            if let Some(l) = self.looked.get(&pid).filter(unchanged).filter(|_| !turn) {
                looked.insert(pid, *l);
                let first = old.partition_point(|f| f.pid < pid);
                let same = old[first..].iter().take_while(|f| f.pid == pid);
                self.known.extend(same.map(|f| DrmFile { client: None, ..*f }));
                continue;
            }
            let (fds, denied) = match fs.fds_below(pid, &self.devices) {
                Ok(fds) => (fds, false),
                Err(m) => (Vec::new(), m.kind == Unavailable::PermissionDenied),
            };
            looked.insert(pid, Looked { open_files, denied });
            self.known.extend(fds.into_iter().map(|fd| DrmFile { pid, fd, client: None }));
        }
        self.denied = looked.values().filter(|l| l.denied).count();
        self.looked = looked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;

    const AMD: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t12\ndrm-pdev:\t0000:08:00.0\ndrm-engine-gfx:\t1000000 ns\ndrm-engine-compute:\t0 ns\ndrm-memory-vram:\t2048 KiB\ndrm-memory-gtt:\t100 KiB\n";

    #[test]
    fn parses_amdgpu() {
        let i = parse_fdinfo(AMD).expect("drm");
        assert_eq!(i.driver.as_deref(), Some("amdgpu"));
        assert_eq!(i.client_id, Some(12));
        assert_eq!(i.vram_bytes, Some(2 * 1024 * 1024));
        assert_eq!(i.engines.len(), 2);
        assert_eq!(i.pdev.as_deref(), Some("0000:08:00.0"));
    }

    #[test]
    fn parses_xe_and_rejects_non_drm() {
        let i = parse_fdinfo("drm-driver: xe\ndrm-client-id: 3\ndrm-resident-vram0: 4 MiB\ndrm-total-vram0: 9 MiB\ndrm-cycles-rcs: 5\ndrm-engine-rcs: 7 ns\ndrm-engine-capacity-rcs: 1\n").expect("drm");
        assert_eq!(i.vram_bytes, Some(4 << 20));
        assert_eq!(i.engines, [("rcs".to_string(), 7)]);
        assert!(parse_fdinfo("pos: 0\nflags: 0\n").is_none());
        assert!(
            parse_fdinfo("drm-driver: x\ndrm-memory-vram: 99999999999999999999 KiB\n").expect("d").vram_bytes.is_none()
        );
    }

    #[test]
    fn unparsable_memory_is_never_zero() {
        // unknown unit
        let i = parse_fdinfo("drm-driver: x\ndrm-resident-vram0: 12 TiB\n").expect("drm");
        assert_eq!(i.vram_bytes, None);
        // a valid drm-memory-vram on the same client is not hidden by a bad resident line
        let i = parse_fdinfo("drm-driver: x\ndrm-resident-vram0: 12 TiB\ndrm-memory-vram: 8 KiB\n").expect("drm");
        assert_eq!(i.vram_bytes, Some(8192));
        // one bad region poisons the group instead of understating it
        let i = parse_fdinfo("drm-driver: x\ndrm-resident-vram0: 4 KiB\ndrm-resident-vram1: lots\n").expect("drm");
        assert_eq!(i.vram_bytes, None);
        let i = parse_fdinfo("drm-driver: x\ndrm-total-vram0: 99999999999999999999\n").expect("drm");
        assert_eq!(i.vram_bytes, None);
    }

    #[test]
    fn xe_cycles_give_a_percentage() {
        const XE: &str = "drm-driver:\txe\ndrm-client-id:\t5\ndrm-pdev:\t0000:03:00.0\ndrm-total-vram0:\t8192 KiB\ndrm-resident-vram0:\t4096 KiB\ndrm-cycles-rcs:\t1000\ndrm-total-cycles-rcs:\t10000\ndrm-cycles-ccs:\t0\ndrm-total-cycles-ccs:\t10000\n";
        let i = parse_fdinfo(XE).expect("xe");
        assert_eq!(i.cycles, [("ccs".into(), 0, 10000), ("rcs".into(), 1000, 10000)]);
        assert!(i.engines.is_empty());
        assert_eq!(i.vram_bytes, Some(4 << 20));
        let f = Fixture::empty();
        f.symlink("/proc/7/fd/3", "/dev/dri/renderD128");
        f.put("/proc/7/fdinfo/3", XE);
        let mut s = FdinfoScanner::default();
        let a = s.scan(&f.root(), true);
        assert_eq!(a[0].gpu_percent.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        std::thread::sleep(Duration::from_millis(5));
        f.put(
            "/proc/7/fdinfo/3",
            &XE.replace("drm-cycles-rcs:\t1000\n", "drm-cycles-rcs:\t3000\n")
                .replace("drm-total-cycles-rcs:\t10000", "drm-total-cycles-rcs:\t18000"),
        );
        let b = s.scan(&f.root(), false);
        let p = b[0].gpu_percent.value().copied().expect("pct");
        assert!((p - 25.0).abs() < 1e-9, "{p}");
    }

    #[test]
    fn scans_fixture_and_computes_engine_percent() {
        let _clock = crate::util::test_clock::install(100);
        let f = Fixture::empty();
        f.symlink("/proc/100/fd/7", "/dev/dri/renderD128");
        f.symlink("/proc/100/fd/8", "/dev/null");
        f.put("/proc/100/fdinfo/7", AMD);
        let mut s = FdinfoScanner::default();
        let a = s.scan(&f.root(), true);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].vram_bytes, Some(2 << 20));
        assert_eq!(a[0].gpu_percent.missing_reason().map(|m| m.kind), Some(Unavailable::NotSampled));
        f.put("/proc/100/fdinfo/7", &AMD.replace("1000000 ns", "51000000 ns"));
        let b = s.scan(&f.root(), false);
        let p = b[0].gpu_percent.value().copied().expect("pct");
        // 50 ms of engine time between two reads of the file 100 ms apart on the scripted clock
        assert!((p - 50.0).abs() < 1e-6, "{p}");
        // process exits
        std::fs::remove_file(f.root().path("/proc/100/fdinfo/7")).expect("rm");
        assert!(s.scan(&f.root(), false).is_empty());
    }

    #[test]
    fn a_client_behind_several_descriptors_is_counted_once_and_survives_the_first() {
        let f = Fixture::empty();
        for fd in [7, 9] {
            f.symlink(&format!("/proc/100/fd/{fd}"), "/dev/dri/renderD128");
            f.put(&format!("/proc/100/fdinfo/{fd}"), AMD);
        }
        let mut s = FdinfoScanner::default();
        assert_eq!(s.scan(&f.root(), true)[0].vram_bytes, Some(2 << 20));
        assert_eq!(s.known.len(), 2);
        // the first descriptor is closed: the second one stands in at once
        f.remove("/proc/100/fdinfo/7");
        assert_eq!(s.scan(&f.root(), false)[0].vram_bytes, Some(2 << 20));
    }

    #[test]
    fn scans_pause_only_while_every_driver_is_silent() {
        let f = Fixture::empty();
        f.symlink("/proc/5/fd/3", "/dev/dri/card1");
        f.put("/proc/5/fdinfo/3", "pos:\t0\nflags:\t02100002\nmnt_id:\t34\n");
        let mut s = FdinfoScanner::default();
        s.expect_silence(true);
        assert_eq!(s.scan_interval(), SCAN_INTERVAL, "nothing is known yet");
        assert!(s.scan(&f.root(), false).is_empty());
        assert_eq!(s.scan_interval(), SILENT_SCAN_INTERVAL);
        s.expect_silence(false);
        assert_eq!(s.scan_interval(), SCAN_INTERVAL, "another GPU may have clients");
        s.expect_silence(true);
        s.devices_changed();
        assert_eq!(s.scan_interval(), SCAN_INTERVAL, "a new driver may write statistics");
        // the driver learned to write statistics: noticed by the next scan
        assert!(s.scan(&f.root(), true).is_empty());
        assert_eq!(s.scan_interval(), SILENT_SCAN_INTERVAL);
        f.put("/proc/5/fdinfo/3", AMD);
        assert_eq!(s.scan(&f.root(), true).len(), 1);
        assert_eq!(s.scan_interval(), SCAN_INTERVAL);
    }

    #[test]
    fn a_process_that_becomes_readable_gets_its_turn() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::empty();
        f.symlink("/proc/100/fd/7", "/dev/dri/renderD128");
        f.put("/proc/100/fdinfo/7", AMD);
        let dir = f.root().path("/proc/100/fd");
        let allow = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).expect("chmod");
        allow(0o000);
        if std::fs::read_dir(&dir).is_ok() {
            return; // running as root: nothing is refused
        }
        let (mut s, mut fs) = (FdinfoScanner::default(), ProcFs::new(&f.root()));
        s.find_clients(&mut fs, true);
        assert_eq!((s.known.len(), s.denied), (0, 1));
        allow(0o755);
        let found = (1..=TURNS).find(|_| {
            s.find_clients(&mut fs, false);
            !s.known.is_empty()
        });
        assert!(found.is_some(), "within {TURNS} scans");
        assert_eq!(s.denied, 0);
    }

    #[test]
    fn real_processes_that_open_the_gpu_are_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().canonicalize().expect("path");
        for name in ["a", "b", "other"] {
            std::fs::write(path.join(name), "").expect("write");
        }
        std::fs::create_dir(path.join("dri")).expect("mkdir");
        std::fs::write(path.join("dri/card1"), "").expect("write");
        let mut fs = ProcFs::new(&SysRoot::real());
        let mut s = FdinfoScanner { devices: format!("{}/dri/", path.display()), ..FdinfoScanner::default() };
        let fds =
            |s: &FdinfoScanner, pid| -> Vec<u32> { s.known.iter().filter(|f| f.pid == pid).map(|f| f.fd).collect() };
        // scans in which it is not the turn of `pid`
        let not_its_turn = |s: &mut FdinfoScanner, pid: u32| s.scans = pid.wrapping_add(1);
        let mut old = crate::testutil::Child::sleeping();
        old.run(&format!("exec 3<{}/other", path.display()));
        s.find_clients(&mut fs, true);
        assert!(fds(&s, old.pid()).is_empty());
        // a new process
        let mut new = crate::testutil::Child::sleeping();
        new.run(&format!("exec 5<{}/dri/card1", path.display()));
        not_its_turn(&mut s, new.pid());
        s.find_clients(&mut fs, false);
        assert_eq!(fds(&s, new.pid()), [5]);
        // a process known before that opens it (the kernel tells the number of open files, or every one is looked at)
        old.run(&format!("exec 4<{}/dri/card1", path.display()));
        not_its_turn(&mut s, old.pid());
        s.find_clients(&mut fs, false);
        assert_eq!(fds(&s, old.pid()), [4]);
        assert_eq!(fds(&s, new.pid()), [5], "an unchanged process keeps its entry");
        // one file closed for one opened: seen when its turn comes
        new.run(&format!("exec 5<&- 6<{}/dri/card1 5<{}/other 6<&-", path.display(), path.display()));
        old.run(&format!("exec 3<&- 6<{}/dri/card1", path.display()));
        for _ in 0..TURNS {
            s.find_clients(&mut fs, false);
        }
        assert_eq!((fds(&s, new.pid()), fds(&s, old.pid())), (Vec::new(), vec![4, 6]));
        // and a process that ends takes its entries with it
        old.end();
        s.find_clients(&mut fs, false);
        assert!(fds(&s, old.pid()).is_empty());
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn fdinfo_never_panics(text in "\\PC{0,600}") {
            let _ = parse_fdinfo(&text);
            let _ = parse_fdinfo(&format!("drm-driver: x\n{text}"));
        }
    }
}
