//! File-system seams for the writer: small traits so tests can inject `ENOSPC` and fake free space.
//!
//! Readers use `std::fs` directly (they are read-only and have nothing to inject).

use rustix::fs::OFlags;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// An append-only segment file.
pub trait SegmentFile: Send {
    /// Appends `buf` (the whole of it, or an error).
    ///
    /// # Errors
    /// Any write error. After an error the file may hold a partial write; the caller truncates.
    fn append(&mut self, buf: &[u8]) -> io::Result<()>;
    /// `fdatasync`.
    ///
    /// # Errors
    /// Any sync error.
    fn sync_data(&mut self) -> io::Result<()>;
    /// Cuts the file to `len` bytes.
    ///
    /// # Errors
    /// Any truncate error.
    fn truncate(&mut self, len: u64) -> io::Result<()>;
    /// Current length as the file system reports it.
    ///
    /// # Errors
    /// Any metadata error.
    fn len(&self) -> io::Result<u64>;
    /// `true` when the file is empty.
    ///
    /// # Errors
    /// Any metadata error.
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
}

/// Everything the writer needs from the file system.
pub trait StoreIo: Send + Sync + std::fmt::Debug {
    /// Creates a new segment file exclusively (it must not exist).
    ///
    /// # Errors
    /// Any create error.
    fn create_segment(&self, path: &Path) -> io::Result<Box<dyn SegmentFile>>;
    /// Opens an existing segment for appending.
    ///
    /// # Errors
    /// Any open error.
    fn open_segment(&self, path: &Path) -> io::Result<Box<dyn SegmentFile>>;
    /// `fsync` of a directory (makes created/renamed entries durable).
    ///
    /// # Errors
    /// Any sync error.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;
    /// Atomically replaces `path` with `bytes` (temp file in the same directory + rename).
    ///
    /// # Errors
    /// Any write or rename error; the previous content stays intact.
    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// Bytes available to unprivileged writers on the file system holding `dir`.
    ///
    /// # Errors
    /// Any `statvfs` error.
    fn free_bytes(&self, dir: &Path) -> io::Result<u64>;
}

/// The real file system.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealIo;

struct RealSegment {
    file: File,
}

impl SegmentFile for RealSegment {
    fn append(&mut self, buf: &[u8]) -> io::Result<()> {
        self.file.write_all(buf)
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

fn nofollow() -> i32 {
    OFlags::NOFOLLOW.bits() as i32
}

/// Opens a file read-only without following a final symlink.
pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(nofollow()).open(path)
}

impl StoreIo for RealIo {
    fn create_segment(&self, path: &Path) -> io::Result<Box<dyn SegmentFile>> {
        let file = OpenOptions::new().append(true).create_new(true).mode(0o600).custom_flags(nofollow()).open(path)?;
        Ok(Box::new(RealSegment { file }))
    }

    fn open_segment(&self, path: &Path) -> io::Result<Box<dyn SegmentFile>> {
        let file = OpenOptions::new().append(true).custom_flags(nofollow()).open(path)?;
        Ok(Box::new(RealSegment { file }))
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }

