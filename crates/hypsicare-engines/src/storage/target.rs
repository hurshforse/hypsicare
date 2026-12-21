//! Read-only access to a file or block device, with aligned buffers and `O_DIRECT` when possible.
//!
//! This is the *only* way the storage read engines touch a target: the descriptor is opened
//! `O_RDONLY` (checked again with `fcntl(F_GETFL)` after opening) and the type exposes no write
//! operation. Opening a device normally needs privileges; the resulting `PermissionDenied` is
//! surfaced, never worked around.

use hypsicare_core::{Missing, Reading};
use rustix::fs::{FileType, Mode, OFlags, SeekFrom};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

/// Alignment used for direct I/O buffers, offsets and lengths.
pub const ALIGN: usize = 4096;

/// Why a target could not be opened.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenError {
    /// The target cannot be used (missing, permission denied, wrong type): the test is `Unsupported`.
    Unsupported(Missing),
    /// Unexpected failure: the test is `Failed`.
    Failed(String),
}

/// A heap buffer whose usable slice starts at a 4096-byte boundary.
#[derive(Debug)]
pub struct AlignedBuf {
    raw: Vec<u8>,
    off: usize,
    len: usize,
}

impl AlignedBuf {
    /// Allocates `len` zeroed bytes (rounded up to a multiple of [`ALIGN`]) at an aligned address.
    ///
    /// # Errors
    /// Allocation failure text.
    pub fn new(len: usize) -> Result<Self, String> {
        let len = len.div_ceil(ALIGN).max(1) * ALIGN;
        let raw = crate::common::try_vec(len + ALIGN, 0u8)?;
        let off = raw.as_ptr().align_offset(ALIGN);
        Ok(Self { raw, off, len })
    }

    /// The aligned slice.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.raw[self.off..self.off + self.len]
    }

    /// The aligned slice (shared).
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.raw[self.off..self.off + self.len]
    }

    /// Usable length.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Always `false` (the buffer has at least one block).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// An open read-only target.
#[derive(Debug)]
pub struct ReadOnlyTarget {
    fd: OwnedFd,
    path: PathBuf,
    size: u64,
    direct: bool,
    block_device: bool,
}

impl ReadOnlyTarget {
    /// Opens `path` read-only. With `want_direct` it first tries `O_DIRECT`; when that is refused
    /// (`EINVAL`, typical for tmpfs) it falls back to buffered reads and says so in the returned notes.
    ///
    /// # Errors
    /// [`OpenError::Unsupported`] for permission problems, missing files and unsuitable file types.
    pub fn open(path: &Path, want_direct: bool) -> Result<(Self, Vec<String>), OpenError> {
        let map_errno = |e: rustix::io::Errno, what: &str| {
            let io_err = io::Error::from(e);
            let m = Missing::from_io(&io_err, &path.display().to_string());
            match m.kind {
                hypsicare_core::Unavailable::PermissionDenied => {
                    OpenError::Unsupported(Missing::permission_denied(format!(
                        "cannot open {} read-only: permission denied (block devices normally need elevated privileges; Hypsicare never escalates)",
                        path.display()
                    )))
                }
                hypsicare_core::Unavailable::NotPresent => OpenError::Unsupported(m),
                _ => OpenError::Failed(format!("{what} {} failed: {io_err}", path.display())),
            }
        };
        // The type is checked BEFORE anything is opened: opening a FIFO blocks until a writer
        // appears (cancellation could not interrupt it) and opening a character device can have
        // side effects (tape rewind, modem lines, an armed watchdog).
        let before = rustix::fs::stat(path).map_err(|e| map_errno(e, "stat"))?;
        let ft = FileType::from_raw_mode(before.st_mode);
        let block_device = ft == FileType::BlockDevice;
        if ft != FileType::RegularFile && !block_device {
            return Err(OpenError::Unsupported(Missing::unsupported(format!(
                "{} is neither a regular file nor a block device",
                path.display()
            ))));
        }
        let mut notes = Vec::new();
        // O_NONBLOCK is harmless for regular files and block devices, and guarantees the open can
        // never hang even if the path is swapped for a FIFO after the check above.
        let base = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        let mut direct = false;
        let fd = if want_direct {
            match rustix::fs::open(path, base | OFlags::DIRECT, Mode::empty()) {
                Ok(fd) => {
                    direct = true;
                    Ok(fd)
                }
                Err(e) if e == rustix::io::Errno::INVAL => {
                    notes.push(
                        "O_DIRECT is not supported here (EINVAL); using buffered reads with posix_fadvise(DONTNEED) \
                         between reads, so throughput numbers may include page-cache effects"
                            .to_owned(),
                    );
                    rustix::fs::open(path, base, Mode::empty())
                }
                Err(e) => Err(e),
            }
        } else {
            rustix::fs::open(path, base, Mode::empty())
        };
        let fd = fd.map_err(|e| map_errno(e, "open"))?;
        let st = rustix::fs::fstat(&fd).map_err(|e| OpenError::Failed(format!("fstat failed: {e}")))?;
        if (st.st_dev, st.st_ino) != (before.st_dev, before.st_ino) || FileType::from_raw_mode(st.st_mode) != ft {
            return Err(OpenError::Failed(format!("{} changed while it was being opened", path.display())));
        }
        let size = rustix::fs::seek(&fd, SeekFrom::End(0))
            .map_err(|e| OpenError::Failed(format!("cannot determine size: {e}")))?;
        let t = Self { fd, path: path.to_owned(), size, direct, block_device };
        if !t.is_read_only() {
            return Err(OpenError::Failed("internal error: descriptor is not read-only".to_owned()));
        }
        Ok((t, notes))
    }

