//! Cheap repeated reads below `/proc/<pid>/`.
//!
//! A round of the process collector reads two small files of every process. On the real root this module does that
//! with one reused buffer, paths relative to an open `/proc`, and, for files read every round, a descriptor that
//! stays open: `pread` at offset 0 makes the kernel write the record anew, so nothing is ever cached, and a
//! descriptor of a process that is gone fails instead of showing whoever got its pid next. A fixture tree is read
//! through [`SysRoot`] and nothing is kept open.

use hypsicare_core::sysroot::MAX_READ_BYTES;
use hypsicare_core::{Missing, Reading, SysRoot};
use rustix::buffer::spare_capacity;
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::fmt::Write as _;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Room for one read; the records of `/proc/<pid>/` are smaller, long command lines grow the buffer.
const READ_ROOM: usize = 4096;
/// Most descriptors the collectors of this program keep open together (each holds about 4 KiB in the kernel).
const MAX_KEPT: usize = 2048;

/// Descriptors from here up are used for keeping when the limit allows it: the low numbers stay free for the rest of
/// the program, some of which (`select` in old libraries) cannot use any other.
const FIRST_KEPT: u64 = 1024;
/// The limit [`raise_open_file_limit`] asks for.
const WANTED_OPEN_FILES: u64 = 8192;

/// Descriptors kept open by every [`ProcFs`] of this program: the limit on open files is per program too.
static KEPT: AtomicUsize = AtomicUsize::new(0);

/// How many descriptors may be kept when the program may open `open_files` (`None`: any number), so that the rest of
/// the program never runs short: a quarter, or half of what is above [`FIRST_KEPT`].
fn keep_limit(open_files: Option<u64>) -> usize {
    let room = open_files.map(|n| (n / 4).max(n.saturating_sub(FIRST_KEPT) / 2));
    room.and_then(|n| usize::try_from(n).ok()).map_or(MAX_KEPT, |n| n.min(MAX_KEPT))
}

/// Raises the number of files this program may have open, within what the system allows it, and returns the limit now
/// in force (`None`: no limit).
///
/// The usual limit of a desktop program is 1024 files, a quarter of which the process collector may keep open; the
/// others it opens anew in every round, which costs about a third more. A program that samples processes should call
/// this once when it starts. It is not done by the collector because the limit belongs to the whole program.
///
/// The programs it starts inherit the raised limit, and nothing is done about that. The limit is usually kept low for
/// programs that use `select`, which cannot take a descriptor above 1023; one that opens so many files would have
/// failed at the old limit as well. Those that go through every possible descriptor have a few thousand to look at,
/// not the million of the hard limit. Lowering the limit around a start is no way out: other threads would be refused
/// new files meanwhile, because the kept ones are above it.
pub fn raise_open_file_limit() -> Option<u64> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    let wanted = limit.maximum.map_or(WANTED_OPEN_FILES, |hard| hard.min(WANTED_OPEN_FILES));
    if limit.current.is_some_and(|soft| soft < wanted) {
        // failing leaves the old limit, with which everything works too
        let _ = setrlimit(Resource::Nofile, Rlimit { current: Some(wanted), maximum: limit.maximum });
    }
    getrlimit(Resource::Nofile).current
}

/// A descriptor kept open between rounds and counted in [`KEPT`].
#[derive(Debug)]
pub(crate) struct KeptFd(OwnedFd);

impl KeptFd {
    /// Keeps `fd`, or closes it when `limit` descriptors are kept already.
    fn new(fd: OwnedFd, limit: usize) -> Option<Self> {
        KEPT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| (n < limit).then_some(n + 1)).ok()?;
        let high = rustix::io::fcntl_dupfd_cloexec(&fd, FIRST_KEPT as i32);
        Some(Self(high.unwrap_or(fd))) // fails when the limit is not above that
    }
}

