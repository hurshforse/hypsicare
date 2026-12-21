//! Process table: `/proc/<pid>/{stat,status,cmdline,cgroup,io}` as a tree with CPU and I/O rates.
//!
//! [`ProcessCollector::snapshot`] reads every process once and returns a [`ProcessSnapshot`] that supports tree
//! navigation, searching and filtering. Rates (CPU percent, I/O bytes per second) are computed from the previous
//! snapshot and keyed on `(pid, start time)`, so a recycled pid never inherits another process's history. The first
//! snapshot, and the first snapshot of a new process, report `NotSampled` for rates.
//!
//! `cpu_percent` follows the `top` "Irix mode": 100 % is one fully busy logical CPU, so a multi-threaded process
//! can exceed 100 %.
//!
//! The [`Collector`] implementation publishes aggregate metrics only (`proc.count`, `proc.threads`,
//! `proc.running`, `proc.blocked`, `proc.zombie`); per-process data does not fit a bounded metric id space and is
//! reached through [`ProcessCollector::snapshot`] or the shared latest snapshot ([`ProcessCollector::share`]).

use crate::collector::Collector;
use crate::delta::DeltaTracker;
use crate::gpu::{GpuUsageShare, ProcessGpuUsage};
use crate::util::{Out, desc, id_of};
use hypsicare_core::{
    CommandRunner, CommandSpec, Confidence, MetricDesc, MetricId, Missing, Reading, RealCommandRunner, Sample, SysRoot,
    Timestamp, Unavailable, Unit,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// Reload `/etc/passwd` after this many snapshots.
const PASSWD_REFRESH: u32 = 10;
/// Re-read uid, command line and cgroup of a known process after this many snapshots.
const STATIC_REFRESH: u32 = 10;

/// What the collector reads per process, and platform constants (injectable for tests).
#[derive(Debug, Clone)]
pub struct ProcessOptions {
    /// Read `/proc/<pid>/cmdline`.
    pub read_cmdline: bool,
    /// Read `/proc/<pid>/io` (other users' processes then report `PermissionDenied`).
    pub read_io: bool,
    /// Read `/proc/<pid>/cgroup` and map it to a systemd unit.
    pub read_cgroup: bool,
    /// Kernel clock ticks per second (`CLK_TCK`).
    pub clock_ticks: u64,
    /// Memory page size in bytes.
    pub page_size: u64,
    /// Command lines are truncated to this many arguments.
    pub max_args: usize,
}

impl Default for ProcessOptions {
    fn default() -> Self {
        Self {
            read_cmdline: true,
            read_io: true,
            read_cgroup: true,
            clock_ticks: rustix::param::clock_ticks_per_second().max(1),
            page_size: rustix::param::page_size() as u64,
            max_args: 256,
        }
    }
}

/// What kind of cgroup a process lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupKind {
    /// Inside a `*.service`.
    Service,
    /// Inside a `*.scope` (login sessions, desktop apps, containers).
    Scope,
    /// Directly in a slice with no unit.
    Slice,
    /// The root cgroup.
    Root,
    /// Anything else (non-systemd hierarchy).
    Other,
}

/// A process's cgroup mapped to systemd concepts.
#[derive(Debug, Clone, PartialEq)]
pub struct CgroupInfo {
    /// The raw cgroup path (`/system.slice/sshd.service`).
    pub path: String,
    /// Deepest `.service` / `.scope` component, with `\xNN` escapes decoded.
    pub unit: Option<String>,
    /// Kind of the owning unit.
    pub kind: CgroupKind,
    /// Deepest `.slice` component.
    pub slice: Option<String>,
    /// For units of a per-user systemd instance (`user@UID.service`): that UID. `None` for system units.
    pub user_manager_uid: Option<u32>,
}

/// The byte written as two hex digits; `None` when either is not one (never slices the text, so a multi-byte
/// character after `\x` cannot panic).
fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let d = |c: u8| char::from(c).to_digit(16);
    u8::try_from(d(hi)? * 16 + d(lo)?).ok()
}

fn unescape_unit(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1] == b'x'
            && let Some(v) = hex_byte(b[i + 2], b[i + 3])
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

/// Parses the contents of `/proc/<pid>/cgroup`. Prefers the unified (`0::`) line, then the `name=systemd`
/// hierarchy of cgroup v1.
pub(crate) fn parse_cgroup(text: &str) -> Reading<CgroupInfo> {
    let mut v2 = None;
    let mut v1 = None;
    for line in text.lines() {
        let mut it = line.splitn(3, ':');
        let (Some(_id), Some(ctrl), Some(path)) = (it.next(), it.next(), it.next()) else { continue };
        if ctrl.is_empty() {
            v2 = Some(path);
        } else if ctrl.split(',').any(|c| c == "name=systemd") {
            v1 = Some(path);
        }
    }
    let Some(path) = v2.or(v1) else {
        return Reading::Unavailable(Missing::unsupported("no unified or systemd cgroup hierarchy"));
    };
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    let comps: Vec<String> = path.split('/').filter(|c| !c.is_empty()).map(unescape_unit).collect();
    let unit = comps.iter().rev().find(|c| c.ends_with(".service") || c.ends_with(".scope")).cloned();
    let slice = comps.iter().rev().find(|c| c.ends_with(".slice")).cloned();
    let user_manager_uid = comps
        .iter()
        .find_map(|c| c.strip_prefix("user@").and_then(|r| r.strip_suffix(".service")).and_then(|n| n.parse().ok()));
    let kind = match (&unit, comps.is_empty(), &slice) {
        (Some(u), _, _) if u.ends_with(".service") => CgroupKind::Service,
        (Some(_), _, _) => CgroupKind::Scope,
        (None, true, _) => CgroupKind::Root,
        (None, false, Some(_)) => CgroupKind::Slice,
        _ => CgroupKind::Other,
    };
    Reading::Value(CgroupInfo { path: path.to_string(), unit, kind, slice, user_manager_uid })
}

