//! Where the Processes view gets its data: the [`ProcessProvider`] trait, the real implementation over
//! `hypsicare-collect` and a deterministic synthetic one for `--demo` and the tests.

use crate::services::source::{ProcessTable, process_table};
use hypsicare_collect::gpu::ProcessGpuUsage;
use hypsicare_collect::process::{CgroupInfo, CgroupKind, ProcessInfo, ProcessSnapshot};
use hypsicare_collect::{Collector, GpuCollector, ProcessCollector};
use hypsicare_core::{CancelToken, Missing, Reading, SysRoot, Timestamp};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// One refresh of the process table with the facts the table needs to word its empty columns honestly.
#[derive(Debug, Clone)]
pub(crate) struct ProcessFeed {
    /// The processes.
    pub(crate) snapshot: Arc<ProcessSnapshot>,
    /// Whether per-process GPU figures can exist on this machine at all. `Value(())` means a GPU data source
    /// is running (a process absent from its list simply uses no GPU); an `Unavailable` says why the GPU
    /// columns cannot be filled.
    pub(crate) gpu: Reading<()>,
    /// Why per-process network bandwidth is not shown (it needs eBPF or root).
    pub(crate) network: Missing,
    /// `"live"` or `"demo"`.
    pub(crate) origin: &'static str,
}

/// The text of the Network column's state: per-process bandwidth is not collected.
const NETWORK_REASON: &str = "per-process bandwidth needs eBPF or root and is not collected by Hypsicare 0.1";

/// A source of process snapshots. [`ProcessProvider::snapshot`] may block (it reads `/proc`); the view only
/// calls it from a job.
pub(crate) trait ProcessProvider: Send + Sync {
    /// Reads the process table once.
    ///
    /// # Errors
    /// A [`Missing`] describing why no table could be produced.
    fn snapshot(&self, cancel: &CancelToken) -> Result<ProcessFeed, Missing>;
}

// ---- the real thing ---------------------------------------------------------------------------------------

struct LiveParts {
    procs: ProcessCollector,
    gpu: Option<GpuCollector>,
}

/// Where a provider finds the table of the running sampler.
type FindTable = Box<dyn Fn() -> Option<Arc<ProcessTable>> + Send + Sync>;

/// Shows the process table that the sampler reads anyway. Only when there is none, or the sampler is slower than the
/// view, does it read `/proc` with a [`ProcessCollector`] of its own. Either way the CPU and I/O rates are those over
/// the time since the last snapshot; the first one has the rates of the sampler, or shows them as `waiting`.
pub(crate) struct LiveProcessProvider {
    state: Mutex<LiveState>,
    root: SysRoot,
    with_gpu: bool,
    table: FindTable,
}

#[derive(Default)]
struct LiveState {
    /// Kept while the sampler's table cannot be used.
    own: Option<LiveParts>,
    last: Option<Last>,
}

/// The last snapshot, as it was read and as it was handed out.
struct Last {
    read: Arc<ProcessSnapshot>,
    shown: Arc<ProcessSnapshot>,
}

impl LiveState {
    /// `read` with the rates since the last call.
    fn show(&mut self, read: Arc<ProcessSnapshot>) -> Arc<ProcessSnapshot> {
        let shown = match &self.last {
            Some(last) if Arc::ptr_eq(&last.read, &read) => Arc::clone(&last.shown),
            Some(last) => Arc::new(read.rates_since(&last.read)),
            None => Arc::clone(&read),
        };
        self.last = Some(Last { read, shown: Arc::clone(&shown) });
        shown
    }
}

impl std::fmt::Debug for LiveProcessProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveProcessProvider").field("with_gpu", &self.with_gpu).finish_non_exhaustive()
    }
}