impl Drop for KeptFd {
    fn drop(&mut self) {
        KEPT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Reader of `/proc/<pid>/<file>`.
#[derive(Debug)]
pub(crate) struct ProcFs {
    root: SysRoot,
    /// `/proc` on the real root, `None` on a fixture tree.
    proc: Option<OwnedFd>,
    /// `/proc` shows the pid namespace this program runs in, which is what `/proc/loadavg` speaks about.
    own_pids: bool,
    keep_limit: usize,
    path: String,
    buf: Vec<u8>,
}

fn open_in(dir: &OwnedFd, path: &str, flags: OFlags) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(dir, path, OFlags::RDONLY | OFlags::CLOEXEC | flags, Mode::empty())
}

impl ProcFs {
    pub(crate) fn new(root: &SysRoot) -> Self {
        let proc = root.is_real().then(|| {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            rustix::fs::open("/proc", flags, Mode::empty()).ok()
        });
        let own = root.read_link("/proc/self").into_value();
        Self {
            root: root.clone(),
            proc: proc.flatten(),
            own_pids: own.is_some_and(|p| p.to_str() == Some(&std::process::id().to_string())),
            keep_limit: 0,
            path: String::new(),
            buf: Vec::with_capacity(READ_ROOM),
        }
    }

    /// Call once per round: looks up how many descriptors may be kept now.
    pub(crate) fn begin_round(&mut self) {
        let open_files = || rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        self.keep_limit = if self.proc.is_some() { keep_limit(open_files()) } else { 0 };
    }

    /// Every pid listed in `/proc`, ascending, or `None` when it could not be listed.
    pub(crate) fn list_pids(&mut self) -> Option<Vec<u32>> {
        let mut pids = match self.list_raw() {
            Some(pids) => pids,
            // fixture tree, or the direct way failed
            None => {
                let names = self.root.list_dir("/proc").into_value()?;
                names.iter().filter_map(|n| parse_pid(n.as_bytes())).collect()
            }
        };
        pids.sort_unstable();
        Some(pids)
    }

    fn list_raw(&mut self) -> Option<Vec<u32>> {
        // a new description every time, because the position in a directory belongs to the description
        let dir = open_in(self.proc.as_ref()?, ".", OFlags::DIRECTORY).ok()?;
        self.buf.clear();
        self.buf.reserve(8 * READ_ROOM);
        let mut entries = rustix::fs::RawDir::new(dir, self.buf.spare_capacity_mut());
        let mut pids = Vec::with_capacity(1024);
        while let Some(entry) = entries.next() {
            pids.extend(parse_pid(entry.ok()?.file_name().to_bytes()));
        }
        Some(pids)
    }

    /// The pid the kernel handed out last (to a process or a thread), when that says which pids are new: pids are
    /// given out in ascending order until they wrap around.
    ///
    /// In a container, lxcfs mounts a file of its own over `/proc/loadavg`, and the pid in that one is not from the
    /// container: a file that is not part of `/proc` says nothing.
    pub(crate) fn last_pid(&mut self) -> Option<u32> {
        if !self.own_pids {
            return None;
        }
        let proc = self.proc.as_ref()?;
        let file = open_in(proc, "loadavg", OFlags::empty()).ok()?;
        if rustix::fs::fstat(&file).ok()?.st_dev != rustix::fs::fstat(proc).ok()?.st_dev {
            return None;
        }
        self.buf.clear();
        rustix::io::read(&file, spare_capacity(&mut self.buf)).ok()?;
        parse_pid(self.buf.trim_ascii_end().rsplit(|b| *b == b' ').next()?)
    }

    /// The whole of `/proc/<pid>/<file>`.
    pub(crate) fn read(&mut self, pid: u32, file: &str) -> Result<&[u8], Missing> {
        self.set_path(pid, file);
        if let Some(proc) = &self.proc {
            match open_in(proc, &self.path, OFlags::empty()).and_then(|fd| fill(&fd, &mut self.buf, true)) {
                Ok(()) if self.buf.len() as u64 <= MAX_READ_BYTES => return Ok(&self.buf),
                Err(e @ (Errno::NOENT | Errno::ACCESS)) => return Err(self.missing(e)),
                _ => {}
            }
        }
        self.read_slowly()
    }

    /// The one record of `/proc/<pid>/<file>`, read through the descriptor in `kept` when there is one, else opened
    /// (and then kept if there is room). The content is always as of now.
    pub(crate) fn read_record(&mut self, pid: u32, file: &str, kept: &mut Option<KeptFd>) -> Result<&[u8], Missing> {
        if let Some(fd) = kept {
            if fill(&fd.0, &mut self.buf, false).is_ok() && !self.buf.is_empty() {
                return Ok(&self.buf);
            }
            // The process is gone or the permission is: ask by name, the pid may belong to a new process.
            *kept = None;
        }
        self.set_path(pid, file);
        if let Some(proc) = &self.proc {
            match open_in(proc, &self.path, OFlags::empty()) {
                Ok(fd) => {
                    if fill(&fd, &mut self.buf, false).is_ok() && !self.buf.is_empty() {
                        *kept = KeptFd::new(fd, self.keep_limit);
                        return Ok(&self.buf);
                    }
                }
                Err(e @ (Errno::NOENT | Errno::ACCESS)) => return Err(self.missing(e)),
                Err(_) => {}
            }
        }
        self.read_slowly()
    }