/// The fields of `/proc/<pid>/stat` that are used.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatLine {
    pub(crate) pid: u32,
    pub(crate) comm: String,
    pub(crate) state: char,
    pub(crate) ppid: u32,
    pub(crate) utime: u64,
    pub(crate) stime: u64,
    pub(crate) num_threads: u64,
    pub(crate) start_ticks: u64,
    pub(crate) vsize: u64,
    pub(crate) rss_pages: u64,
}

/// Parses a stat line. The command name may itself contain spaces and parentheses, so the name is delimited
/// by the first `(` and the **last** `)`.
pub(crate) fn parse_stat_line(text: &str) -> Option<StatLine> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close < open {
        return None;
    }
    let pid = text[..open].trim().parse().ok()?;
    let comm = text[open + 1..close].to_string();
    let rest: Vec<&str> = text[close + 1..].split_ascii_whitespace().collect();
    // rest[0] is field 3 (state); field n is rest[n - 3].
    if rest.len() < 22 {
        return None;
    }
    let u = |i: usize| rest[i].parse::<u64>().ok();
    Some(StatLine {
        pid,
        comm,
        state: rest[0].chars().next()?,
        ppid: rest[1].parse().ok()?,
        utime: u(11)?,
        stime: u(12)?,
        num_threads: u(17)?,
        start_ticks: u(19)?,
        vsize: u(20)?,
        rss_pages: rest[21].parse::<i64>().ok().map(|v| v.max(0) as u64)?,
    })
}

/// Real UID from `/proc/<pid>/status`.
pub(crate) fn parse_status_uid(text: &str) -> Option<u32> {
    text.lines().find_map(|l| l.strip_prefix("Uid:")).and_then(|r| r.split_ascii_whitespace().next()?.parse().ok())
}

/// `read_bytes` / `write_bytes` (storage-level I/O) from `/proc/<pid>/io`.
pub(crate) fn parse_io(text: &str) -> Option<[u64; 2]> {
    let mut r = None;
    let mut w = None;
    for l in text.lines() {
        if let Some(v) = l.strip_prefix("read_bytes:") {
            r = v.trim().parse().ok();
        } else if let Some(v) = l.strip_prefix("write_bytes:") {
            w = v.trim().parse().ok();
        }
    }
    Some([r?, w?])
}

/// Parses `/etc/passwd` into `uid -> name` (first entry wins).
pub(crate) fn parse_passwd(text: &str) -> HashMap<u32, String> {
    let mut m = HashMap::new();
    for l in text.lines() {
        let f: Vec<&str> = l.split(':').collect();
        if f.len() >= 3
            && let Ok(uid) = f[2].parse::<u32>()
        {
            m.entry(uid).or_insert_with(|| f[0].to_string());
        }
    }
    m
}

/// One process.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessInfo {
    /// Process id.
    pub pid: u32,
    /// Parent process id (0 for the init/idle pseudo-parents).
    pub ppid: u32,
    /// Command name (`comm`, at most 15 bytes).
    pub name: String,
    /// Scheduler state letter (`R`, `S`, `D`, `Z`, `T`, `I`, ...).
    pub state: char,
    /// Start time in clock ticks since boot (with `pid`, a unique key).
    pub start_ticks: u64,
    /// Real user id.
    pub uid: Reading<u32>,
    /// User name from `/etc/passwd`.
    pub user: Reading<String>,
    /// Command line arguments (empty for kernel threads).
    pub cmdline: Reading<Vec<String>>,
    /// Thread count.
    pub num_threads: u64,
    /// Virtual size in bytes.
    pub vsize_bytes: u64,
    /// Resident set size in bytes.
    pub rss_bytes: u64,
    /// Cumulative user+system CPU time in seconds.
    pub cpu_seconds: f64,
    /// CPU use over the last interval, percent of one logical CPU.
    pub cpu_percent: Reading<f64>,
    /// Storage read rate in bytes per second.
    pub io_read_bps: Reading<f64>,
    /// Storage write rate in bytes per second.
    pub io_write_bps: Reading<f64>,
    /// Cgroup and systemd unit.
    pub cgroup: Reading<CgroupInfo>,
    /// GPU usage joined from the GPU collector (empty when none is known).
    pub gpu: Vec<ProcessGpuUsage>,
}

impl ProcessInfo {
    /// `true` for kernel threads (children of `kthreadd`, or `kthreadd` itself).
    #[must_use]
    pub fn is_kernel_thread(&self) -> bool {
        self.pid == 2 || (self.ppid == 2 && self.cmdline.value().is_some_and(Vec::is_empty))
    }

    /// The name to show: the first argument's basename when there is a command line, else `comm`.
    #[must_use]
    pub fn display_name(&self) -> String {
        self.cmdline
            .value()
            .and_then(|a| a.first())
            .and_then(|a| a.rsplit('/').next())
            .filter(|s| !s.is_empty())
            .map_or_else(|| self.name.clone(), str::to_string)
    }

    /// Systemd unit name, if known.
    #[must_use]
    pub fn unit(&self) -> Option<&str> {
        self.cgroup.value().and_then(|c| c.unit.as_deref())
    }

    /// Total VRAM across GPUs, `None` when no per-process GPU data was joined.
    #[must_use]
    pub fn vram_bytes(&self) -> Option<u64> {
        let mut seen = false;
        let mut sum = 0u64;
        for g in &self.gpu {
            if let Some(v) = g.vram_bytes.value() {
                seen = true;
                sum = sum.saturating_add(*v);
            }
        }
        seen.then_some(sum)
    }
}

/// Selection criteria for [`ProcessSnapshot::filter`]; every set field must match.
#[derive(Debug, Clone, Default)]
pub struct ProcessFilter {
    /// Case-insensitive substring over pid, name, command line, user and unit.
    pub text: Option<String>,
    /// Exact pid.
    pub pid: Option<u32>,
    /// User name (exact) .
    pub user: Option<String>,
    /// Numeric uid.
    pub uid: Option<u32>,
    /// Case-insensitive substring of the systemd unit or slice.
    pub unit: Option<String>,
    /// Accepted scheduler states (empty: any).
    pub states: Vec<char>,
    /// Minimum CPU percent (processes without a rate yet do not match).
    pub min_cpu_percent: Option<f64>,
    /// Minimum resident memory.
    pub min_rss_bytes: Option<u64>,
    /// Only processes with joined GPU usage.
    pub gpu_only: bool,
    /// Hide kernel threads.
    pub hide_kernel_threads: bool,
}