impl LiveProcessProvider {
    /// The real machine, including per-process GPU usage.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self { table: Box::new(process_table), ..Self::with_root(SysRoot::real(), true) }
    }

    /// A provider that reads another root (a fixture tree) by itself and, optionally, without any GPU source. Used by
    /// tests.
    #[must_use]
    pub(crate) fn with_root(root: SysRoot, with_gpu: bool) -> Self {
        Self { state: Mutex::default(), root, with_gpu, table: Box::new(|| None) }
    }

    /// Reads the table with the collectors in `own`, and whether there is a GPU.
    fn read(&self, own: &mut Option<LiveParts>) -> (ProcessSnapshot, Reading<()>) {
        let parts = own.get_or_insert_with(|| {
            let mut procs = ProcessCollector::new(&self.root);
            let gpu = self.with_gpu.then(|| GpuCollector::new(&self.root));
            if let Some(g) = &gpu {
                procs.set_gpu_source(g.usage_share());
            }
            LiveParts { procs, gpu }
        });
        let gpu = match &mut parts.gpu {
            Some(g) => {
                // Refreshes the per-process usage that the process snapshot joins.
                let _ = g.sample();
                gpu_state(!g.gpus().is_empty())
            }
            None => Reading::Unavailable(Missing::unsupported("no GPU data source is attached to this view")),
        };
        (parts.procs.snapshot(), gpu)
    }
}

fn gpu_state(has_gpu: bool) -> Reading<()> {
    if has_gpu { Reading::Value(()) } else { Reading::Unavailable(Missing::not_present("GPU")) }
}

impl Default for LiveProcessProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessProvider for LiveProcessProvider {
    fn snapshot(&self, cancel: &CancelToken) -> Result<ProcessFeed, Missing> {
        cancel.check().map_err(|_| Missing::error("cancelled"))?;
        let mut state = self.state.lock();
        let every = Duration::from_secs_f64(super::REFRESH_SECS);
        let shared = (self.table)().and_then(|t| Some((t.latest(every)?, gpu_state(t.has_gpu()))));
        let (read, gpu) = match shared {
            Some(s) => {
                state.own = None;
                s
            }
            None => {
                let (read, gpu) = self.read(&mut state.own);
                (Arc::new(read), gpu)
            }
        };
        Ok(ProcessFeed {
            snapshot: state.show(read),
            gpu,
            network: Missing::unsupported(NETWORK_REASON),
            origin: "live",
        })
    }
}

// ---- the synthetic one ------------------------------------------------------------------------------------

/// Synthetic processes for `--demo` and the tests. Everything is invented and named `demo-*`. The table
/// exercises every data state: a process whose rates are not sampled yet, other users' processes whose I/O
/// needs permission, a user with no passwd entry, a hidden command line, a process without cgroup
/// information, a read failure, a GPU in runtime suspend, and a hostile name.
#[derive(Debug)]
pub(crate) struct DemoProcessProvider {
    extra: usize,
    tick: AtomicU64,
    gpu: Reading<()>,
    fail_with: Option<(u64, Missing)>,
    vanish: Option<(u64, u32)>,
}

impl Default for DemoProcessProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DemoProcessProvider {
    /// The standard demo table (about 120 processes).
    #[must_use]
    pub(crate) fn new() -> Self {
        Self { extra: 0, tick: AtomicU64::new(0), gpu: Reading::Value(()), fail_with: None, vanish: None }
    }

    /// Adds `n` filler processes (`demo-worker-N`), for the virtualisation tests.
    #[must_use]
    pub(crate) fn with_extra(mut self, n: usize) -> Self {
        self.extra = n;
        self
    }

    /// A machine without a GPU data source.
    #[must_use]
    pub(crate) fn without_gpu(mut self, why: Missing) -> Self {
        self.gpu = Reading::Unavailable(why);
        self
    }

    /// A provider whose every snapshot fails with `why`.
    #[must_use]
    pub(crate) fn failing(why: Missing) -> Self {
        Self { fail_with: Some((0, why)), ..Self::new() }
    }

    /// A provider that works for `n` reads and fails with `why` from then on.
    #[must_use]
    pub(crate) fn failing_after(n: u64, why: Missing) -> Self {
        Self { fail_with: Some((n, why)), ..Self::new() }
    }

    /// A provider whose table loses process `pid` from the `after`-th read on (the process exited).
    #[must_use]
    pub(crate) fn vanishing(pid: u32, after: u64) -> Self {
        Self { vanish: Some((after, pid)), ..Self::new() }
    }

    /// An empty process table (a read that returned nothing).
    #[must_use]
    pub(crate) fn empty() -> EmptyProvider {
        EmptyProvider
    }
}

/// A provider that returns a snapshot with no processes.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct EmptyProvider;