    fn write_atomic(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let tmp = path.with_file_name(format!(".{name}.tmp"));
        let result = (|| {
            let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
            f.write_all(bytes)?;
            f.sync_data()?;
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn free_bytes(&self, dir: &Path) -> io::Result<u64> {
        let st = rustix::fs::statvfs(dir)?;
        Ok(st.f_bavail.saturating_mul(st.f_frsize))
    }
}

/// Fault-injecting I/O for tests of the store and of its callers.
pub mod testing {
    use super::{RealIo, SegmentFile, StoreIo};
    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// Shared knobs of a [`LimitedIo`]; clone the handle to change behaviour while a writer runs.
    #[derive(Debug, Clone)]
    pub struct Limits {
        budget: Arc<AtomicU64>,
        free: Arc<AtomicU64>,
        fail_sync: Arc<AtomicBool>,
    }

    impl Limits {
        /// Sets the number of bytes the "disk" still accepts (writes beyond it fail with `ENOSPC`
        /// after writing what fits, like a real full disk).
        pub fn set_budget(&self, bytes: u64) {
            self.budget.store(bytes, Ordering::SeqCst);
        }
        /// Remaining budget.
        #[must_use]
        pub fn budget(&self) -> u64 {
            self.budget.load(Ordering::SeqCst)
        }
        /// Sets what `free_bytes` reports (independent of the budget).
        pub fn set_free(&self, bytes: u64) {
            self.free.store(bytes, Ordering::SeqCst);
        }
        /// Makes `fdatasync` fail (or work again).
        pub fn set_fail_sync(&self, fail: bool) {
            self.fail_sync.store(fail, Ordering::SeqCst);
        }
    }

    /// Real files behind a byte budget and a fake free-space figure.
    #[derive(Debug)]
    pub struct LimitedIo {
        inner: RealIo,
        limits: Limits,
    }

    impl LimitedIo {
        /// Creates the I/O layer and the handle controlling it. Starts with unlimited budget and free space.
        #[must_use]
        pub fn new() -> (Arc<Self>, Limits) {
            let limits = Limits {
                budget: Arc::new(AtomicU64::new(u64::MAX)),
                free: Arc::new(AtomicU64::new(u64::MAX)),
                fail_sync: Arc::new(AtomicBool::new(false)),
            };
            (Arc::new(Self { inner: RealIo, limits: limits.clone() }), limits)
        }
    }

    fn enospc() -> io::Error {
        io::Error::from_raw_os_error(28)
    }

    struct LimitedSegment {
        inner: Box<dyn SegmentFile>,
        limits: Limits,
    }

    impl SegmentFile for LimitedSegment {
        fn append(&mut self, buf: &[u8]) -> io::Result<()> {
            let budget = self.limits.budget.load(Ordering::SeqCst);
            if budget >= buf.len() as u64 {
                self.inner.append(buf)?;
                self.limits.budget.store(budget - buf.len() as u64, Ordering::SeqCst);
                return Ok(());
            }
            // A full disk accepts what fits, then fails: a torn frame.
            let fits = usize::try_from(budget).unwrap_or(0);
            if fits > 0 {
                self.inner.append(&buf[..fits])?;
            }
            self.limits.budget.store(0, Ordering::SeqCst);
            Err(enospc())
        }
        fn sync_data(&mut self) -> io::Result<()> {
            if self.limits.fail_sync.load(Ordering::SeqCst) {
                return Err(io::Error::from_raw_os_error(5));
            }
            self.inner.sync_data()
        }
        fn truncate(&mut self, len: u64) -> io::Result<()> {
            let before = self.inner.len()?;
            self.inner.truncate(len)?;
            if before > len && self.limits.budget.load(Ordering::SeqCst) != u64::MAX {
                self.limits.budget.fetch_add(before - len, Ordering::SeqCst);
            }
            Ok(())
        }
        fn len(&self) -> io::Result<u64> {
            self.inner.len()
        }
    }

    impl StoreIo for LimitedIo {
        fn create_segment(&self, path: &Path) -> io::Result<Box<dyn SegmentFile>> {
            if self.limits.budget() == 0 {
                return Err(enospc());
            }
            Ok(Box::new(LimitedSegment { inner: self.inner.create_segment(path)?, limits: self.limits.clone() }))
        }
        fn open_segment(&self, path: &Path) -> io::Result<Box<dyn SegmentFile>> {
            Ok(Box::new(LimitedSegment { inner: self.inner.open_segment(path)?, limits: self.limits.clone() }))
        }
        fn sync_dir(&self, dir: &Path) -> io::Result<()> {
            self.inner.sync_dir(dir)
        }
        fn write_atomic(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
            let budget = self.limits.budget();
            if budget != u64::MAX {
                if budget < bytes.len() as u64 {
                    return Err(enospc());
                }
                self.limits.set_budget(budget - bytes.len() as u64);
            }
            self.inner.write_atomic(path, bytes)
        }
        fn free_bytes(&self, _dir: &Path) -> io::Result<u64> {
            Ok(self.limits.free.load(Ordering::SeqCst))
        }
    }
}