impl ProcessFilter {
    fn matches(&self, p: &ProcessInfo) -> bool {
        if self.pid.is_some_and(|v| v != p.pid) {
            return false;
        }
        if self.uid.is_some_and(|u| p.uid.value() != Some(&u)) {
            return false;
        }
        if let Some(u) = &self.user
            && p.user.value() != Some(u)
        {
            return false;
        }
        if !self.states.is_empty() && !self.states.contains(&p.state) {
            return false;
        }
        if self.min_cpu_percent.is_some_and(|m| p.cpu_percent.value().is_none_or(|c| *c < m)) {
            return false;
        }
        if self.min_rss_bytes.is_some_and(|m| p.rss_bytes < m) {
            return false;
        }
        if self.gpu_only && p.gpu.is_empty() {
            return false;
        }
        if self.hide_kernel_threads && p.is_kernel_thread() {
            return false;
        }
        if let Some(u) = &self.unit {
            let u = u.to_lowercase();
            let hit = p.cgroup.value().is_some_and(|c| {
                c.unit.as_deref().is_some_and(|x| x.to_lowercase().contains(&u))
                    || c.slice.as_deref().is_some_and(|x| x.to_lowercase().contains(&u))
            });
            if !hit {
                return false;
            }
        }
        if let Some(t) = &self.text
            && !matches_text(p, &t.to_lowercase())
        {
            return false;
        }
        true
    }
}

fn matches_text(p: &ProcessInfo, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    p.pid.to_string().contains(needle)
        || p.name.to_lowercase().contains(needle)
        || p.user.value().is_some_and(|u| u.to_lowercase().contains(needle))
        || p.unit().is_some_and(|u| u.to_lowercase().contains(needle))
        || p.cmdline.value().is_some_and(|a| a.join(" ").to_lowercase().contains(needle))
}

/// A row of [`ProcessSnapshot::tree`].
#[derive(Debug, Clone, Copy)]
pub struct TreeRow<'a> {
    /// Nesting depth, 0 for roots.
    pub depth: usize,
    /// The process.
    pub process: &'a ProcessInfo,
}

/// All processes at one instant.
#[derive(Debug, Clone)]
pub struct ProcessSnapshot {
    /// When the snapshot was taken.
    pub ts: Timestamp,
    /// Processes ordered by pid.
    pub processes: Vec<ProcessInfo>,
    /// Number of `/proc/<pid>` entries that vanished or could not be parsed while reading.
    pub skipped: u32,
    by_pid: HashMap<u32, usize>,
    children: HashMap<u32, Vec<usize>>,
}

impl ProcessSnapshot {
    /// Builds the indexes over `processes` (sorted by pid here).
    #[must_use]
    pub fn new(ts: Timestamp, mut processes: Vec<ProcessInfo>, skipped: u32) -> Self {
        processes.sort_by_key(|p| p.pid);
        let by_pid: HashMap<u32, usize> = processes.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
        let mut children: HashMap<u32, Vec<usize>> = HashMap::new();
        for (i, p) in processes.iter().enumerate() {
            if p.ppid != p.pid {
                children.entry(p.ppid).or_default().push(i);
            }
        }
        Self { ts, processes, skipped, by_pid, children }
    }

    /// Looks a process up by pid.
    #[must_use]
    pub fn get(&self, pid: u32) -> Option<&ProcessInfo> {
        self.by_pid.get(&pid).map(|&i| &self.processes[i])
    }

    /// Direct children of `pid`, ordered by pid.
    #[must_use]
    pub fn children_of(&self, pid: u32) -> Vec<&ProcessInfo> {
        self.children.get(&pid).map(|v| v.iter().map(|&i| &self.processes[i]).collect()).unwrap_or_default()
    }

    /// Processes whose parent is not in the snapshot (normally pid 1 and `kthreadd`).
    #[must_use]
    pub fn roots(&self) -> Vec<&ProcessInfo> {
        self.processes.iter().filter(|p| p.ppid == p.pid || !self.by_pid.contains_key(&p.ppid)).collect()
    }