impl ProcessProvider for EmptyProvider {
    fn snapshot(&self, _cancel: &CancelToken) -> Result<ProcessFeed, Missing> {
        Ok(ProcessFeed {
            snapshot: Arc::new(ProcessSnapshot::new(Timestamp::new(DEMO_NOW_MS, 0), Vec::new(), 0)),
            gpu: Reading::Value(()),
            network: Missing::unsupported(NETWORK_REASON),
            origin: "demo",
        })
    }
}

/// The wall time of every demo snapshot (the tests' fixed "now").
pub(crate) const DEMO_NOW_MS: i64 = 1_797_735_600_000;

/// Cheap deterministic noise in `0.0..1.0`.
fn wobble(pid: u32, tick: u64) -> f64 {
    let mut x = u64::from(pid).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ tick.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    x ^= x >> 29;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 32;
    (x % 10_000) as f64 / 10_000.0
}

struct Spec {
    pid: u32,
    ppid: u32,
    name: &'static str,
    cmd: &'static [&'static str],
    user: &'static str,
    uid: u32,
    cpu: f64,
    rss_mib: u64,
    threads: u64,
    io_kib: f64,
    cg: &'static str,
}

#[allow(clippy::too_many_arguments)]
const fn spec(
    pid: u32,
    ppid: u32,
    name: &'static str,
    cmd: &'static [&'static str],
    user: &'static str,
    uid: u32,
    cpu: f64,
    rss_mib: u64,
    cg: &'static str,
) -> Spec {
    Spec { pid, ppid, name, cmd, user, uid, cpu, rss_mib, threads: 1, io_kib: 0.0, cg }
}

fn cgroup(path: &str) -> Reading<CgroupInfo> {
    let comp: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let unit = comp.iter().rev().find(|c| c.ends_with(".service") || c.ends_with(".scope")).map(|c| (*c).to_string());
    let slice = comp.iter().rev().find(|c| c.ends_with(".slice")).map(|c| (*c).to_string());
    let kind = match &unit {
        Some(u) if u.ends_with(".service") => CgroupKind::Service,
        Some(_) => CgroupKind::Scope,
        None if slice.is_some() => CgroupKind::Slice,
        None => CgroupKind::Root,
    };
    let user_manager_uid = path.contains("user@1000.service").then_some(1000);
    Reading::Value(CgroupInfo { path: path.to_string(), unit, kind, slice, user_manager_uid })
}

fn build(s: &Spec, tick: u64, new_proc: bool) -> ProcessInfo {
    let w = wobble(s.pid, tick);
    let cpu = (s.cpu * (0.75 + 0.5 * w) * 10.0).round() / 10.0;
    let io_denied = s.uid != 1000;
    ProcessInfo {
        pid: s.pid,
        ppid: s.ppid,
        name: s.name.chars().take(15).collect(),
        state: if cpu > 8.0 { 'R' } else { 'S' },
        start_ticks: 100 + u64::from(s.pid) * 37,
        uid: Reading::Value(s.uid),
        user: if s.uid == 4242 {
            Reading::Unavailable(Missing::not_present("uid 4242 has no entry in /etc/passwd"))
        } else {
            Reading::Value(s.user.to_string())
        },
        cmdline: Reading::Value(s.cmd.iter().map(|a| (*a).to_string()).collect()),
        num_threads: s.threads,
        vsize_bytes: s.rss_mib * 3 * 1024 * 1024,
        rss_bytes: s.rss_mib * 1024 * 1024 + (w * 2_000_000.0) as u64,
        cpu_seconds: f64::from(s.pid) * 1.7 + cpu,
        cpu_percent: if new_proc { Reading::not_sampled() } else { Reading::Value(cpu) },
        io_read_bps: if io_denied {
            Reading::Unavailable(Missing::permission_denied(format!("/proc/{}/io", s.pid)))
        } else {
            Reading::Value(s.io_kib * 1024.0 * (0.5 + w))
        },
        io_write_bps: if io_denied {
            Reading::Unavailable(Missing::permission_denied(format!("/proc/{}/io", s.pid)))
        } else {
            Reading::Value(s.io_kib * 256.0 * (0.5 + w))
        },
        cgroup: cgroup(s.cg),
        gpu: Vec::new(),
    }
}

