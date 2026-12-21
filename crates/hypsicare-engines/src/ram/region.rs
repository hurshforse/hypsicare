//! Anonymous memory regions (`mmap`) for the RAM test. This is the only module with `unsafe`
//! (apart from one CPU-feature dispatch in `cpu::kernels`).
#![allow(unsafe_code)]

use rustix::mm::{MapFlags, ProtFlags, mlock, mmap_anonymous, munmap};
use std::io;
use std::ptr::NonNull;

/// System page size in bytes.
#[must_use]
pub fn page_size() -> usize {
    rustix::param::page_size()
}

/// An anonymous, zero-initialised, private read/write mapping viewed as `u64` words.
#[derive(Debug)]
pub struct Region {
    ptr: NonNull<u64>,
    words: usize,
    bytes: usize,
    locked: bool,
}

// SAFETY: the mapping is owned exclusively by the `Region`; moving it to another thread moves that
// exclusive ownership. No interior aliasing exists (access goes through `&mut self`).
unsafe impl Send for Region {}

impl Region {
    /// Maps at least `bytes` bytes (rounded up to whole pages).
    ///
    /// # Errors
    /// The OS error when the mapping cannot be created (typically `ENOMEM`), or `InvalidInput`
    /// for a zero size.
    pub fn map(bytes: usize) -> io::Result<Self> {
        if bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero-sized region"));
        }
        let ps = page_size();
        let bytes = bytes.checked_add(ps - 1).ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))? / ps * ps;
        // SAFETY: a null hint with MAP_PRIVATE|MAP_ANONYMOUS creates a fresh mapping that overlaps
        // nothing; the result is checked before use.
        let p = unsafe {
            mmap_anonymous(std::ptr::null_mut(), bytes, ProtFlags::READ | ProtFlags::WRITE, MapFlags::PRIVATE)
        }?;
        let ptr = NonNull::new(p.cast::<u64>()).ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
        Ok(Self { ptr, words: bytes / 8, bytes, locked: false })
    }

    /// Tries to `mlock` the region so the kernel cannot swap it out.
    ///
    /// # Errors
    /// The OS error (usually `ENOMEM`/`EPERM` when `RLIMIT_MEMLOCK` is too small).
    pub fn try_lock(&mut self) -> io::Result<()> {
        // SAFETY: the range is exactly this live mapping.
        unsafe { mlock(self.ptr.as_ptr().cast(), self.bytes) }?;
        self.locked = true;
        Ok(())
    }

    /// `true` if the region is `mlock`ed.
    #[must_use]
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// Size in bytes (a multiple of the page size).
    #[must_use]
    pub fn len_bytes(&self) -> usize {
        self.bytes
    }

    /// The region as a mutable word slice.
    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        // SAFETY: `ptr` points to `words` initialised (zero-filled) `u64`s that live as long as
        // `self`; the `&mut self` borrow guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.words) }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`bytes` describe a mapping created by `map` and not yet unmapped; no
        // reference into it can outlive `self`.
        let _ = unsafe { munmap(self.ptr.as_ptr().cast(), self.bytes) };
    }
}

/// Reads `words[index]` with a volatile load so the compiler cannot reuse an earlier read.
/// Used to re-read a suspicious word after a mismatch. Out-of-range indices return 0.
#[must_use]
pub fn volatile_read(words: &[u64], index: usize) -> u64 {
    match words.get(index) {
        // SAFETY: `get` just proved the reference is valid and aligned for a `u64` read.
        Some(w) => unsafe { std::ptr::read_volatile(w) },
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_is_zeroed_page_aligned_and_writable() {
        let mut r = Region::map(100_000).unwrap();
        assert_eq!(r.len_bytes() % page_size(), 0);
        assert!(r.len_bytes() >= 100_000);
        let base = r.as_mut_slice().as_ptr() as usize;
        assert_eq!(base % page_size(), 0);
        let s = r.as_mut_slice();
        assert!(s.iter().all(|&w| w == 0));
        s[5] = 7;
        assert_eq!(volatile_read(s, 5), 7);
        assert_eq!(volatile_read(s, usize::MAX), 0);
    }

    #[test]
    fn zero_and_absurd_sizes_are_errors() {
        assert!(Region::map(0).is_err());
        assert!(Region::map(usize::MAX / 2).is_err());
    }

    #[test]
    fn lock_either_works_or_reports() {
        let mut r = Region::map(65536).unwrap();
        match r.try_lock() {
            Ok(()) => assert!(r.is_locked()),
            Err(_) => assert!(!r.is_locked()),
        }
    }
}