    /// Parent chain from the direct parent up to a root (cycle safe).
    #[must_use]
    pub fn ancestors(&self, pid: u32) -> Vec<&ProcessInfo> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = self.get(pid);
        while let Some(p) = cur {
            if !seen.insert(p.pid) {
                break;
            }
            cur = self.get(p.ppid).filter(|q| q.pid != p.pid);
            if let Some(q) = cur {
                out.push(q);
            }
        }
        out
    }

    /// Every descendant of `pid` in depth-first order (cycle safe).
    #[must_use]
    pub fn descendants(&self, pid: u32) -> Vec<&ProcessInfo> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([pid]);
        let mut stack: Vec<u32> = self.children_of(pid).iter().rev().map(|p| p.pid).collect();
        while let Some(c) = stack.pop() {
            if !seen.insert(c) {
                continue;
            }
            if let Some(p) = self.get(c) {
                out.push(p);
                stack.extend(self.children_of(c).iter().rev().map(|p| p.pid));
            }
        }
        out
    }

    /// The whole tree flattened depth-first, children ordered by pid. Every process appears exactly once.
    #[must_use]
    pub fn tree(&self) -> Vec<TreeRow<'_>> {
        let mut rows = Vec::with_capacity(self.processes.len());
        let mut seen: HashSet<u32> = HashSet::new();
        let mut roots: Vec<u32> = self.roots().iter().map(|p| p.pid).collect();
        // Anything not reachable from a root (a parent cycle) is promoted to a root, lowest pid first.
        for r in roots.drain(..) {
            self.walk_tree(r, &mut rows, &mut seen);
        }
        for p in &self.processes {
            if !seen.contains(&p.pid) {
                self.walk_tree(p.pid, &mut rows, &mut seen);
            }
        }
        rows
    }

    fn walk_tree<'a>(&'a self, start: u32, rows: &mut Vec<TreeRow<'a>>, seen: &mut HashSet<u32>) {
        let mut stack = vec![(start, 0usize)];
        while let Some((pid, depth)) = stack.pop() {
            if !seen.insert(pid) {
                continue;
            }
            let Some(p) = self.get(pid) else { continue };
            rows.push(TreeRow { depth, process: p });
            for c in self.children_of(pid).iter().rev() {
                stack.push((c.pid, depth + 1));
            }
        }
    }

    /// Processes matching `filter`, ordered by pid.
    #[must_use]
    pub fn filter(&self, filter: &ProcessFilter) -> Vec<&ProcessInfo> {
        self.processes.iter().filter(|p| filter.matches(p)).collect()
    }

    /// Case-insensitive search over pid, name, command line, user and unit.
    #[must_use]
    pub fn search(&self, text: &str) -> Vec<&ProcessInfo> {
        self.filter(&ProcessFilter { text: Some(text.to_string()), ..ProcessFilter::default() })
    }

    /// The `n` processes with the highest CPU percent (those without a rate yet are omitted).
    #[must_use]
    pub fn top_by_cpu(&self, n: usize) -> Vec<&ProcessInfo> {
        let mut v: Vec<&ProcessInfo> = self.processes.iter().filter(|p| p.cpu_percent.is_value()).collect();
        v.sort_by(|a, b| {
            let (x, y) = (a.cpu_percent.value().copied().unwrap_or(0.0), b.cpu_percent.value().copied().unwrap_or(0.0));
            y.total_cmp(&x).then(a.pid.cmp(&b.pid))
        });
        v.truncate(n);
        v
    }

    /// The `n` processes with the largest resident set.
    #[must_use]
    pub fn top_by_rss(&self, n: usize) -> Vec<&ProcessInfo> {
        let mut v: Vec<&ProcessInfo> = self.processes.iter().collect();
        v.sort_by(|a, b| b.rss_bytes.cmp(&a.rss_bytes).then(a.pid.cmp(&b.pid)));
        v.truncate(n);
        v
    }

    /// Attaches per-process GPU usage (from [`crate::GpuCollector`]) to the matching processes, replacing any
    /// previous join. Entries for pids not in the snapshot are ignored.
    pub fn join_gpu(&mut self, usage: &[ProcessGpuUsage]) {
        for p in &mut self.processes {
            p.gpu.clear();
        }
        for u in usage {
            if let Some(&i) = self.by_pid.get(&u.pid) {
                self.processes[i].gpu.push(u.clone());
            }
        }
    }
}

/// Facts that practically never change during a process's life and are re-read only every
/// [`STATIC_REFRESH`] snapshots (`setproctitle`, cgroup migration and `setuid` are the exceptions).
#[derive(Debug, Clone)]
struct Static {
    uid: Reading<u32>,
    cmdline: Reading<Vec<String>>,
    cgroup: Reading<CgroupInfo>,
    age: u32,
}

#[derive(Debug, Default)]
struct ProcState {
    cpu: DeltaTracker<1>,
    io: DeltaTracker<2>,
    fixed: Option<Static>,
}

/// Latest-snapshot slot shared between the sampling thread and readers (for example the GUI).
pub type SnapshotShare = Arc<Mutex<Option<Arc<ProcessSnapshot>>>>;

/// Unknown uids are looked up through `getent` at most this many times per snapshot.
const MAX_NSS_LOOKUPS_PER_SNAPSHOT: u32 = 4;
/// A uid that `getent` did not know is asked again after this many snapshots.
const NSS_NEGATIVE_TTL: u32 = 30;

/// Reads the process table.
pub struct ProcessCollector {
    root: SysRoot,
    opts: ProcessOptions,
    state: HashMap<(u32, u64), ProcState>,
    passwd: HashMap<u32, String>,
    /// uid to (name, snapshot number of the lookup) for uids `/etc/passwd` does not list.
    nss: HashMap<u32, (Option<String>, u32)>,
    nss_runner: Option<Arc<dyn CommandRunner>>,
    nss_budget: u32,
    snapshots: u32,
    gpu: Option<GpuUsageShare>,
    share: SnapshotShare,
}

impl std::fmt::Debug for ProcessCollector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessCollector").field("tracked", &self.state.len()).finish_non_exhaustive()
    }
}

const AGG: [(&str, &str); 5] = [
    ("count", "Processes"),
    ("threads", "Threads"),
    ("running", "Processes running"),
    ("blocked", "Processes in uninterruptible sleep"),
    ("zombie", "Zombie processes"),
];

impl ProcessCollector {
    /// A collector with default options.
    #[must_use]
    pub fn new(root: &SysRoot) -> Self {
        Self::with_options(root, ProcessOptions::default())
    }

    /// A collector with explicit options.
    #[must_use]
    pub fn with_options(root: &SysRoot, opts: ProcessOptions) -> Self {
        Self {
            root: root.clone(),
            opts,
            state: HashMap::new(),
            passwd: HashMap::new(),
            nss: HashMap::new(),
            // Users that are not in /etc/passwd (systemd-homed, SSSD/LDAP, DynamicUser) are resolved through
            // `getent` on the real system only; a fixture tree describes another machine.
            nss_runner: root.is_real().then(|| Arc::new(RealCommandRunner::new()) as Arc<dyn CommandRunner>),
            nss_budget: 0,
            snapshots: 0,
            gpu: None,
            share: Arc::new(Mutex::new(None)),
        }
    }

    /// Uses `runner` to resolve uids that `/etc/passwd` does not list (`getent passwd <uid>`), or disables that
    /// with `None`. On the real root the default is a [`RealCommandRunner`]; fixture roots default to `None`.
    pub fn set_user_resolver(&mut self, runner: Option<Arc<dyn CommandRunner>>) {
        self.nss_runner = runner;
        self.nss.clear();
    }

