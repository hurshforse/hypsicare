//! Storage map: physical block devices, partitions, stacking layers (LUKS/dm/LVM/md/btrfs), filesystems
//! and mount points, built from `/sys/block`, `/sys/class/block`, `/proc/self/mountinfo`, `/dev/disk/by-*`
//! and (when readable) the udev database, all through a [`hypsicare_core::SysRoot`].

pub mod classify;
pub mod model;
pub mod mountinfo;
pub mod render;
pub mod scan;
pub mod usage;

pub use model::{
    BlockDevice, DevLink, DeviceClass, Filesystem, FsSignature, FsUsage, LayerKind, MediaKind, MountPoint, OtherMount,
    Partition, StorageMap, VirtualKind,
};
pub use scan::{StorageScanner, scan_storage};
pub use usage::{FixedUsage, FsUsageProvider, StatvfsProvider};