    /// `true` when the kernel reports the access mode of the descriptor as `O_RDONLY`.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        rustix::fs::fcntl_getfl(&self.fd).is_ok_and(|f| (f & OFlags::ACCMODE) == OFlags::RDONLY)
    }

    /// Size in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// `true` when `O_DIRECT` is in effect.
    #[must_use]
    pub fn is_direct(&self) -> bool {
        self.direct
    }

    /// `true` when the target is a block device.
    #[must_use]
    pub fn is_block_device(&self) -> bool {
        self.block_device
    }

    /// The path this target was opened from.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads up to `buf.len()` bytes at `offset`, retrying on `EINTR` and short reads, stopping at EOF.
    /// Returns the number of bytes read (less than `buf.len()` only at end of file).
    ///
    /// # Errors
    /// The I/O error of the failing `pread`.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            match rustix::io::pread(&self.fd, &mut buf[done..], offset + done as u64) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(io::Error::from(e)),
            }
        }
        Ok(done)
    }

    /// Whether the pages of a range are still in the page cache, checked without any device I/O
    /// (`preadv2` with `RWF_NOWAIT`, which fails with `EAGAIN` instead of reading from the device).
    /// A handful of pages spread over the range are probed; one resident page makes the range
    /// [`Residency::Resident`]. Under `O_DIRECT` the cache is bypassed, so the answer is `Evicted`.
    #[must_use]
    pub fn residency(&self, offset: u64, len: u64) -> Residency {
        if self.direct {
            return Residency::Evicted;
        }
        let len = len.min(self.size.saturating_sub(offset));
        if len == 0 {
            return Residency::Evicted;
        }
        const PROBES: u64 = 16;
        let pages = len.div_ceil(4096);
        let mut unknown = false;
        for k in 0..PROBES.min(pages) {
            // Spread over the range, always including the first and last page.
            let page = if PROBES >= pages { k } else { k * (pages - 1) / (PROBES - 1) };
            let pos = offset + page * 4096;
            let mut byte = [0u8; 1];
            let mut iov = [io::IoSliceMut::new(&mut byte)];
            match rustix::io::preadv2(&self.fd, &mut iov, pos, rustix::io::ReadWriteFlags::NOWAIT) {
                Ok(_) => return Residency::Resident,
                Err(rustix::io::Errno::AGAIN) => {}
                Err(_) => unknown = true,
            }
        }
        if unknown { Residency::Unknown } else { Residency::Evicted }
    }

    /// Asks the kernel to drop cached pages of a range so the next read hits the device (a no-op
    /// effect under `O_DIRECT`).
    pub fn drop_cache(&self, offset: u64, len: u64) {
        let _ = rustix::fs::fadvise(&self.fd, offset, std::num::NonZeroU64::new(len), rustix::fs::Advice::DontNeed);
    }
}

/// Whether a range of a buffered target is in the page cache (see [`ReadOnlyTarget::residency`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Residency {
    /// None of the probed pages is cached: the next read has to go to the device.
    Evicted,
    /// At least one probed page is cached (dirty or mapped pages are never dropped by `DONTNEED`).
    Resident,
    /// The kernel or filesystem cannot answer (`RWF_NOWAIT` unsupported), so eviction is unproven.
    Unknown,
}

/// Lower-case hex of the first `n` bytes of `bytes`, with an ellipsis when longer.
#[must_use]
pub fn hex_prefix(bytes: &[u8], n: usize) -> String {
    let mut s = crate::hash::hex(&bytes[..bytes.len().min(n)]);
    if bytes.len() > n {
        s.push('…');
    }
    s
}

/// Nearest-rank percentile of a sorted slice (`p` in 0..=100); `None` for an empty slice.
#[must_use]
pub fn percentile(sorted: &[u64], p: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted.get(rank - 1).copied().or_else(|| sorted.last().copied())
}