    /// Name of a uid that is not in `/etc/passwd`, asked of the system's NSS (`getent`), cached, rate limited.
    fn resolve_nss(&mut self, uid: u32) -> Option<String> {
        if let Some((name, at)) = self.nss.get(&uid)
            && (name.is_some() || self.snapshots.wrapping_sub(*at) < NSS_NEGATIVE_TTL)
        {
            return name.clone();
        }
        let runner = self.nss_runner.clone()?;
        if self.nss_budget == 0 {
            return None; // asked again in a later snapshot
        }
        self.nss_budget -= 1;
        let spec = CommandSpec::new("getent", ["passwd".to_string(), uid.to_string()])
            .timeout(Duration::from_millis(1500))
            .output_cap(4096);
        match runner.run(&spec) {
            Ok(out) if out.success() => {
                let name = parse_passwd(&out.stdout_lossy()).remove(&uid);
                self.nss.insert(uid, (name.clone(), self.snapshots));
                name
            }
            // exit 2 = unknown key; anything else (timeout, no getent) is also a "no name", retried later
            Ok(_) => {
                self.nss.insert(uid, (None, self.snapshots));
                None
            }
            Err(m) => {
                if m.kind == Unavailable::ServiceAbsent {
                    self.nss_runner = None; // no getent on this system: stop trying
                }
                None
            }
        }
    }

    /// Joins per-process GPU usage from this slot into every snapshot (see [`crate::GpuCollector::usage_share`]).
    pub fn set_gpu_source(&mut self, gpu: GpuUsageShare) {
        self.gpu = Some(gpu);
    }

    /// The slot that always holds the most recent snapshot taken through [`Collector::sample`].
    #[must_use]
    pub fn share(&self) -> SnapshotShare {
        Arc::clone(&self.share)
    }

    /// Reads the whole table once.
    pub fn snapshot(&mut self) -> ProcessSnapshot {
        let ts = Timestamp::now();
        if self.snapshots.is_multiple_of(PASSWD_REFRESH)
            && let Some(t) = self.root.read_to_string("/etc/passwd").into_value()
        {
            self.passwd = parse_passwd(&t);
        }
        self.snapshots = self.snapshots.wrapping_add(1);
        self.nss_budget = MAX_NSS_LOOKUPS_PER_SNAPSHOT;
        let mut skipped = 0u32;
        let mut procs = Vec::new();
        let mut seen: HashSet<(u32, u64)> = HashSet::new();
        let names = self.root.list_dir("/proc").into_value().unwrap_or_default();
        for n in names.iter().filter(|n| n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty()) {
            let Ok(pid) = n.parse::<u32>() else { continue };
            match self.read_process(pid) {
                Some(p) => {
                    seen.insert((p.pid, p.start_ticks));
                    procs.push(p);
                }
                None => skipped += 1,
            }
        }
        self.state.retain(|k, _| seen.contains(k));
        let mut snap = ProcessSnapshot::new(ts, procs, skipped);
        if let Some(g) = &self.gpu {
            let usage = g.lock().clone();
            snap.join_gpu(&usage);
        }
        snap
    }

    fn read_process(&mut self, pid: u32) -> Option<ProcessInfo> {
        let base = format!("/proc/{pid}");
        // Every counter is stamped right before its own file is read: a snapshot of hundreds of processes takes
        // tens of milliseconds and a shared start-of-snapshot stamp would skew every rate by that jitter.
        let stat_ts = crate::util::now();
        let stat = parse_stat_line(&self.root.read_to_string(format!("{base}/stat")).into_value()?)?;
        if stat.pid != pid {
            return None;
        }
        let key = (pid, stat.start_ticks);
        let st = self.state.entry(key).or_default();
        let ticks = stat.utime.saturating_add(stat.stime);
        let cpu = st
            .cpu
            .update(stat_ts, [ticks])
            .and_then(|d| Reading::finite(d.rate(0) * 100.0 / self.opts.clock_ticks as f64));
        let (io_r, io_w) = if self.opts.read_io {
            let io_ts = crate::util::now();
            let counters = match self.root.read_to_string(format!("{base}/io")) {
                Reading::Value(t) => parse_io(&t)
                    .map_or_else(|| Reading::Unavailable(Missing::error("malformed /proc/pid/io")), Reading::Value),
                Reading::Unavailable(m) => Reading::Unavailable(m),
            };
            let d = st.io.update_reading(io_ts, counters);
            let pick = |i: usize| d.as_ref().and_then(|d| Reading::finite(d.rate(i)));
            (pick(0), pick(1))
        } else {
            let m = Reading::Unavailable(Missing::unsupported("I/O reading disabled in ProcessOptions"));
            (m.clone(), m)
        };
        let fixed = match st.fixed.take() {
            Some(mut f) if f.age < STATIC_REFRESH => {
                f.age += 1;
                f
            }
            _ => self.read_static(&base),
        };
        let uid = fixed.uid.clone();
        let user = uid.clone().and_then(|u| match self.passwd.get(&u).cloned().or_else(|| self.resolve_nss(u)) {
            Some(n) => Reading::Value(n),
            None => Reading::Unavailable(Missing::not_present(format!("no passwd or NSS entry for uid {u}"))),
        });
        let (cmdline, cgroup) = (fixed.cmdline.clone(), fixed.cgroup.clone());
        if let Some(st) = self.state.get_mut(&key) {
            st.fixed = Some(fixed);
        }
        Some(ProcessInfo {
            pid,
            ppid: stat.ppid,
            name: stat.comm,
            state: stat.state,
            start_ticks: stat.start_ticks,
            uid,
            user,
            cmdline,
            num_threads: stat.num_threads,
            vsize_bytes: stat.vsize,
            rss_bytes: stat.rss_pages.saturating_mul(self.opts.page_size),
            cpu_seconds: ticks as f64 / self.opts.clock_ticks as f64,
            cpu_percent: cpu,
            io_read_bps: io_r,
            io_write_bps: io_w,
            cgroup,
            gpu: Vec::new(),
        })
    }
}

