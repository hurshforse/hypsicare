//! [`SysRoot`]: filesystem root prefix for `/proc`, `/sys`, `/run`, `/etc`, `/dev`, `/var/log`.
//!
//! Every collector reads kernel interfaces through a `SysRoot` so tests can point it at a
//! fixture tree (`tests/fixtures/<machine>/`) or a tempdir. All read helpers return
//! [`Reading`] and map I/O errors exactly as the contract says:
//! `NotFound` -> `NotPresent`, `PermissionDenied` -> `PermissionDenied`, anything else -> `Error`
//! (with the OS error text in the detail). Details always carry the *logical* path
//! (for example `/sys/class/hwmon/hwmon2/temp1_input`), never the fixture directory.

use crate::availability::{Missing, Reading, Unavailable};
use rustix::fs::{Mode, OFlags, ResolveFlags};
use std::ffi::OsString;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

/// Largest file `read_*` helpers will load (procfs/sysfs files are tiny; this is a guard).
pub const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

/// What one read of a procfs/sysfs file is given room for (those files are at most a page, with few exceptions).
const TYPICAL_READ_BYTES: usize = 4096;

/// A filesystem root under which absolute system paths are resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysRoot {
    root: PathBuf,
}

impl SysRoot {
    /// The real system root (`/`).
    #[must_use]
    pub fn real() -> Self {
        Self { root: PathBuf::from("/") }
    }

    /// A fixture or tempdir root: logical `/proc/stat` resolves to `<root>/proc/stat`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The prefix directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `true` when this is the real `/`.
    #[must_use]
    pub fn is_real(&self) -> bool {
        self.root == Path::new("/")
    }

    /// Resolves a logical absolute path (`"/sys/class/net"`) under the root. Leading slashes are
    /// stripped, `.` is dropped and `..` is resolved *lexically* (it pops the previous component and is
    /// clamped at the root), so a logical path can never name something outside the root.
    ///
    /// This is plain path arithmetic, for building fixtures and messages. Symlinks are **not**
    /// followed here, and the read helpers do not use this function: they hand the logical path to the
    /// kernel unchanged (so `link/..` means the parent of the link *target*, exactly as on a real system)
    /// and, on fixture roots, use `openat2(RESOLVE_IN_ROOT)`, so
    /// a symlink inside a fixture (even an absolute one such as `etc/resolv.conf -> /etc/hostname`)
    /// resolves inside the fixture and never reaches the host. To follow a relative link such as the
    /// sysfs `../../devices/...` ones, use [`SysRoot::resolve_link`], not `path` on the raw target.
    #[must_use]
    pub fn path(&self, logical: impl AsRef<Path>) -> PathBuf {
        self.root.join(normalize_logical(logical.as_ref()).strip_prefix("/").unwrap_or(Path::new("")))
    }

    /// Reads the symlink at `logical` and returns where it points as a normalised *logical* absolute
    /// path: a relative target is joined to the link's parent directory (so `../../devices/x` found in
    /// `/sys/class/block/sda` gives `/sys/devices/x`), an absolute target is taken as a logical path
    /// inside this root. The result can be passed straight to the other helpers.
    #[must_use]
    pub fn resolve_link(&self, logical: impl AsRef<Path>) -> Reading<PathBuf> {
        let logical = normalize_logical(logical.as_ref());
        self.read_link(&logical).map(|target| {
            if target.is_absolute() {
                normalize_logical(&target)
            } else {
                normalize_logical(&logical.parent().unwrap_or(Path::new("/")).join(target))
            }
        })
    }

