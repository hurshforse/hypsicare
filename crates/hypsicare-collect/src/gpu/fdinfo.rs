//! DRM `fdinfo` per-process GPU accounting (amdgpu, i915, xe, nouveau and others that implement
//! `drm-usage-stats`).
//!
//! Finding which processes hold a DRM file descriptor means listing every `/proc/<pid>/fd`, which costs tens of
//! thousands of `readlink`s on a busy desktop. The scanner therefore does a *full scan* at most every
//! [`FULL_SCAN_INTERVAL`] and, in between, only re-reads the `fdinfo` files it already knows. Processes of
//! other users are invisible without privileges; their number is reported in [`FdinfoScanner::denied`].

use crate::delta::DeltaTracker;
use hypsicare_core::{Missing, Reading, SysRoot, Timestamp, Unavailable};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Minimum time between two full `/proc/*/fd` scans.
pub(crate) const FULL_SCAN_INTERVAL: Duration = Duration::from_secs(10);
const MAX_PIDS: usize = 8192;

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

type FdKey = (u32, u32); // (pid, fd)

/// Incremental scanner. Owns the per-client engine-time trackers.
#[derive(Debug, Default)]
pub(crate) struct FdinfoScanner {
    known: Vec<FdKey>,
    last_full: Option<Instant>,
    trackers: HashMap<(u32, u64, String), DeltaTracker<1>>,
    cycle_trackers: HashMap<(u32, u64, String), DeltaTracker<2>>,
    /// Processes whose fd directory could not be listed in the last full scan.
    pub(crate) denied: usize,
}

impl FdinfoScanner {
    /// Reads the current usage of every known DRM client. `force_full` triggers a full scan regardless of age.
    ///
    /// Every counter is stamped immediately before its own `fdinfo` file is read, so neither the (slow) full
    /// `/proc/*/fd` scan nor the other files widen or shrink the interval a rate is divided by.
    pub(crate) fn scan(&mut self, root: &SysRoot, force_full: bool) -> Vec<FdUsage> {
        if force_full || self.last_full.is_none_or(|t| t.elapsed() >= FULL_SCAN_INTERVAL) {
            self.full_scan(root);
            self.last_full = Some(Instant::now());
        }
        let mut per_client: Vec<(FdKey, FdInfo, Timestamp)> = Vec::new();
        let mut gone: Vec<FdKey> = Vec::new();
        for &(pid, fd) in &self.known {
            let read_ts = crate::util::now();
            match root.read_to_string(format!("/proc/{pid}/fdinfo/{fd}")) {
                Reading::Value(t) => match parse_fdinfo(&t) {
                    Some(i) => per_client.push(((pid, fd), i, read_ts)),
                    None => gone.push((pid, fd)),
                },
                Reading::Unavailable(_) => gone.push((pid, fd)),
            }
        }
        self.known.retain(|k| !gone.contains(k));
        // one client may be reachable through several (dup'd) fds: keep the first per (pid, client id)
        let mut seen: HashSet<(u32, u64)> = HashSet::new();
        let mut engine_pct: HashMap<(u32, Option<String>), HashMap<String, f64>> = HashMap::new();
        let mut vram: HashMap<(u32, Option<String>), Option<u64>> = HashMap::new();
        let mut live_keys: HashSet<(u32, u64, String)> = HashSet::new();
        let mut live_cycle_keys: HashSet<(u32, u64, String)> = HashSet::new();
        for ((pid, fd), info, ts) in per_client {
            let client = info.client_id.unwrap_or(u64::from(fd) | (1 << 63));
            if !seen.insert((pid, client)) {
                continue;
            }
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

    fn full_scan(&mut self, root: &SysRoot) {
        self.known.clear();
        self.denied = 0;
        let Some(pids) = root.list_dir("/proc").into_value() else { return };
        for p in pids.iter().filter_map(|n| n.parse::<u32>().ok()).take(MAX_PIDS) {
            match root.list_dir(format!("/proc/{p}/fd")) {
                Reading::Value(fds) => {
                    for fd in fds {
                        let Ok(n) = fd.parse::<u32>() else { continue };
                        if let Some(target) = root.read_link(format!("/proc/{p}/fd/{fd}")).into_value()
                            && target.starts_with("/dev/dri/")
                        {
                            self.known.push((p, n));
                        }
                    }
                }
                Reading::Unavailable(m) if m.kind == Unavailable::PermissionDenied => self.denied += 1,
                Reading::Unavailable(_) => {}
            }
        }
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