impl ProcessCollector {
    fn read_static(&self, base: &str) -> Static {
        let uid = match self.root.read_to_string(format!("{base}/status")) {
            Reading::Value(t) => parse_status_uid(&t)
                .map_or_else(|| Reading::Unavailable(Missing::error("no Uid line in status")), Reading::Value),
            Reading::Unavailable(m) => Reading::Unavailable(m),
        };
        let cmdline = if self.opts.read_cmdline {
            self.root.read_bytes(format!("{base}/cmdline")).map(|b| {
                b.split(|&c| c == 0)
                    .filter(|a| !a.is_empty())
                    .take(self.opts.max_args)
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect::<Vec<_>>()
            })
        } else {
            Reading::Unavailable(Missing::unsupported("cmdline reading disabled in ProcessOptions"))
        };
        let cgroup = if self.opts.read_cgroup {
            self.root.read_to_string(format!("{base}/cgroup")).and_then(|t| parse_cgroup(&t))
        } else {
            Reading::Unavailable(Missing::unsupported("cgroup reading disabled in ProcessOptions"))
        };
        Static { uid, cmdline, cgroup, age: 0 }
    }
}

impl Collector for ProcessCollector {
    fn name(&self) -> &'static str {
        "process"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        AGG.iter()
            .map(|(k, label)| desc(&id_of(&["proc", k]), Unit::Count, *label, "/proc/<pid>/stat", Confidence::Verified))
            .collect()
    }

    fn sample(&mut self) -> Vec<Sample> {
        let snap = self.snapshot();
        let mut out = Out { ts: snap.ts, samples: Vec::new() };
        let ids: Vec<MetricId> = AGG.iter().map(|(k, _)| id_of(&["proc", k])).collect();
        if snap.processes.is_empty() {
            let why = Missing::with_detail(Unavailable::Error, "no processes could be read from /proc");
            for id in &ids {
                out.put(id, Reading::Unavailable(why.clone()));
            }
        } else {
            let count = |f: &dyn Fn(&ProcessInfo) -> bool| snap.processes.iter().filter(|p| f(p)).count() as f64;
            out.put_num(&ids[0], snap.processes.len() as f64);
            out.put_num(&ids[1], snap.processes.iter().map(|p| p.num_threads).sum::<u64>() as f64);
            out.put_num(&ids[2], count(&|p| p.state == 'R'));
            out.put_num(&ids[3], count(&|p| p.state == 'D'));
            out.put_num(&ids[4], count(&|p| p.state == 'Z'));
        }
        *self.share.lock() = Some(Arc::new(snap));
        out.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use proptest::prelude::*;

    #[allow(clippy::too_many_arguments)]
    fn stat_line(pid: u32, comm: &str, state: char, ppid: u32, utime: u64, stime: u64, start: u64, rss: u64) -> String {
        format!(
            "{pid} ({comm}) {state} {ppid} 1 1 0 -1 4194560 100 0 0 0 {utime} {stime} 0 0 20 0 3 0 {start} 1048576 {rss} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 2 0 0 0 0 0\n"
        )
    }

    fn opts() -> ProcessOptions {
        ProcessOptions { clock_ticks: 100, page_size: 4096, ..ProcessOptions::default() }
    }

    #[allow(clippy::too_many_arguments)]
    fn put_proc(
        f: &Fixture,
        pid: u32,
        comm: &str,
        state: char,
        ppid: u32,
        ticks: u64,
        uid: u32,
        cmd: &[&str],
        cg: &str,
    ) {
        f.put(&format!("/proc/{pid}/stat"), &stat_line(pid, comm, state, ppid, ticks, 0, 1000 + u64::from(pid), 10));
        f.put(&format!("/proc/{pid}/status"), &format!("Name:\t{comm}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"));
        f.put(&format!("/proc/{pid}/cmdline"), &(cmd.join("\0") + "\0"));
        f.put(&format!("/proc/{pid}/cgroup"), &format!("0::{cg}\n"));
        f.put(
            &format!("/proc/{pid}/io"),
            "rchar: 1\nwchar: 1\nsyscr: 1\nsyscw: 1\nread_bytes: 4096\nwrite_bytes: 0\ncancelled_write_bytes: 0\n",
        );
    }

    fn table() -> Fixture {
        let f = Fixture::empty();
        f.put("/etc/passwd", "root:x:0:0::/root:/bin/sh\nrobin:x:1000:1000::/home/robin:/bin/bash\n");
        put_proc(&f, 1, "systemd", 'S', 0, 100, 0, &["/usr/lib/systemd/systemd"], "/init.scope");
        put_proc(&f, 2, "kthreadd", 'S', 0, 0, 0, &[], "/");
        put_proc(&f, 3, "rcu_gp", 'I', 2, 0, 0, &[], "/");
        put_proc(&f, 500, "sshd", 'S', 1, 50, 0, &["/usr/sbin/sshd", "-D"], "/system.slice/sshd.service");
        put_proc(
            &f,
            900,
            "gnome-terminal-",
            'S',
            1,
            10,
            1000,
            &["/usr/bin/gnome-terminal-server"],
            "/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Terminal.slice/vte-spawn-1.scope",
        );
        put_proc(
            &f,
            901,
            "bash",
            'S',
            900,
            5,
            1000,
            &["bash", "-l"],
            "/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Terminal.slice/vte-spawn-1.scope",
        );
        f
    }

    #[test]
    fn stat_parser_handles_tricky_names() {
        let s = parse_stat_line(&stat_line(42, "a) (b", 'R', 7, 1, 2, 3, 4)).expect("parse");
        assert_eq!((s.pid, s.comm.as_str(), s.state, s.ppid), (42, "a) (b", 'R', 7));
        assert_eq!((s.utime, s.stime, s.start_ticks, s.rss_pages), (1, 2, 3, 4));
        assert!(parse_stat_line("").is_none());
        assert!(parse_stat_line("1 (x) S 1").is_none());
        assert!(parse_stat_line(") (").is_none());
        assert!(parse_stat_line("x (a) S 1 1 1 0 -1 0 0 0 0 0 1 1 0 0 20 0 1 0 1 1 1").is_none());
    }

    proptest! {
        #[test]
        fn stat_parser_roundtrips_any_comm(comm in "[^\\x00]{0,15}", pid in 1u32..4_000_000, ppid in 0u32..4_000_000) {
            let s = parse_stat_line(&stat_line(pid, &comm, 'S', ppid, 1, 1, 1, 1)).expect("parse");
            prop_assert_eq!(s.comm, comm);
            prop_assert_eq!(s.pid, pid);
            prop_assert_eq!(s.ppid, ppid);
        }

        #[test]
        fn parsers_never_panic(text in "\\PC{0,400}") {
            let _ = parse_stat_line(&text);
            let _ = parse_status_uid(&text);
            let _ = parse_io(&text);
            let _ = parse_cgroup(&text);
            let _ = parse_passwd(&text);
        }
    }

    #[test]
    fn a_multibyte_character_after_an_escape_does_not_panic_or_decode() {
        // `\x` followed by a three-byte character: the two bytes after the escape are not a char boundary
        let c = parse_cgroup("0::/system.slice/a\\x\u{0824}b.service\n");
        assert!(c.into_value().is_some_and(|c| c.unit.as_deref() == Some("a\\x\u{0824}b.service")));
        assert_eq!(unescape_unit("a\\x2db"), "a-b");
        assert_eq!(unescape_unit("a\\xzzb"), "a\\xzzb");
    }

    #[test]
    fn cgroup_to_unit_mapping() {
        let c = parse_cgroup("0::/system.slice/sshd.service\n").into_value().expect("cg");
        assert_eq!(
            (c.unit.as_deref(), c.kind, c.slice.as_deref(), c.user_manager_uid),
            (Some("sshd.service"), CgroupKind::Service, Some("system.slice"), None)
        );
        let c = parse_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-foo.scope\n")
            .into_value()
            .expect("cg");
        assert_eq!(
            (c.unit.as_deref(), c.kind, c.slice.as_deref(), c.user_manager_uid),
            (Some("app-foo.scope"), CgroupKind::Scope, Some("app.slice"), Some(1000))
        );
        let c =
            parse_cgroup("0::/system.slice/systemd-fsck@dev-disk-by\\x2duuid-1.service\n").into_value().expect("cg");
        assert_eq!(c.unit.as_deref(), Some("systemd-fsck@dev-disk-by-uuid-1.service"));
        let c = parse_cgroup("12:cpu:/x\n1:name=systemd:/system.slice/cron.service\n0::\n").into_value().expect("cg");
        // unified line wins and is the root here
        assert_eq!(c.kind, CgroupKind::Root);
        let c = parse_cgroup("1:name=systemd:/system.slice/cron.service\n").into_value().expect("v1");
        assert_eq!(c.unit.as_deref(), Some("cron.service"));
        assert_eq!(parse_cgroup("0::/user.slice\n").into_value().expect("s").kind, CgroupKind::Slice);
        assert!(parse_cgroup("garbage").is_unavailable());
    }

    #[test]
    fn tree_filter_and_search() {
        let f = table();
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        let snap = c.snapshot();
        assert_eq!(snap.processes.len(), 6);
        assert_eq!(snap.children_of(1).iter().map(|p| p.pid).collect::<Vec<_>>(), [500, 900]);
        assert_eq!(snap.descendants(1).iter().map(|p| p.pid).collect::<Vec<_>>(), [500, 900, 901]);
        assert_eq!(snap.ancestors(901).iter().map(|p| p.pid).collect::<Vec<_>>(), [900, 1]);
        let tree = snap.tree();
        assert_eq!(tree.len(), 6);
        let depth = |pid| tree.iter().find(|r| r.process.pid == pid).map(|r| r.depth);
        assert_eq!((depth(1), depth(901), depth(3)), (Some(0), Some(2), Some(1)));
        assert_eq!(snap.search("SSHD").iter().map(|p| p.pid).collect::<Vec<_>>(), [500]);
        assert_eq!(snap.search("robin").len(), 2);
        assert_eq!(snap.search("terminal").iter().map(|p| p.pid).collect::<Vec<_>>(), [900]);
        let kt = ProcessFilter { hide_kernel_threads: true, ..ProcessFilter::default() };
        assert_eq!(snap.filter(&kt).len(), 4);
        let by_unit = ProcessFilter { unit: Some("sshd.service".into()), ..ProcessFilter::default() };
        assert_eq!(snap.filter(&by_unit)[0].user, Reading::Value("root".into()));
        let p = snap.get(901).expect("901");
        assert_eq!(p.user, Reading::Value("robin".into()));
        assert_eq!(p.rss_bytes, 10 * 4096);
        assert_eq!(p.display_name(), "bash");
        assert_eq!(snap.get(900).and_then(|p| p.unit()), Some("vte-spawn-1.scope"));
        assert!(snap.get(3).expect("3").is_kernel_thread());
    }

    #[test]
    fn cpu_percent_deltas_keyed_by_pid_and_start() {
        let f = table();
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        let a = c.snapshot();
        assert_eq!(
            a.get(500).expect("500").cpu_percent.missing_reason().map(|m| m.kind),
            Some(Unavailable::NotSampled)
        );
        // +50 ticks over ~0.5 s => ~100 %
        f.put("/proc/500/stat", &stat_line(500, "sshd", 'S', 1, 100, 0, 1500, 10));
        std::thread::sleep(std::time::Duration::from_millis(500));
        let b = c.snapshot();
        let pct = b.get(500).expect("500").cpu_percent.value().copied().expect("rate");
        assert!(pct > 50.0 && pct < 110.0, "{pct}");
        // io: read_bytes unchanged => 0 B/s is a real reading
        assert_eq!(b.get(500).expect("500").io_read_bps, Reading::Value(0.0));
        // pid reuse: same pid, different start time => history discarded
        f.put("/proc/500/stat", &stat_line(500, "other", 'S', 1, 1, 0, 99999, 10));
        let d = c.snapshot();
        assert_eq!(
            d.get(500).expect("500").cpu_percent.missing_reason().map(|m| m.kind),
            Some(Unavailable::NotSampled)
        );
    }

    #[test]
    fn rates_use_the_time_each_counter_was_read_not_the_snapshot_start() {
        let f = table();
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        // scripted clock: every counter read advances 10 ms (6 processes x (stat + io) = 12 reads, 120 ms/snapshot)
        let _clock = crate::util::test_clock::install(10);
        let _ = c.snapshot();
        let ticks = opts().clock_ticks;
        // 120 ms of CPU time (clock_ticks/100 * 12 ticks) in exactly one snapshot period
        f.put("/proc/500/stat", &stat_line(500, "sshd", 'S', 1, 50 + ticks * 12 / 100, 0, 1500, 10));
        let b = c.snapshot();
        let pct = b.get(500).expect("500").cpu_percent.value().copied().expect("rate");
        assert!((pct - 100.0).abs() < 1e-6, "{pct}");
    }

    #[test]
    fn users_outside_etc_passwd_are_resolved_through_getent() {
        use hypsicare_core::ScriptedCommandRunner;
        let f = table();
        put_proc(&f, 700, "homed-app", 'S', 1, 5, 60001, &["app"], "/system.slice/x.service");
        put_proc(&f, 701, "dyn", 'S', 1, 5, 61234, &["dyn"], "/system.slice/y.service");
        let runner = Arc::new(ScriptedCommandRunner::new());
        runner.ok("getent", &["passwd", "60001"], "carol:*:60001:60001:Carol:/home/carol:/bin/bash\n");
        runner.exit("getent", &["passwd", "61234"], 2, "", "");
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        c.set_user_resolver(Some(runner.clone()));
        let s = c.snapshot();
        assert_eq!(s.get(700).expect("700").user, Reading::Value("carol".into()));
        assert_eq!(s.get(701).expect("701").user.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        // passwd users never spawn anything, and answers (positive and negative) are cached
        let _ = c.snapshot();
        let calls = runner.calls();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls.iter().all(|c| c[2] == "60001" || c[2] == "61234"));
    }

    #[test]
    fn missing_getent_disables_lookups() {
        use hypsicare_core::ScriptedCommandRunner;
        let f = table();
        put_proc(&f, 700, "x", 'S', 1, 5, 60001, &["x"], "/");
        let runner = Arc::new(ScriptedCommandRunner::new());
        runner.absent("getent");
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        c.set_user_resolver(Some(runner.clone()));
        let _ = c.snapshot();
        let _ = c.snapshot();
        assert_eq!(runner.calls().len(), 1, "stops trying once getent is known to be absent");
    }

    #[test]
    fn io_permission_denied_and_vanished_process() {
        use std::os::unix::fs::PermissionsExt;
        let f = table();
        let io = f.root().path("/proc/500/io");
        std::fs::set_permissions(&io, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        let a = c.snapshot();
        let denied = std::fs::File::open(&io).is_err();
        if denied {
            assert_eq!(
                a.get(500).expect("500").io_read_bps.missing_reason().map(|m| m.kind),
                Some(Unavailable::PermissionDenied)
            );
        } // running as root: nothing to assert
        // process disappears between listing and read: dropped, counted
        std::fs::remove_file(f.root().path("/proc/901/stat")).expect("rm");
        let b = c.snapshot();
        assert!(b.get(901).is_none());
        assert_eq!(b.skipped, 1);
    }

    #[test]
    fn gpu_join_and_aggregates() {
        let f = table();
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        let share: GpuUsageShare = Arc::new(Mutex::new(vec![ProcessGpuUsage {
            pid: 900,
            gpu_index: 0,
            vram_bytes: Reading::Value(1 << 20),
            gpu_percent: Reading::missing_with(Unavailable::Unsupported, "x"),
            source: "nvml".into(),
        }]));
        c.set_gpu_source(share);
        let s = c.sample();
        let v = |id: &str| s.iter().find(|x| x.metric.0 == id).expect("sample").value.clone();
        assert_eq!(v("proc.count"), Reading::Value(6.0));
        assert_eq!(v("proc.zombie"), Reading::Value(0.0));
        let snap = c.share().lock().clone().expect("shared");
        assert_eq!(snap.get(900).expect("900").vram_bytes(), Some(1 << 20));
        assert_eq!(snap.get(901).expect("901").vram_bytes(), None);
        assert_eq!(snap.filter(&ProcessFilter { gpu_only: true, ..ProcessFilter::default() }).len(), 1);
    }

    #[test]
    fn static_facts_are_cached_then_refreshed() {
        let f = table();
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        let first = c.snapshot();
        assert_eq!(first.get(500).expect("500").display_name(), "sshd");
        f.put("/proc/500/cmdline", "/usr/sbin/renamed\0");
        let second = c.snapshot();
        assert_eq!(second.get(500).expect("500").display_name(), "sshd", "served from cache");
        let mut last = second;
        for _ in 0..STATIC_REFRESH {
            last = c.snapshot();
        }
        assert_eq!(last.get(500).expect("500").display_name(), "renamed");
    }

    #[test]
    fn parent_cycle_does_not_hang() {
        let f = Fixture::empty();
        put_proc(&f, 10, "a", 'S', 11, 0, 0, &[], "/");
        put_proc(&f, 11, "b", 'S', 10, 0, 0, &[], "/");
        let mut c = ProcessCollector::with_options(&f.root(), opts());
        let snap = c.snapshot();
        assert_eq!(snap.tree().len(), 2);
        assert!(snap.ancestors(10).len() <= 2);
        assert!(snap.descendants(10).len() <= 2);
    }

    #[test]
    fn empty_proc_is_error_not_zero() {
        let f = Fixture::empty();
        let mut c = ProcessCollector::new(&f.root());
        let s = c.sample();
        assert!(s.iter().all(|x| x.value.is_unavailable()));
    }
}