    /// How many files the process has open, where the kernel says so without listing them (Linux 6.2 and later, real
    /// root). `None` also stands for zero, which older kernels report for every process.
    pub(crate) fn open_files(&mut self, pid: u32) -> Option<u64> {
        self.set_path(pid, "fd");
        let stat = rustix::fs::statat(self.proc.as_ref()?, &self.path, AtFlags::empty()).ok()?;
        u64::try_from(stat.st_size).ok().filter(|n| *n > 0)
    }

    /// The descriptors of a process that point below `prefix` (for example `/dev/dri/`), ascending.
    pub(crate) fn fds_below(&mut self, pid: u32, prefix: &str) -> Result<Vec<u32>, Missing> {
        self.set_path(pid, "fd");
        let mut found = match self.proc.as_ref().map(|proc| open_in(proc, &self.path, OFlags::DIRECTORY)) {
            Some(Ok(dir)) => self.links_below(&dir, prefix),
            Some(Err(e @ (Errno::NOENT | Errno::ACCESS))) => return Err(self.missing(e)),
            _ => {
                let dir = format!("/proc/{pid}/fd");
                let names = match self.root.list_dir(&dir) {
                    Reading::Value(names) => names,
                    Reading::Unavailable(m) => return Err(m),
                };
                let points_there = |n: &&String| {
                    self.root.read_link(format!("{dir}/{n}")).value().is_some_and(|t| t.starts_with(prefix))
                };
                names.iter().filter(points_there).filter_map(|n| parse_pid(n.as_bytes())).collect()
            }
        };
        found.sort_unstable();
        Ok(found)
    }

    /// Reads the links in an open `/proc/<pid>/fd`: far cheaper than walking the whole path for each.
    fn links_below(&mut self, dir: &OwnedFd, prefix: &str) -> Vec<u32> {
        self.buf.clear();
        self.buf.reserve(8 * READ_ROOM);
        let mut names = Vec::new();
        let mut entries = rustix::fs::RawDir::new(dir, self.buf.spare_capacity_mut());
        while let Some(Ok(entry)) = entries.next() {
            names.extend(parse_pid(entry.file_name().to_bytes()));
        }
        let mut target = [std::mem::MaybeUninit::<u8>::uninit(); 128]; // longer targets are cut, only the start counts
        names.retain(|fd| {
            self.path.clear();
            let _ = write!(self.path, "{fd}");
            let link = rustix::fs::readlinkat_raw(dir, &self.path, &mut target);
            link.is_ok_and(|(start, _)| start.starts_with(prefix.as_bytes()))
        });
        names
    }

    /// Through [`SysRoot`]: fixture trees, and anything unusual on the real root (it retries transient errors and
    /// words the rest).
    fn read_slowly(&mut self) -> Result<&[u8], Missing> {
        match self.root.read_bytes(format!("/proc/{}", self.path)) {
            Reading::Value(b) => {
                self.buf = b;
                Ok(&self.buf)
            }
            Reading::Unavailable(m) => Err(m),
        }
    }

    fn set_path(&mut self, pid: u32, file: &str) {
        self.path.clear();
        let _ = write!(self.path, "{pid}/{file}"); // writing to a String cannot fail
    }

