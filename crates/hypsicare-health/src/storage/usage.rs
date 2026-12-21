//! Filesystem usage through an injectable provider (real `statvfs`, or a fixed table for tests).

use super::model::FsUsage;
use hypsicare_core::{Missing, Reading};
use std::collections::HashMap;
use std::path::Path;

/// Source of filesystem usage figures. The real implementation calls `statvfs`; tests inject a table.
pub trait FsUsageProvider: Send + Sync {
    /// Usage of the filesystem mounted at `mount_point` (a logical path on the live system).
    fn usage(&self, mount_point: &Path) -> Reading<FsUsage>;
}

/// `statvfs(2)` through `rustix`. Never called for autofs, network, FUSE or pseudo mounts by the scanner.
#[derive(Debug, Clone, Copy, Default)]
pub struct StatvfsProvider;

impl FsUsageProvider for StatvfsProvider {
    fn usage(&self, mount_point: &Path) -> Reading<FsUsage> {
        let what = mount_point.display().to_string();
        match rustix::fs::statvfs(mount_point) {
            Ok(s) => {
                let frsize = if s.f_frsize > 0 { s.f_frsize } else { s.f_bsize };
                let mul = |blocks: u64| blocks.checked_mul(frsize);
                match (mul(s.f_blocks), mul(s.f_bfree), mul(s.f_bavail)) {
                    (Some(total_bytes), Some(free_bytes), Some(available_bytes)) => Reading::Value(FsUsage {
                        total_bytes,
                        free_bytes,
                        available_bytes,
                        inodes_total: s.f_files,
                        inodes_free: s.f_ffree,
                    }),
                    _ => Reading::Unavailable(Missing::error(format!("{what}: statvfs size overflow"))),
                }
            }
            Err(e) => Reading::Unavailable(Missing::from_io(&e.into(), &what)),
        }
    }
}

/// A provider answering from a fixed table keyed by mount point; unknown mount points are `NotPresent`.
#[derive(Debug, Clone, Default)]
pub struct FixedUsage {
    table: HashMap<String, FsUsage>,
}

impl FixedUsage {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an entry.
    #[must_use]
    pub fn with(mut self, mount_point: &str, usage: FsUsage) -> Self {
        self.table.insert(mount_point.to_string(), usage);
        self
    }
}

impl FsUsageProvider for FixedUsage {
    fn usage(&self, mount_point: &Path) -> Reading<FsUsage> {
        let key = mount_point.to_string_lossy();
        self.table
            .get(key.as_ref())
            .copied()
            .map_or_else(|| Reading::Unavailable(Missing::not_present(key.into_owned())), Reading::Value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statvfs_on_a_tempdir_returns_sane_numbers() {
        let d = tempfile::tempdir().expect("tempdir");
        let u = StatvfsProvider.usage(d.path()).into_value().expect("statvfs works on a tempdir");
        assert!(u.total_bytes > 0);
        assert!(u.available_bytes <= u.total_bytes);
        assert!(u.free_bytes <= u.total_bytes);
        assert!(u.used_percent().is_some_and(|p| (0.0..=100.0).contains(&p)));
    }

    #[test]
    fn statvfs_error_is_not_zero() {
        let r = StatvfsProvider.usage(Path::new("/definitely/not/here"));
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(hypsicare_core::Unavailable::NotPresent));
    }

    #[test]
    fn fixed_table() {
        let u = FsUsage { total_bytes: 100, free_bytes: 40, available_bytes: 30, inodes_total: 0, inodes_free: 0 };
        let p = FixedUsage::new().with("/", u);
        assert_eq!(p.usage(Path::new("/")).value().map(FsUsage::used_bytes), Some(60));
        assert!(p.usage(Path::new("/x")).is_unavailable());
        assert_eq!(u.used_percent().map(|v| (v * 10.0).round()), Some(667.0));
    }
}