fn kthread(pid: u32, name: &str, cpu: f64, tick: u64) -> ProcessInfo {
    let w = wobble(pid, tick);
    ProcessInfo {
        pid,
        ppid: 2,
        name: name.chars().take(15).collect(),
        state: 'I',
        start_ticks: 10 + u64::from(pid),
        uid: Reading::Value(0),
        user: Reading::Value("root".into()),
        cmdline: Reading::Value(Vec::new()),
        num_threads: 1,
        vsize_bytes: 0,
        rss_bytes: 0,
        cpu_seconds: f64::from(pid) * 0.05,
        cpu_percent: Reading::Value((cpu * (0.5 + w) * 10.0).round() / 10.0),
        io_read_bps: Reading::Unavailable(Missing::permission_denied(format!("/proc/{pid}/io"))),
        io_write_bps: Reading::Unavailable(Missing::permission_denied(format!("/proc/{pid}/io"))),
        cgroup: Reading::Value(CgroupInfo {
            path: "/".into(),
            unit: None,
            kind: CgroupKind::Root,
            slice: None,
            user_manager_uid: None,
        }),
        gpu: Vec::new(),
    }
}

const NAMED: &[Spec] = &[
    spec(1, 0, "demo-init", &["/usr/lib/demo/demo-init", "--system"], "root", 0, 0.1, 14, "/init.scope"),
    spec(2, 0, "demo-kthreadd", &[], "root", 0, 0.0, 0, "/"),
    spec(
        311,
        1,
        "demo-journald",
        &["/usr/lib/demo/demo-journald"],
        "root",
        0,
        0.4,
        46,
        "/system.slice/demo-journald.service",
    ),
    spec(402, 1, "demo-udevd", &["/usr/lib/demo/demo-udevd"], "root", 0, 0.1, 12, "/system.slice/demo-udevd.service"),
    spec(
        560,
        1,
        "demo-netmgr",
        &["/usr/sbin/demo-netmgr", "--no-daemon"],
        "root",
        0,
        0.3,
        31,
        "/system.slice/demo-netmgr.service",
    ),
    spec(
        640,
        1,
        "demo-sshd",
        &["/usr/sbin/demo-sshd", "-D", "-o", "ListenAddress=127.0.0.1"],
        "root",
        0,
        0.0,
        9,
        "/system.slice/demo-sshd.service",
    ),
    spec(
        990,
        1,
        "demo-database",
        &["/usr/bin/demo-database", "--datadir=/var/lib/demo-db", "--max-connections=64"],
        "demodb",
        974,
        6.1,
        1180,
        "/system.slice/demo-database.service",
    ),
    spec(
        1010,
        990,
        "demo-db-writer",
        &["/usr/bin/demo-db-writer", "--writer"],
        "demodb",
        974,
        1.2,
        220,
        "/system.slice/demo-database.service",
    ),
    spec(
        2211,
        1,
        "demo-indexer",
        &["/usr/bin/demo-indexer", "--watch", "/home/demo/projects"],
        "demo",
        1000,
        3.3,
        610,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-indexer.service",
    ),
    spec(
        1200,
        1,
        "demo-sessiond",
        &["/usr/lib/demo/demo-sessiond"],
        "root",
        0,
        0.1,
        18,
        "/system.slice/demo-sessiond.service",
    ),
    spec(
        1330,
        1,
        "demo-usermgr",
        &["/usr/lib/demo/demo-usermgr", "--user"],
        "demo",
        1000,
        0.1,
        22,
        "/user.slice/user-1000.slice/user@1000.service/init.scope",
    ),
    spec(
        1500,
        1330,
        "demo-shell",
        &["/usr/bin/demo-shell", "-l"],
        "demo",
        1000,
        0.4,
        7,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-terminal.scope",
    ),
    spec(
        3100,
        1330,
        "demo-browser",
        &["/opt/demo-browser/demo-browser", "--profile=default"],
        "demo",
        1000,
        18.5,
        940,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-browser.scope",
    ),
    spec(
        4242,
        1500,
        "demo-compiler",
        &["/usr/bin/demo-compiler", "-j16", "--release", "--target-dir", "/home/demo/projects/build"],
        "demo",
        1000,
        62.0,
        2150,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-terminal.scope",
    ),
    spec(
        5150,
        1330,
        "demo-render-worker",
        &["/usr/bin/demo-render-worker", "--scene=forest.demo", "--samples=512"],
        "demo",
        1000,
        14.2,
        1720,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-render.scope",
    ),
    spec(
        5330,
        1330,
        "demo-game",
        &["/opt/demo-game/demo-game", "--fullscreen"],
        "demo",
        1000,
        24.0,
        3400,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-game.scope",
    ),
    spec(
        5810,
        1,
        "demo-container",
        &["/usr/bin/demo-container", "run", "demo-image"],
        "demo",
        1000,
        1.0,
        140,
        "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-container.service",
    ),
];