    fn missing(&self, e: Errno) -> Missing {
        Missing::from_io(&e.into(), &format!("/proc/{}", self.path))
    }
}

/// Reads `fd` from the start into `buf`. The kernel hands out a one-record file whole when there is room for it, so
/// for those (`whole == false`) a read that leaves room is the last one.
fn fill(fd: &OwnedFd, buf: &mut Vec<u8>, whole: bool) -> Result<(), Errno> {
    buf.clear();
    buf.shrink_to(16 * READ_ROOM); // one huge command line must not stay allocated
    loop {
        if buf.capacity() - buf.len() < READ_ROOM {
            buf.reserve(READ_ROOM);
        }
        let (room, offset) = (buf.capacity() - buf.len(), buf.len() as u64);
        let n = match rustix::io::pread(fd, spare_capacity(buf), offset) {
            Err(Errno::INTR) => continue,
            other => other?,
        };
        if n == 0 || (!whole && n < room) || buf.len() as u64 > MAX_READ_BYTES {
            return Ok(());
        }
    }
}

/// A name that is a number (a pid, a descriptor).
fn parse_pid(name: &[u8]) -> Option<u32> {
    if name.iter().all(u8::is_ascii_digit) { std::str::from_utf8(name).ok()?.parse().ok() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Child;
    use hypsicare_core::Unavailable;

    #[test]
    fn a_kept_descriptor_reads_afresh_and_notices_the_exit() {
        let mut fs = ProcFs::new(&SysRoot::real());
        fs.keep_limit = usize::MAX; // whatever the tests running beside this one keep open
        let mut child = Child::sleeping();
        let mut kept = None;
        let first = fs.read_record(child.pid(), "stat", &mut kept).expect("stat").to_vec();
        assert!(first.starts_with(format!("{} (", child.pid()).as_bytes()));
        assert!(kept.is_some());
        let state = |line: &[u8]| line[line.iter().rposition(|b| *b == b')').expect("name") + 2];
        assert_ne!(state(&first), b'T');
        child.signal("STOP");
        let stopped = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            state(fs.read_record(child.pid(), "stat", &mut kept).expect("stat")) == b'T'
        });
        assert!(stopped, "the kernel writes the record anew for every read");
        child.end();
        let gone = fs.read_record(child.pid(), "stat", &mut kept).map(<[u8]>::to_vec);
        assert_eq!(gone.map_err(|m| m.kind), Err(Unavailable::NotPresent));
        assert!(kept.is_none());
    }

    #[test]
    fn some_open_files_are_always_left_to_the_program() {
        assert_eq!(keep_limit(Some(256)), 64);
        assert_eq!(keep_limit(Some(1024)), 256);
        assert_eq!(keep_limit(Some(4096)), 1536);
        assert_eq!(keep_limit(Some(1 << 20)), MAX_KEPT);
        assert_eq!(keep_limit(None), MAX_KEPT);
        // and none is kept when the limit is used up
        let file = std::fs::File::open("/proc/self/stat").expect("open");
        assert!(KeptFd::new(file.into(), 0).is_none());
    }

    #[test]
    fn direct_reads_agree_with_the_root_helpers() {
        let (mut fs, root) = (ProcFs::new(&SysRoot::real()), SysRoot::real());
        let me = std::process::id();
        assert!(fs.list_pids().is_some_and(|pids| pids.binary_search(&me).is_ok()));
        assert!(fs.last_pid().is_some());
        for file in ["cmdline", "cgroup"] {
            let direct = fs.read(me, file).expect("own file").to_vec();
            assert_eq!(Reading::Value(direct), root.read_bytes(format!("/proc/{me}/{file}")));
        }
        assert!(fs.read(me, "environ").is_ok_and(|e| !e.is_empty()));
        for (pid, file) in [(me, "no_such_file"), (u32::MAX, "stat")] {
            let direct = fs.read(pid, file).map(<[u8]>::to_vec);
            assert_eq!(direct.err().as_ref(), root.read_bytes(format!("/proc/{pid}/{file}")).missing_reason());
        }
    }

    #[test]
    fn a_loadavg_from_another_file_system_says_nothing_about_new_pids() {
        let mut fs = ProcFs::new(&SysRoot::real());
        assert!(fs.last_pid().is_some());
        // stands in for a container: the folder is on one file system and the file in it on another
        let dir = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink("/proc/loadavg", dir.path().join("loadavg")).expect("symlink");
        fs.proc = Some(std::fs::File::open(dir.path()).expect("open").into());
        assert_eq!(fs.last_pid(), None);
    }

    #[test]
    fn the_file_limit_is_never_lowered() {
        let before = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        let now = raise_open_file_limit();
        assert!(now.is_none_or(|now| before.current.is_some_and(|b| now >= b)));
        assert_eq!(rustix::process::getrlimit(rustix::process::Resource::Nofile).maximum, before.maximum);
        assert_eq!(raise_open_file_limit(), now, "a second call changes nothing");
    }
}
