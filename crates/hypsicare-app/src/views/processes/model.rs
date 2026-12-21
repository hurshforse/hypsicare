//! The data model behind the process table: columns, sort keys, search text and the flattened row list for
//! the tree and the flat mode. Pure functions over a [`ProcessSnapshot`]; no drawing.

use hypsicare_collect::process::{ProcessInfo, ProcessSnapshot};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A table column. The order of [`Col::ALL`] is the order on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Col {
    /// Process name (with the tree indentation).
    Name,
    /// Process id.
    Pid,
    /// Owner.
    User,
    /// CPU use, percent of one logical CPU.
    Cpu,
    /// Resident memory.
    Memory,
    /// GPU engine use.
    Gpu,
    /// Video memory held.
    Vram,
    /// Storage read plus write rate.
    Disk,
    /// Network bandwidth (never available in 0.1).
    Network,
    /// systemd unit.
    Unit,
    /// Raw cgroup path.
    Cgroup,
}

impl Col {
    /// Every column, left to right.
    pub(crate) const ALL: [Col; 11] = [
        Self::Name,
        Self::Pid,
        Self::User,
        Self::Cpu,
        Self::Memory,
        Self::Gpu,
        Self::Vram,
        Self::Disk,
        Self::Network,
        Self::Unit,
        Self::Cgroup,
    ];

    /// Header text.
    #[must_use]
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Pid => "PID",
            Self::User => "User",
            Self::Cpu => "CPU %",
            Self::Memory => "Memory",
            Self::Gpu => "GPU %",
            Self::Vram => "VRAM",
            Self::Disk => "Disk I/O",
            Self::Network => "Net",
            Self::Unit => "Service / unit",
            Self::Cgroup => "Cgroup",
        }
    }

    /// Numbers are right-aligned.
    #[must_use]
    pub(crate) fn numeric(self) -> bool {
        matches!(self, Self::Pid | Self::Cpu | Self::Memory | Self::Gpu | Self::Vram | Self::Disk | Self::Network)
    }

    /// The network column has nothing to sort by.
    #[must_use]
    pub(crate) fn sortable(self) -> bool {
        self != Self::Network
    }

    /// Whether the first click sorts descending (biggest first) rather than ascending.
    #[must_use]
    pub(crate) fn first_click_descending(self) -> bool {
        matches!(self, Self::Cpu | Self::Memory | Self::Gpu | Self::Vram | Self::Disk)
    }
}

/// Sort column and direction (`true` = ascending).
pub(crate) type Sort = (Col, bool);

/// What the row list is built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Query {
    /// Search words (all must match, case-insensitive).
    pub(crate) text: String,
    /// Tree (`true`) or flat list.
    pub(crate) tree: bool,
    /// Hide kernel threads.
    pub(crate) hide_kernel: bool,
    /// Only processes that use a GPU.
    pub(crate) gpu_only: bool,
    /// Sort.
    pub(crate) sort: Option<Sort>,
}

/// One visible row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Row {
    /// Index into [`ProcModel::procs`].
    pub(crate) idx: usize,
    /// Nesting depth (0 in the flat list).
    pub(crate) depth: u16,
    /// Has visible children (so a chevron is drawn).
    pub(crate) has_children: bool,
    /// Its children are shown.
    pub(crate) expanded: bool,
    /// Shown only as the parent of a match: drawn dimmed.
    pub(crate) dim: bool,
}

/// The processes of one snapshot with everything precomputed that the filter, the sort and the tree need.
pub(crate) struct ProcModel {
    snap: Arc<ProcessSnapshot>,
    hay: Vec<String>,
    parent: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    by_pid: HashMap<u32, usize>,
}

impl std::fmt::Debug for ProcModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcModel").field("processes", &self.snap.processes.len()).finish_non_exhaustive()
    }
}