impl ProcessProvider for DemoProcessProvider {
    fn snapshot(&self, cancel: &CancelToken) -> Result<ProcessFeed, Missing> {
        cancel.check().map_err(|_| Missing::error("cancelled"))?;
        let tick = self.tick.fetch_add(1, Ordering::Relaxed);
        if let Some((after, m)) = &self.fail_with
            && tick >= *after
        {
            return Err(m.clone());
        }
        let mut procs: Vec<ProcessInfo> = NAMED.iter().map(|s| build(s, tick, false)).collect();
        for p in &mut procs {
            // The two services that are on a GPU or deliberately odd.
            match p.pid {
                5330 => {
                    p.gpu.push(ProcessGpuUsage {
                        pid: 5330,
                        gpu_index: 0,
                        vram_bytes: Reading::Value(3_100_000_000),
                        gpu_percent: Reading::Value(71.0 * (0.8 + 0.4 * wobble(5330, tick))),
                        source: "fdinfo".into(),
                    });
                }
                5150 => {
                    p.gpu.push(ProcessGpuUsage {
                        pid: 5150,
                        gpu_index: 0,
                        vram_bytes: Reading::Value(1_450_000_000),
                        gpu_percent: Reading::Unavailable(Missing::unsupported(
                            "the NVIDIA management library reports memory, not engine use, per process",
                        )),
                        source: "nvml".into(),
                    });
                }
                3100 => {
                    p.gpu.push(ProcessGpuUsage {
                        pid: 3100,
                        gpu_index: 1,
                        vram_bytes: Reading::Unavailable(Missing::asleep("GPU 1 is in runtime suspend")),
                        gpu_percent: Reading::Unavailable(Missing::asleep("GPU 1 is in runtime suspend")),
                        source: "fdinfo".into(),
                    });
                }
                _ => {}
            }
        }
        // Kernel threads.
        for (i, (name, cpu)) in
            [("demo-kworker/0:1", 0.4), ("demo-ksoftirqd/0", 0.2), ("demo-rcu_sched", 0.1), ("demo-kswapd0", 0.6)]
                .iter()
                .enumerate()
        {
            procs.push(kthread(3 + i as u32, name, *cpu, tick));
        }
        // Browser tabs and render threads: a deeper tree.
        for i in 0..6u32 {
            let pid = 3200 + i;
            let mut p = build(
                &spec(
                    pid,
                    3100,
                    "demo-browser-tab",
                    &["/opt/demo-browser/demo-browser-tab", "--type=renderer", "--tab=7"],
                    "demo",
                    1000,
                    2.0 + f64::from(i),
                    180 + u64::from(i) * 35,
                    "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-browser.scope",
                ),
                tick,
                false,
            );
            p.num_threads = 14;
            procs.push(p);
        }
        for i in 0..8u32 {
            let pid = 4300 + i;
            let mut p = build(
                &spec(
                    pid,
                    4242,
                    "demo-cc1",
                    &["/usr/lib/demo/demo-cc1", "-quiet", "src/unit_0.c"],
                    "demo",
                    1000,
                    7.5,
                    220,
                    "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-terminal.scope",
                ),
                tick,
                false,
            );
            p.io_read_bps = Reading::Value(f64::from(i) * 80_000.0 * (0.5 + wobble(pid, tick)));
            p.io_write_bps = Reading::Value(f64::from(i) * 30_000.0 * (0.5 + wobble(pid, tick)));
            procs.push(p);
        }
        // Odd cases that exercise the states.
        let mut fresh = build(
            &spec(
                6001,
                1500,
                "demo-fresh",
                &["/usr/bin/demo-fresh", "--just-started"],
                "demo",
                1000,
                0.0,
                5,
                "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-terminal.scope",
            ),
            tick,
            true,
        );
        fresh.io_read_bps = Reading::not_sampled();
        fresh.io_write_bps = Reading::not_sampled();
        procs.push(fresh);
        let mut orphan = build(
            &spec(
                6002,
                1,
                "demo-orphan-uid",
                &["/usr/bin/demo-orphan"],
                "?",
                4242,
                0.2,
                11,
                "/system.slice/demo-orphan.service",
            ),
            tick,
            false,
        );
        orphan.cmdline = Reading::Unavailable(Missing::permission_denied("/proc/6002/cmdline"));
        procs.push(orphan);
        let mut nocg =
            build(&spec(6003, 1, "demo-legacy", &["/usr/bin/demo-legacy"], "root", 0, 0.1, 6, ""), tick, false);
        nocg.cgroup = Reading::Unavailable(Missing::unsupported("no unified or systemd cgroup hierarchy"));
        procs.push(nocg);
        let mut broken = build(
            &spec(
                6004,
                1,
                "demo-flaky",
                &["/usr/bin/demo-flaky"],
                "demo",
                1000,
                0.3,
                8,
                "/system.slice/demo-flaky.service",
            ),
            tick,
            false,
        );
        broken.io_read_bps = Reading::Unavailable(Missing::error("/proc/6004/io: Input/output error"));
        broken.io_write_bps = Reading::Unavailable(Missing::error("/proc/6004/io: Input/output error"));
        procs.push(broken);
        let mut zombie = build(
            &spec(
                6005,
                1500,
                "demo-defunct",
                &[],
                "demo",
                1000,
                0.0,
                0,
                "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-terminal.scope",
            ),
            tick,
            false,
        );
        zombie.state = 'Z';
        zombie.cmdline = Reading::Value(Vec::new());
        procs.push(zombie);
        // Untrusted text: a right-to-left override and a control character in the name and arguments.
        let mut hostile = build(
            &spec(
                6006,
                1500,
                "evil\u{202e}gpj.exe",
                &["/tmp/evil\u{202e}gpj.exe", "--arg=\u{1b}[31mred\u{7}"],
                "demo",
                1000,
                0.5,
                3,
                "/user.slice/user-1000.slice/user@1000.service/app.slice/demo-terminal.scope",
            ),
            tick,
            false,
        );
        hostile.name = "evil\u{202e}gpj.exe".to_string();
        procs.push(hostile);
        // Filler.
        for i in 0..self.extra {
            let pid = 10_000 + u32::try_from(i).unwrap_or(0);
            let w = wobble(pid, tick);
            let mut p = build(
                &spec(
                    pid,
                    990,
                    "demo-worker",
                    &["/usr/bin/demo-db-worker", "--worker"],
                    "demodb",
                    974,
                    0.0,
                    10 + (i as u64 % 50),
                    "/system.slice/demo-database.service",
                ),
                tick,
                false,
            );
            p.cpu_percent = Reading::Value((w * 3.0 * 10.0).round() / 10.0);
            p.name = format!("demo-worker-{i}");
            procs.push(p);
        }
        if let Some((after, pid)) = self.vanish
            && tick >= after
        {
            procs.retain(|p| p.pid != pid);
        }
        Ok(ProcessFeed {
            snapshot: Arc::new(ProcessSnapshot::new(Timestamp::new(DEMO_NOW_MS, 0), procs, 0)),
            gpu: self.gpu.clone(),
            network: Missing::unsupported(NETWORK_REASON),
            origin: "demo",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_collect::process::SnapshotShare;

    #[test]
    fn the_demo_table_is_a_proper_tree_and_exercises_every_state() {
        let feed = DemoProcessProvider::new().snapshot(&CancelToken::new()).expect("feed");
        let s = &feed.snapshot;
        assert!(s.processes.len() > 40);
        for p in &s.processes {
            if p.ppid != 0 {
                assert!(s.get(p.ppid).is_some(), "{} has no parent {}", p.pid, p.ppid);
            }
        }
        assert_eq!(s.tree().len(), s.processes.len(), "every process appears once in the tree");
        assert!(s.processes.iter().any(|p| p.cpu_percent.missing_reason().is_some()));
        assert!(s.processes.iter().any(|p| {
            p.io_read_bps.missing_reason().is_some_and(|m| m.kind == hypsicare_core::Unavailable::PermissionDenied)
        }));
        assert!(
            s.processes
                .iter()
                .any(|p| p.io_read_bps.missing_reason().is_some_and(|m| m.kind == hypsicare_core::Unavailable::Error))
        );
        assert!(s.processes.iter().any(|p| p.user.missing_reason().is_some()));
        assert!(s.processes.iter().any(|p| p.cgroup.missing_reason().is_some()));
        assert!(s.processes.iter().any(|p| !p.gpu.is_empty()));
    }

    #[test]
    fn successive_snapshots_differ_but_are_reproducible() {
        let a = DemoProcessProvider::new();
        let b = DemoProcessProvider::new();
        let c = CancelToken::new();
        let a0 = a.snapshot(&c).expect("a0");
        let b0 = b.snapshot(&c).expect("b0");
        let a1 = a.snapshot(&c).expect("a1");
        assert_eq!(a0.snapshot.processes, b0.snapshot.processes);
        assert_ne!(a0.snapshot.processes, a1.snapshot.processes);
    }

    #[test]
    fn the_live_provider_reads_the_real_proc_and_finds_this_process() {
        // Read-only: /proc is read, nothing else; no GPU source is started.
        let p = LiveProcessProvider::with_root(SysRoot::real(), false);
        let c = CancelToken::new();
        let first = p.snapshot(&c).expect("first");
        let second = p.snapshot(&c).expect("second");
        let me = std::process::id();
        assert!(first.snapshot.get(me).is_some(), "own pid {me} is in the table");
        assert!(
            first.snapshot.get(me).is_some_and(|p| p.cpu_percent.missing_reason().is_some()),
            "first snapshot has no rates"
        );
        assert!(second.snapshot.get(me).is_some_and(|p| p.cpu_percent.is_value()), "second snapshot has rates");
        assert!(first.gpu.is_unavailable());
    }

    /// A table as the sampler would have read it `age` ago.
    fn sampled(collector: &mut ProcessCollector, age: Duration) -> Arc<ProcessSnapshot> {
        let mut s = collector.snapshot();
        s.ts.boot_ns -= u64::try_from(age.as_nanos()).expect("a short time");
        Arc::new(s)
    }

    #[test]
    fn the_table_of_the_sampler_is_used_while_it_is_as_fresh_as_the_view_wants() {
        let share = SnapshotShare::default();
        let table = Arc::new(ProcessTable::new(Arc::clone(&share), Duration::from_secs(2), true));
        let found = Arc::clone(&table);
        let p = LiveProcessProvider {
            table: Box::new(move || Some(Arc::clone(&found))),
            ..LiveProcessProvider::with_root(SysRoot::real(), false)
        };
        let c = CancelToken::new();
        let own = || p.state.lock().own.is_some();
        let shown = |s: &Arc<ProcessSnapshot>| Arc::ptr_eq(&p.snapshot(&c).expect("feed").snapshot, s);

        assert!(p.snapshot(&c).expect("feed").gpu.is_unavailable() && own(), "nothing sampled yet: its own scan");
        let mut sampler = ProcessCollector::new(&SysRoot::real());
        let first = sampled(&mut sampler, Duration::ZERO);
        *share.lock() = Some(Arc::clone(&first));
        let feed = p.snapshot(&c).expect("feed");
        assert!(!own(), "the second set of collectors is gone");
        assert_eq!(feed.snapshot.ts, first.ts);
        assert!(feed.gpu.is_value());
        let me = |s: &ProcessSnapshot| s.get(std::process::id()).map(|p| p.cpu_percent.is_value());
        assert_eq!(me(&first), Some(false), "the sampler has only just begun");
        assert_eq!(me(&feed.snapshot), Some(true), "but the view has a snapshot from before");
        assert!(shown(&feed.snapshot), "the same table again is not computed again");

        // too old, or read more rarely than the view shows it
        *share.lock() = Some(sampled(&mut sampler, Duration::from_secs(60)));
        assert!(p.snapshot(&c).is_ok() && own());
        *share.lock() = Some(sampled(&mut sampler, Duration::ZERO));
        assert!(p.snapshot(&c).is_ok() && !own());
        let slow = ProcessTable::new(Arc::clone(&share), Duration::from_secs(5), true);
        assert!(slow.latest(Duration::from_secs(2)).is_none() && slow.latest(Duration::from_secs(5)).is_some());
    }

    #[test]
    fn a_cancelled_token_stops_the_snapshot() {
        let c = CancelToken::new();
        c.cancel();
        assert!(DemoProcessProvider::new().snapshot(&c).is_err());
        assert!(LiveProcessProvider::with_root(SysRoot::real(), false).snapshot(&c).is_err());
    }
}