    /// Opens a logical path with kernel semantics. On the real root this is an ordinary open; on any
    /// other root it is `openat2(RESOLVE_IN_ROOT)` relative to the root directory, which resolves
    /// symlinks (absolute ones included) and `..` as if the root were `/`, and can never leave it.
    fn open_fd(&self, logical: &Path, flags: OFlags) -> std::io::Result<OwnedFd> {
        let flags = flags | OFlags::CLOEXEC;
        let rel = logical.strip_prefix("/").unwrap_or(logical);
        if self.is_real() {
            return Ok(rustix::fs::open(Path::new("/").join(rel), flags, Mode::empty())?);
        }
        let root = rustix::fs::open(&self.root, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        let rel = if rel.as_os_str().is_empty() { Path::new(".") } else { rel };
        // openat2 answers EAGAIN when a rename or mount anywhere on the machine raced with its `..`
        // handling (man 2 openat2, RESOLVE_IN_ROOT); that says nothing about the path, so ask again.
        let mut attempt = 1;
        loop {
            match rustix::fs::openat2(&root, rel, flags, Mode::empty(), ResolveFlags::IN_ROOT) {
                Err(rustix::io::Errno::AGAIN) if attempt < OPENAT2_RACE_ATTEMPTS => {
                    attempt += 1;
                    std::thread::yield_now();
                }
                other => return Ok(other?),
            }
        }
    }

    /// `true` if the path exists (follows symlinks, inside the root).
    #[must_use]
    pub fn exists(&self, logical: impl AsRef<Path>) -> bool {
        self.open_fd(logical.as_ref(), OFlags::PATH).is_ok()
    }

    /// `true` if the path is a directory (follows symlinks, inside the root).
    #[must_use]
    pub fn is_dir(&self, logical: impl AsRef<Path>) -> bool {
        self.open_fd(logical.as_ref(), OFlags::PATH | OFlags::DIRECTORY).is_ok()
    }

    /// Reads a whole file as text. Invalid UTF-8 is replaced lossily (file content from the
    /// system is untrusted data, not a reason to fail). Files over [`MAX_READ_BYTES`] yield `Error`.
    #[must_use]
    pub fn read_to_string(&self, logical: impl AsRef<Path>) -> Reading<String> {
        let logical = logical.as_ref();
        self.read_bytes(logical).map(|b| match String::from_utf8(b) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        })
    }

    /// Reads a whole file as bytes (size-capped).
    #[must_use]
    pub fn read_bytes(&self, logical: impl AsRef<Path>) -> Reading<Vec<u8>> {
        let logical = logical.as_ref();
        let attempt = || -> std::io::Result<Vec<u8>> {
            let file = std::fs::File::from(self.open_fd(logical, OFlags::RDONLY)?);
            // Room for a whole procfs/sysfs file: an empty buffer would start with a tiny probe read.
            let mut buf = Vec::with_capacity(TYPICAL_READ_BYTES);
            file.take(MAX_READ_BYTES + 1).read_to_end(&mut buf)?;
            buf.shrink_to_fit(); // some callers keep the text
            Ok(buf)
        };
        match retry_transient(attempt) {
            Ok(buf) if buf.len() as u64 > MAX_READ_BYTES => {
                Reading::Unavailable(Missing::error(format!("{}: file too large", logical.display())))
            }
            Ok(buf) => Reading::Value(buf),
            Err(e) => Reading::Unavailable(Missing::from_io(&e, &logical.display().to_string())),
        }
    }

    /// Reads a file and trims surrounding whitespace (the usual form of a sysfs attribute).
    #[must_use]
    pub fn read_trimmed(&self, logical: impl AsRef<Path>) -> Reading<String> {
        self.read_to_string(logical).map(|s| s.trim().to_string())
    }

    /// Reads a decimal unsigned integer. Text that does not parse is `Error`, not zero.
    #[must_use]
    pub fn read_u64(&self, logical: impl AsRef<Path>) -> Reading<u64> {
        let logical = logical.as_ref();
        self.read_trimmed(logical).and_then(|s| {
            s.parse::<u64>().map_or_else(
                |_| {
                    Reading::missing_with(Unavailable::Error, format!("{}: not an unsigned integer", logical.display()))
                },
                Reading::Value,
            )
        })
    }

    /// Reads a decimal signed integer. Text that does not parse is `Error`, not zero.
    #[must_use]
    pub fn read_i64(&self, logical: impl AsRef<Path>) -> Reading<i64> {
        let logical = logical.as_ref();
        self.read_trimmed(logical).and_then(|s| {
            s.parse::<i64>().map_or_else(
                |_| Reading::missing_with(Unavailable::Error, format!("{}: not an integer", logical.display())),
                Reading::Value,
            )
        })
    }

    /// Lists entry names of a directory, sorted for determinism. Non-UTF-8 names are
    /// converted lossily.
    #[must_use]
    pub fn list_dir(&self, logical: impl AsRef<Path>) -> Reading<Vec<String>> {
        let logical = logical.as_ref();
        let attempt = || -> std::io::Result<Vec<String>> {
            let fd = self.open_fd(logical, OFlags::RDONLY | OFlags::DIRECTORY)?;
            let dir = rustix::fs::Dir::new(fd)?;
            let mut names = Vec::new();
            for entry in dir {
                let e = entry?;
                let name = e.file_name().to_bytes();
                if name != b"." && name != b".." {
                    names.push(String::from_utf8_lossy(name).into_owned());
                }
            }
            Ok(names)
        };
        let mut names = match retry_transient(attempt) {
            Ok(n) => n,
            Err(e) => return Reading::Unavailable(Missing::from_io(&e, &logical.display().to_string())),
        };
        names.sort();
        Reading::Value(names)
    }