impl ProcModel {
    /// Indexes `snap`.
    #[must_use]
    pub(crate) fn new(snap: Arc<ProcessSnapshot>) -> Self {
        let n = snap.processes.len();
        let by_pid: HashMap<u32, usize> = snap.processes.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
        let mut parent = vec![None; n];
        let mut children = vec![Vec::new(); n];
        for (i, p) in snap.processes.iter().enumerate() {
            if p.ppid != p.pid
                && let Some(&pi) = by_pid.get(&p.ppid)
            {
                parent[i] = Some(pi);
                children[pi].push(i);
            }
        }
        // Roots are the processes without a known parent; anything unreachable from a root (a parent cycle in
        // hostile data) is promoted to a root so that it still appears exactly once.
        let mut roots: Vec<usize> = (0..n).filter(|&i| parent[i].is_none()).collect();
        let mut seen = vec![false; n];
        let mut stack: Vec<usize> = roots.clone();
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            stack.extend(children[i].iter().copied());
        }
        for i in 0..n {
            if !seen[i] {
                // detach from its parent's child list so the cycle is cut here
                if let Some(pi) = parent[i].take() {
                    children[pi].retain(|&c| c != i);
                }
                roots.push(i);
                let mut st = vec![i];
                while let Some(j) = st.pop() {
                    if std::mem::replace(&mut seen[j], true) {
                        continue;
                    }
                    st.extend(children[j].iter().copied());
                }
            }
        }
        let hay = snap.processes.iter().map(haystack).collect();
        Self { snap, hay, parent, children, roots, by_pid }
    }

    /// All processes (index order = pid order).
    #[must_use]
    pub(crate) fn procs(&self) -> &[ProcessInfo] {
        &self.snap.processes
    }

    /// Index of the process with this pid and start time (a recycled pid is a different process).
    #[must_use]
    pub(crate) fn find(&self, pid: u32, start_ticks: u64) -> Option<usize> {
        let i = *self.by_pid.get(&pid)?;
        (self.snap.processes[i].start_ticks == start_ticks).then_some(i)
    }

    /// Index of the process with this pid, whatever its start time.
    #[must_use]
    pub(crate) fn index_of(&self, pid: u32) -> Option<usize> {
        self.by_pid.get(&pid).copied()
    }

    /// Index of the parent, if it is in the snapshot.
    #[must_use]
    pub(crate) fn parent_of(&self, i: usize) -> Option<usize> {
        self.parent.get(i).copied().flatten()
    }

    /// Indices of the children of `i`.
    #[must_use]
    pub(crate) fn children_of(&self, i: usize) -> &[usize] {
        self.children.get(i).map_or(&[], Vec::as_slice)
    }

    /// Indices of every process that has children.
    pub(crate) fn parents(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.children.len()).filter(|&i| !self.children[i].is_empty())
    }

    fn matches(&self, i: usize, words: &[String], q: &Query) -> bool {
        let p = &self.snap.processes[i];
        if q.hide_kernel && p.is_kernel_thread() {
            return false;
        }
        if q.gpu_only && p.gpu.is_empty() {
            return false;
        }
        words.iter().all(|w| self.hay[i].contains(w.as_str()))
    }

    fn cmp(&self, sort: Option<Sort>, a: usize, b: usize) -> Ordering {
        let (pa, pb) = (&self.snap.processes[a], &self.snap.processes[b]);
        let by_pid = pa.pid.cmp(&pb.pid);
        let Some((col, asc)) = sort else { return by_pid };
        let o = match col {
            Col::Name | Col::User | Col::Unit | Col::Cgroup => {
                present_last(text_key(col, pa), text_key(col, pb), asc, |x, y| x.cmp(y))
            }
            _ => present_last(num_key(col, pa), num_key(col, pb), asc, f64::total_cmp),
        };
        o.then(by_pid)
    }

    /// The visible rows for `q`. `collapsed` lists the pids whose children are hidden in tree mode; a search
    /// expands everything so that matches are never hidden.
    #[must_use]
    pub(crate) fn rows(&self, q: &Query, collapsed: &HashSet<u32>) -> Vec<Row> {
        let words: Vec<String> = q.text.to_lowercase().split_whitespace().map(str::to_string).collect();
        let n = self.snap.processes.len();
        let matched: Vec<bool> = (0..n).map(|i| self.matches(i, &words, q)).collect();
        if !q.tree {
            let mut idx: Vec<usize> = (0..n).filter(|&i| matched[i]).collect();
            idx.sort_by(|&a, &b| self.cmp(q.sort, a, b));
            return idx
                .into_iter()
                .map(|idx| Row { idx, depth: 0, has_children: false, expanded: false, dim: false })
                .collect();
        }
        // A node is shown when it matches or something below it does.
        let mut shown = matched.clone();
        let order = self.preorder();
        for &i in order.iter().rev() {
            if shown[i]
                && let Some(p) = self.parent[i]
            {
                shown[p] = true;
            }
        }
        let searching = !words.is_empty() || q.gpu_only;
        let mut out = Vec::new();
        let mut roots: Vec<usize> = self.roots.iter().copied().filter(|&i| shown[i]).collect();
        roots.sort_by(|&a, &b| self.cmp(q.sort, a, b));
        // explicit stack of (index, depth); children are pushed in reverse so they pop in order
        let mut stack: Vec<(usize, u16)> = roots.into_iter().rev().map(|i| (i, 0)).collect();
        while let Some((i, depth)) = stack.pop() {
            let mut kids: Vec<usize> = self.children[i].iter().copied().filter(|&c| shown[c]).collect();
            let has_children = !kids.is_empty();
            let expanded = has_children && (searching || !collapsed.contains(&self.snap.processes[i].pid));
            out.push(Row { idx: i, depth, has_children, expanded, dim: !matched[i] });
            if expanded {
                kids.sort_by(|&a, &b| self.cmp(q.sort, a, b));
                let d = depth.saturating_add(1);
                stack.extend(kids.into_iter().rev().map(|c| (c, d)));
            }
        }
        out
    }

    /// Parents before children, over the whole forest.
    fn preorder(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.snap.processes.len());
        let mut stack: Vec<usize> = self.roots.iter().rev().copied().collect();
        while let Some(i) = stack.pop() {
            out.push(i);
            stack.extend(self.children[i].iter().rev().copied());
        }
        out
    }
}