/// Converts a missing-open result into text for notes.
#[must_use]
pub fn describe(r: &Reading<u64>) -> String {
    match r {
        Reading::Value(v) => v.to_string(),
        Reading::Unavailable(m) => format!("unavailable ({})", m.detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::Unavailable;

    #[test]
    fn aligned_buffer_is_aligned() {
        for len in [1usize, 4096, 5000, 1 << 20] {
            let mut b = AlignedBuf::new(len).unwrap();
            assert_eq!(b.as_mut_slice().as_ptr() as usize % ALIGN, 0);
            assert_eq!(b.len() % ALIGN, 0);
            assert!(b.len() >= len);
        }
    }

    #[test]
    fn opens_read_only_and_reads_with_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.bin");
        std::fs::write(&p, (0..10_000u32).flat_map(u32::to_le_bytes).collect::<Vec<u8>>()).unwrap();
        let (t, notes) = ReadOnlyTarget::open(&p, true).unwrap();
        assert!(t.is_read_only());
        assert_eq!(t.size(), 40_000);
        assert!(!t.is_block_device());
        // Either direct I/O works on this filesystem, or the fallback is announced; never silent.
        assert!(t.is_direct() || notes.iter().any(|n| n.contains("O_DIRECT")), "{notes:?}");
        let mut b = AlignedBuf::new(8192).unwrap();
        let n = t.read_at(b.as_mut_slice(), 0).unwrap();
        assert_eq!(n, 8192);
        assert_eq!(&b.as_slice()[4..8], &1u32.to_le_bytes());
        // Last partial block returns the short tail.
        let n = t.read_at(b.as_mut_slice(), 36_864).unwrap();
        assert_eq!(n, 40_000 - 36_864);
        let (t2, _) = ReadOnlyTarget::open(&p, false).unwrap();
        assert!(!t2.is_direct() && t2.is_read_only());
        t2.drop_cache(0, 4096);
    }

    #[test]
    fn rejects_directories_missing_and_unreadable_targets() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            matches!(ReadOnlyTarget::open(&dir.path().join("nope"), false), Err(OpenError::Unsupported(m)) if m.kind == Unavailable::NotPresent)
        );
        assert!(matches!(
            ReadOnlyTarget::open(dir.path(), false),
            Err(OpenError::Unsupported(_) | OpenError::Failed(_))
        ));
        // A character device is refused by type.
        match ReadOnlyTarget::open(Path::new("/dev/null"), false) {
            Err(OpenError::Unsupported(m)) => assert!(m.detail.contains("neither")),
            other => panic!("{other:?}"),
        }
    }

    /// Regression: the open used to block forever on a FIFO (cancellation could not interrupt it) and
    /// opened character devices before refusing them. Runs in a thread so a regression fails fast
    /// instead of hanging the suite.
    #[test]
    fn fifos_and_devices_are_refused_by_type_before_any_open() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        rustix::fs::mknodat(rustix::fs::CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let p2 = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(ReadOnlyTarget::open(&p2, true).map(|_| ()));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(Err(OpenError::Unsupported(m))) => assert!(m.detail.contains("neither"), "{}", m.detail),
            Ok(other) => panic!("{other:?}"),
            Err(_) => panic!("opening a FIFO blocked: the type must be checked before opening"),
        }
    }

    /// Needs real devices, so it is not part of the routine run (architecture rule 9).
    #[test]
    #[ignore = "opens real block devices; set HYPSICARE_HW_TESTS=1"]
    fn real_block_device_without_privilege_is_reported_not_escalated() {
        if std::env::var("HYPSICARE_HW_TESTS").as_deref() != Ok("1") {
            return;
        }
        // Unprivileged opens of a block device are denied; a privileged developer run may succeed,
        // in which case it is still opened read-only.
        let Ok(rd) = std::fs::read_dir("/sys/block") else { return };
        for e in rd.flatten().take(3) {
            let dev = Path::new("/dev").join(e.file_name());
            match ReadOnlyTarget::open(&dev, false) {
                Ok((t, _)) => assert!(t.is_read_only()),
                Err(OpenError::Unsupported(m)) => {
                    assert!(matches!(
                        m.kind,
                        Unavailable::PermissionDenied | Unavailable::NotPresent | Unavailable::Unsupported
                    ));
                }
                Err(OpenError::Failed(_)) => {}
            }
        }
    }

    #[test]
    fn percentiles() {
        let v: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&v, 50.0), Some(50));
        assert_eq!(percentile(&v, 99.0), Some(99));
        assert_eq!(percentile(&v, 100.0), Some(100));
        assert_eq!(percentile(&v, 0.0), Some(1));
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(hex_prefix(&[1, 2, 3], 2), "0102…");
        assert_eq!(describe(&Reading::new(5)), "5");
    }

    proptest::proptest! {
        #[test]
        fn percentile_is_monotonic_and_a_member(mut v in proptest::collection::vec(0u64..1_000_000, 1..200), p in 0.0f64..100.0, q in 0.0f64..100.0) {
            v.sort_unstable();
            let (lo, hi) = if p <= q { (p, q) } else { (q, p) };
            let (a, b) = (percentile(&v, lo).unwrap(), percentile(&v, hi).unwrap());
            proptest::prop_assert!(a <= b);
            proptest::prop_assert!(v.contains(&a) && v.contains(&b));
        }
    }
}