    /// Reads a symlink target (the raw link text).
    #[must_use]
    pub fn read_link(&self, logical: impl AsRef<Path>) -> Reading<PathBuf> {
        let logical = logical.as_ref();
        let what = logical.display().to_string();
        let (Some(parent), Some(name)) = (logical.parent(), logical.file_name()) else {
            return Reading::Unavailable(Missing::error(format!("{what}: not a symlink")));
        };
        let result = retry_transient(|| {
            self.open_fd(parent, OFlags::PATH | OFlags::DIRECTORY)
                .and_then(|dir| Ok(rustix::fs::readlinkat(&dir, name, Vec::new())?))
        });
        match result {
            Ok(target) => Reading::Value(PathBuf::from(OsString::from_vec(target.into_bytes()))),
            Err(e) => Reading::Unavailable(Missing::from_io(&e, &what)),
        }
    }
}

/// How many times a read is attempted when the kernel answers `EINTR` or `EAGAIN`.
const TRANSIENT_ATTEMPTS: u32 = 5;
/// Attempts at an `openat2` that keeps losing a race against renames (each retry costs microseconds).
const OPENAT2_RACE_ATTEMPTS: u32 = 200;

/// Runs `op`, retrying a few times (with a short growing pause for `EAGAIN`) when it fails with
/// `EINTR` ([`std::io::ErrorKind::Interrupted`]) or `EAGAIN` ([`std::io::ErrorKind::WouldBlock`]).
/// Some sysfs/procfs attributes answer `EAGAIN` while a driver is busy. Any other error, and the last
/// transient error once the attempts are used up, is returned unchanged.
fn retry_transient<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    use std::io::ErrorKind;
    let mut attempt = 1;
    loop {
        match op() {
            Err(e)
                if attempt < TRANSIENT_ATTEMPTS
                    && matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) =>
            {
                if e.kind() == ErrorKind::WouldBlock {
                    std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt)));
                }
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// Lexically normalises a logical path to an absolute one: `.` dropped, `..` pops (clamped at `/`).
fn normalize_logical(p: &Path) -> PathBuf {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(n) => parts.push(n),
            Component::ParentDir => {
                parts.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    let mut out = PathBuf::from("/");
    out.extend(parts);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fixture() -> (tempfile::TempDir, SysRoot) {
        let d = tempfile::tempdir().unwrap();
        let r = SysRoot::new(d.path());
        (d, r)
    }

    fn put(root: &SysRoot, logical: &str, text: &str) {
        let p = root.path(logical);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn existence_does_not_flip_while_directories_are_renamed_elsewhere() {
        // openat2(RESOLVE_IN_ROOT) fails with EAGAIN when a rename races with it; a stable path must still exist
        let (dir, root) = fixture();
        std::fs::create_dir_all(dir.path().join("stable/inner")).expect("mkdir");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let movers: Vec<_> = (0..4)
            .map(|n| {
                let (base, stop) = (dir.path().join(format!("m{n}")), stop.clone());
                std::fs::create_dir_all(base.join("a")).expect("mkdir");
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        let _ = std::fs::rename(base.join("a"), base.join("b"));
                        let _ = std::fs::rename(base.join("b"), base.join("a"));
                        std::thread::sleep(std::time::Duration::from_micros(200));
                    }
                })
            })
            .collect();
        let mut missed = 0;
        for _ in 0..20_000 {
            if !root.exists("/stable/inner/../inner") {
                missed += 1;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for m in movers {
            m.join().expect("mover");
        }
        assert_eq!(missed, 0, "an existing path was reported missing");
    }

    #[test]
    fn transient_errors_are_retried_a_few_times() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::Interrupted, ErrorKind::WouldBlock] {
            let mut calls = 0;
            let r = retry_transient(|| {
                calls += 1;
                if calls < 3 { Err(Error::from(kind)) } else { Ok(calls) }
            });
            assert_eq!(r.unwrap(), 3, "{kind:?}");
        }
        // Persistent EAGAIN gives up after a bounded number of attempts and reports it.
        let mut calls = 0;
        let r: std::io::Result<()> = retry_transient(|| {
            calls += 1;
            Err(Error::from(ErrorKind::WouldBlock))
        });
        assert_eq!(r.unwrap_err().kind(), ErrorKind::WouldBlock);
        assert_eq!(calls, TRANSIENT_ATTEMPTS);
        // Other errors are not retried.
        let mut calls = 0;
        let r: std::io::Result<()> = retry_transient(|| {
            calls += 1;
            Err(Error::from(ErrorKind::PermissionDenied))
        });
        assert_eq!(r.unwrap_err().kind(), ErrorKind::PermissionDenied);
        assert_eq!(calls, 1);
    }

    #[test]
    fn path_cannot_escape() {
        let (d, r) = fixture();
        assert_eq!(r.path("/proc/stat"), d.path().join("proc/stat"));
        assert_eq!(r.path("/../../etc/passwd"), d.path().join("etc/passwd"));
        assert_eq!(r.path("proc/./stat"), d.path().join("proc/stat"));
        // `..` is resolved lexically and clamped at the root, never dropped.
        assert_eq!(r.path("/sys/class/block/sda/../../devices/x"), d.path().join("sys/class/devices/x"));
        assert_eq!(r.path("/a/b/../../../../c"), d.path().join("c"));
        assert!(SysRoot::real().is_real());
        assert!(!r.is_real());
    }

    #[test]
    fn reads_and_parses() {
        let (_d, r) = fixture();
        put(&r, "/sys/a/value", " 42\n");
        put(&r, "/sys/a/neg", "-7\n");
        put(&r, "/sys/a/text", "hello world \n");
        assert_eq!(r.read_u64("/sys/a/value"), Reading::Value(42));
        assert_eq!(r.read_i64("/sys/a/neg"), Reading::Value(-7));
        assert_eq!(r.read_trimmed("/sys/a/text"), Reading::Value("hello world".into()));
        assert_eq!(r.read_to_string("/sys/a/text"), Reading::Value("hello world \n".into()));
    }

    #[test]
    fn missing_file_is_not_present_with_logical_path() {
        let (_d, r) = fixture();
        let m = r.read_u64("/sys/nope").missing_reason().cloned().unwrap();
        assert_eq!(m.kind, Unavailable::NotPresent);
        assert_eq!(m.detail, "/sys/nope");
    }

    #[test]
    fn unparsable_is_error_not_zero() {
        let (_d, r) = fixture();
        put(&r, "/sys/a/bad", "max\n");
        put(&r, "/sys/a/neg", "-1\n");
        assert_eq!(r.read_u64("/sys/a/bad").missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        assert_eq!(r.read_u64("/sys/a/neg").missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    }

    #[test]
    fn permission_denied_maps() {
        let (_d, r) = fixture();
        put(&r, "/sys/a/secret", "1\n");
        let p = r.path("/sys/a/secret");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
        let expected = if std::fs::File::open(&p).is_err() {
            Unavailable::PermissionDenied
        } else {
            // Running as root: mode bits are bypassed, so the read really succeeds.
            assert_eq!(r.read_u64("/sys/a/secret"), Reading::Value(1));
            // The mapping itself is still asserted, on a synthetic error.
            let m = Missing::from_io(&std::io::Error::from(std::io::ErrorKind::PermissionDenied), "/sys/a/secret");
            assert_eq!(m.kind, Unavailable::PermissionDenied);
            return;
        };
        assert_eq!(r.read_u64("/sys/a/secret").missing_reason().map(|m| m.kind), Some(expected));
    }

    #[test]
    fn other_errors_map_to_error_with_detail() {
        let (_d, r) = fixture();
        put(&r, "/sys/a/file", "x");
        // Reading a directory as a file is neither NotFound nor PermissionDenied.
        let m = r.read_to_string("/sys/a").missing_reason().cloned().unwrap();
        assert_eq!(m.kind, Unavailable::Error);
        assert!(m.detail.starts_with("/sys/a"));
        // A path through a regular file hits ENOTDIR, also `Error`.
        let m = r.read_to_string("/sys/a/file/child").missing_reason().cloned().unwrap();
        assert_eq!(m.kind, Unavailable::Error, "ENOTDIR is an unexpected shape, not absence: {m}");
    }

    #[test]
    fn list_dir_sorted_and_errors() {
        let (_d, r) = fixture();
        put(&r, "/sys/class/net/b/x", "");
        put(&r, "/sys/class/net/a/x", "");
        assert_eq!(r.list_dir("/sys/class/net"), Reading::Value(vec!["a".into(), "b".into()]));
        assert_eq!(r.list_dir("/sys/class/missing").missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        assert!(r.is_dir("/sys/class/net"));
        assert!(r.exists("/sys/class/net/a/x"));
    }

    #[test]
    fn invalid_utf8_is_lossy_not_fatal() {
        let (_d, r) = fixture();
        let p = r.path("/proc/x/cmdline");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, [b'a', 0xff, b'b']).unwrap();
        assert_eq!(r.read_to_string("/proc/x/cmdline"), Reading::Value("a\u{fffd}b".into()));
    }

    #[test]
    fn read_link_works() {
        let (_d, r) = fixture();
        let p = r.path("/sys/class/block/sda");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../../devices/x", &p).unwrap();
        assert_eq!(r.read_link("/sys/class/block/sda"), Reading::Value(PathBuf::from("../../devices/x")));
        assert!(r.read_link("/sys/class/block/none").is_unavailable());
    }

    #[test]
    fn dot_dot_after_a_symlink_has_kernel_semantics() {
        let (_d, r) = fixture();
        put(&r, "/real/inner/leaf", "in\n");
        put(&r, "/real/marker", "up\n");
        std::os::unix::fs::symlink("real/inner", r.path("/lnk")).unwrap();
        // `lnk/..` is the parent of the link target (`/real`), not of the link (`/`).
        assert_eq!(r.read_trimmed("/lnk/../marker"), Reading::Value("up".into()));
        assert_eq!(r.read_trimmed("/lnk/leaf"), Reading::Value("in".into()));
        // ... and it cannot climb out of the fixture.
        assert!(!r.exists("/../../../../../../etc/passwd"));
    }

    #[test]
    fn relative_sysfs_links_resolve_against_the_link_parent() {
        let (_d, r) = fixture();
        put(&r, "/sys/devices/pci0000:00/block/sda/size", "123\n");
        let link = r.path("/sys/class/block/sda");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../../devices/pci0000:00/block/sda", &link).unwrap();
        let target = r.resolve_link("/sys/class/block/sda");
        assert_eq!(target, Reading::Value(PathBuf::from("/sys/devices/pci0000:00/block/sda")));
        let t = target.into_value().unwrap();
        assert_eq!(r.read_u64(t.join("size")), Reading::Value(123));
        // Reading through the link itself (kernel-style resolution inside the root) agrees.
        assert_eq!(r.read_u64("/sys/class/block/sda/size"), Reading::Value(123));
        assert!(r.is_dir("/sys/class/block/sda"));
        assert!(r.resolve_link("/sys/class/block/missing").is_unavailable());
        assert!(r.resolve_link("/sys/devices/pci0000:00/block/sda/size").is_unavailable(), "not a link");
    }

    #[test]
    fn absolute_symlinks_in_a_fixture_stay_inside_the_fixture() {
        let (_d, r) = fixture();
        // `/etc/passwd` exists on the host but not in the fixture.
        let link = r.path("/etc/resolv.conf");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
        let m = r.read_trimmed("/etc/resolv.conf");
        assert_eq!(m.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent), "{m:?}");
        assert!(!r.exists("/etc/resolv.conf"));
        // Once the fixture provides the target, the link resolves to the fixture's copy.
        put(&r, "/etc/passwd", "fixture-passwd\n");
        assert_eq!(r.read_trimmed("/etc/resolv.conf"), Reading::Value("fixture-passwd".into()));
        // A relative link that climbs above the root is clamped at the root, not at the host.
        std::os::unix::fs::symlink("../../../../../../../etc/passwd", r.path("/etc/escape")).unwrap();
        assert_eq!(r.read_trimmed("/etc/escape"), Reading::Value("fixture-passwd".into()));
        // A directory link to an absolute host path stays inside too.
        std::os::unix::fs::symlink("/", r.path("/hostroot")).unwrap();
        assert_eq!(r.read_trimmed("/hostroot/etc/passwd"), Reading::Value("fixture-passwd".into()));
        assert!(r.list_dir("/hostroot").value().is_some_and(|v| v.contains(&"etc".to_string())));
        assert!(!r.list_dir("/hostroot").value().is_some_and(|v| v.contains(&"usr".to_string())));
    }
}