/// Compares two optional keys so that a missing key sorts last in both directions.
fn present_last<T>(a: Option<T>, b: Option<T>, asc: bool, cmp: impl Fn(&T, &T) -> Ordering) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => {
            let o = cmp(&x, &y);
            if asc { o } else { o.reverse() }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Text that the search matches: pid, names, user, unit, cgroup and the whole command line.
fn haystack(p: &ProcessInfo) -> String {
    let mut s = format!("{} {} {}", p.pid, p.name, p.display_name());
    if let Some(u) = p.user.value() {
        s.push(' ');
        s.push_str(u);
    }
    if let Some(c) = p.cgroup.value() {
        s.push(' ');
        s.push_str(&c.path);
    }
    if let Some(a) = p.cmdline.value() {
        s.push(' ');
        s.push_str(&a.join(" "));
    }
    s.to_lowercase()
}

/// The string a text column sorts by, `None` when the reading is unavailable.
fn text_key(col: Col, p: &ProcessInfo) -> Option<String> {
    match col {
        Col::Name => Some(p.display_name().to_lowercase()),
        Col::User => p.user.value().map(|u| u.to_lowercase()),
        Col::Unit => p.unit().map(str::to_lowercase),
        Col::Cgroup => p.cgroup.value().map(|c| c.path.to_lowercase()),
        _ => None,
    }
}

/// GPU engine use summed over GPUs; `None` when no GPU reported a number.
#[must_use]
pub(crate) fn gpu_percent(p: &ProcessInfo) -> Option<f64> {
    let mut seen = false;
    let mut sum = 0.0;
    for g in &p.gpu {
        if let Some(v) = g.gpu_percent.value() {
            seen = true;
            sum += v;
        }
    }
    seen.then_some(sum)
}

/// Storage read plus write rate; `None` unless both are measured.
#[must_use]
pub(crate) fn disk_bps(p: &ProcessInfo) -> Option<f64> {
    Some(p.io_read_bps.value()? + p.io_write_bps.value()?)
}

/// The number a numeric column sorts by, `None` when it is unavailable for the row.
fn num_key(col: Col, p: &ProcessInfo) -> Option<f64> {
    match col {
        Col::Pid => Some(f64::from(p.pid)),
        Col::Cpu => p.cpu_percent.value().copied(),
        Col::Memory => Some(p.rss_bytes as f64),
        Col::Gpu => gpu_percent(p),
        Col::Vram => p.vram_bytes().map(|v| v as f64),
        Col::Disk => disk_bps(p),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::processes::provider::{DemoProcessProvider, ProcessProvider};
    use hypsicare_core::CancelToken;

    fn model(extra: usize) -> ProcModel {
        let feed = DemoProcessProvider::new().with_extra(extra).snapshot(&CancelToken::new()).expect("feed");
        ProcModel::new(feed.snapshot)
    }

    fn q() -> Query {
        Query { text: String::new(), tree: true, hide_kernel: false, gpu_only: false, sort: Some((Col::Cpu, false)) }
    }

    #[test]
    fn the_unfiltered_tree_shows_every_process_once_parents_first() {
        let m = model(0);
        let rows = m.rows(&q(), &HashSet::new());
        assert_eq!(rows.len(), m.procs().len());
        let mut seen = HashSet::new();
        for r in &rows {
            assert!(seen.insert(r.idx));
            if let Some(p) = m.parent_of(r.idx) {
                assert!(seen.contains(&p), "child before parent");
            }
        }
    }

    #[test]
    fn collapsing_a_parent_hides_its_descendants() {
        let m = model(0);
        let all = m.rows(&q(), &HashSet::new()).len();
        let browser = m.procs().iter().find(|p| p.display_name() == "demo-browser").expect("browser");
        let rows = m.rows(&q(), &HashSet::from([browser.pid]));
        assert!(rows.len() < all);
        let row = rows.iter().find(|r| m.procs()[r.idx].pid == browser.pid).expect("browser row");
        assert!(row.has_children && !row.expanded);
        assert!(rows.iter().all(|r| m.procs()[r.idx].display_name() != "demo-browser-tab"));
    }

    #[test]
    fn a_search_shows_matches_with_their_ancestors_dimmed_and_ignores_collapse() {
        let m = model(0);
        let browser = m.procs().iter().find(|p| p.display_name() == "demo-browser").expect("browser").pid;
        let mut query = q();
        query.text = "BROWSER-TAB".into();
        let rows = m.rows(&query, &HashSet::from([browser]));
        let names: Vec<String> = rows.iter().map(|r| m.procs()[r.idx].display_name()).collect();
        assert_eq!(names.iter().filter(|n| *n == "demo-browser-tab").count(), 6);
        assert!(names.iter().any(|n| n == "demo-browser"), "the parent is kept for context");
        let parent = rows.iter().find(|r| m.procs()[r.idx].display_name() == "demo-browser").expect("parent");
        assert!(parent.dim && parent.expanded);
        assert!(rows.iter().filter(|r| m.procs()[r.idx].display_name() == "demo-browser-tab").all(|r| !r.dim));
    }

    #[test]
    fn the_search_reaches_command_lines_users_units_and_pids() {
        let m = model(0);
        let mut query = q();
        query.tree = false;
        for (text, expect) in [
            ("--scene=forest", "demo-render-worker"),
            ("demodb", "demo-database"),
            ("demo-game.scope", "demo-game"),
            ("4242", "demo-compiler"),
        ] {
            query.text = text.into();
            let rows = m.rows(&query, &HashSet::new());
            assert!(rows.iter().any(|r| m.procs()[r.idx].display_name() == expect), "{text} should find {expect}");
        }
        query.text = "demo-compiler release".into();
        assert_eq!(m.rows(&query, &HashSet::new()).len(), 1, "all words must match");
        query.text = "no-such-thing-anywhere".into();
        assert!(m.rows(&query, &HashSet::new()).is_empty());
    }

    #[test]
    fn unavailable_values_sort_last_in_both_directions_never_as_zero() {
        let m = model(0);
        let mut query = q();
        query.tree = false;
        for asc in [true, false] {
            query.sort = Some((Col::Cpu, asc));
            let rows = m.rows(&query, &HashSet::new());
            let first_missing =
                rows.iter().position(|r| m.procs()[r.idx].cpu_percent.is_unavailable()).expect("a waiting row");
            assert!(rows[first_missing..].iter().all(|r| m.procs()[r.idx].cpu_percent.is_unavailable()), "asc={asc}");
            let vals: Vec<f64> =
                rows[..first_missing].iter().filter_map(|r| m.procs()[r.idx].cpu_percent.value().copied()).collect();
            assert!(vals.windows(2).all(|w| if asc { w[0] <= w[1] } else { w[0] >= w[1] }), "asc={asc}");
        }
        query.sort = Some((Col::Disk, false));
        let rows = m.rows(&query, &HashSet::new());
        let first_missing =
            rows.iter().position(|r| super::disk_bps(&m.procs()[r.idx]).is_none()).expect("rows without I/O");
        assert!(rows[first_missing..].iter().all(|r| super::disk_bps(&m.procs()[r.idx]).is_none()));
    }

    #[test]
    fn tree_sorting_orders_siblings() {
        let m = model(0);
        let rows = m.rows(&q(), &HashSet::new());
        let compiler = m.procs().iter().position(|p| p.display_name() == "demo-compiler").expect("compiler");
        let kids: Vec<f64> = rows
            .iter()
            .filter(|r| m.parent_of(r.idx) == Some(compiler))
            .filter_map(|r| m.procs()[r.idx].cpu_percent.value().copied())
            .collect();
        assert!(kids.len() >= 8);
        assert!(kids.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn kernel_thread_and_gpu_filters() {
        let m = model(0);
        let mut query = q();
        query.tree = false;
        query.hide_kernel = true;
        let rows = m.rows(&query, &HashSet::new());
        assert!(rows.iter().all(|r| !m.procs()[r.idx].is_kernel_thread()));
        assert!(rows.len() < m.procs().len());
        query.hide_kernel = false;
        query.gpu_only = true;
        let rows = m.rows(&query, &HashSet::new());
        assert!(!rows.is_empty() && rows.iter().all(|r| !m.procs()[r.idx].gpu.is_empty()));
    }

    #[test]
    fn a_parent_cycle_in_hostile_data_still_lists_each_process_once() {
        use hypsicare_collect::process::ProcessSnapshot;
        use hypsicare_core::Timestamp;
        let feed = DemoProcessProvider::new().snapshot(&CancelToken::new()).expect("feed");
        let mut procs: Vec<ProcessInfo> =
            feed.snapshot.processes.iter().filter(|p| p.pid == 4242 || p.pid == 4300).cloned().collect();
        for p in &mut procs {
            // 4242 -> parent 4300, 4300 -> parent 4242: a cycle.
            p.ppid = if p.pid == 4242 { 4300 } else { 4242 };
        }
        let m = ProcModel::new(Arc::new(ProcessSnapshot::new(Timestamp::new(0, 0), procs, 0)));
        let rows = m.rows(&q(), &HashSet::new());
        assert_eq!(rows.len(), 2);
        let mut uniq: Vec<usize> = rows.iter().map(|r| r.idx).collect();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), 2);
    }

    #[test]
    fn five_thousand_processes_build_quickly() {
        let m = model(5000);
        let t = std::time::Instant::now();
        let rows = m.rows(&q(), &HashSet::new());
        assert!(rows.len() > 5000);
        assert!(t.elapsed() < std::time::Duration::from_secs(1), "took {:?}", t.elapsed());
    }

    #[test]
    fn a_recycled_pid_is_not_the_same_process() {
        let m = model(0);
        let p = &m.procs()[3];
        assert!(m.find(p.pid, p.start_ticks).is_some());
        assert!(m.find(p.pid, p.start_ticks + 1).is_none());
    }
}
