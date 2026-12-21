//! Data model of the storage map: block devices, partitions, stacking layers, filesystems, mounts.

use hypsicare_core::{Confidence, Missing, Reading};
use serde::{Deserialize, Serialize};

/// Physical or virtual kind of a whole block device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeviceClass {
    /// Rotational SATA/SCSI/SAS disk.
    Hdd,
    /// Non-rotational disk behind a SATA (ATA) port.
    SataSsd,
    /// NVMe namespace.
    Nvme,
    /// Anything attached through USB (stick, bridge enclosure). See [`BlockDevice::media`] for the
    /// (low-confidence) rotational hint.
    Usb,
    /// SD card or eMMC (`mmcblk*`).
    MmcSd,
    /// Paravirtualised disk (`vd*`, virtio-blk).
    Virtio,
    /// Not a physical device: loop, zram, RAM disk, nbd, device-mapper, md.
    Virtual,
    /// CD/DVD/BD drive (`sr*`).
    Optical,
    /// Could not be classified from sysfs.
    Unknown,
}

impl DeviceClass {
    /// Short human label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Hdd => "HDD",
            Self::SataSsd => "SATA SSD",
            Self::Nvme => "NVMe",
            Self::Usb => "USB",
            Self::MmcSd => "SD/MMC",
            Self::Virtio => "virtio",
            Self::Virtual => "virtual",
            Self::Optical => "optical",
            Self::Unknown => "unknown",
        }
    }

    /// `true` for classes that are real hardware (SMART/NVMe health may exist).
    #[must_use]
    pub fn is_physical(self) -> bool {
        !matches!(self, Self::Virtual | Self::Unknown | Self::Virtio)
    }
}

/// Flash/rotational hint from the kernel `queue/rotational` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MediaKind {
    /// Spinning platters.
    Rotational,
    /// No moving parts reported.
    SolidState,
}

/// What kind of virtual device a [`DeviceClass::Virtual`] device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VirtualKind {
    /// `/dev/loopN`.
    Loop,
    /// Compressed RAM block device.
    Zram,
    /// `/dev/ramN`.
    Ram,
    /// Network block device.
    Nbd,
    /// device-mapper target (LUKS, LVM, multipath, ...). See [`BlockDevice::layer`].
    DeviceMapper,
    /// Linux software RAID.
    Md,
    /// Anything else under `/sys/devices/virtual/block`.
    Other,
}

/// The role a stacked (dm/md) device plays above its [`BlockDevice::slaves`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LayerKind {
    /// dm-crypt with a LUKS header.
    Luks {
        /// LUKS version (1 or 2) when the dm uuid says so.
        version: Option<u8>,
    },
    /// LVM logical volume.
    Lvm,
    /// Multipath map.
    Multipath,
    /// Other device-mapper target (plain dm-crypt, verity, ...), with the dm uuid prefix if any.
    DeviceMapper {
        /// Prefix of `dm/uuid` (the text before the first `-`), if it had one.
        uuid_prefix: Option<String>,
    },
    /// Software RAID.
    MdRaid {
        /// `raid1`, `raid5`, ... from `md/level`.
        level: Reading<String>,
        /// Array state from `md/array_state` (`clean`, `active`, `degraded` is derived from the disk counts).
        state: Reading<String>,
        /// Number of member slots the array expects (`md/raid_disks`).
        raid_disks: Reading<u64>,
        /// Members currently in sync, derived from the `md/rd*` entries that report `in_sync`.
        in_sync_disks: Reading<u64>,
        /// Resync/check progress text from `md/sync_action` (`idle`, `resync`, `check`, ...).
        sync_action: Reading<String>,
    },
}

/// A stable link under `/dev/disk/by-*` that points at a device.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DevLink {
    /// Which directory: `id`, `uuid`, `label`, `partuuid`, `partlabel`, `path`.
    pub kind: String,
    /// Link name with udev escapes (`\x20`) decoded.
    pub name: String,
}

/// What a udev/mountinfo probe says is stored on a block device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FsSignature {
    /// `btrfs`, `ext4`, `crypto_LUKS`, `LVM2_member`, `linux_raid_member`, `swap`, ...
    pub fs_type: String,
    /// Filesystem/container UUID when known.
    pub uuid: Reading<String>,
    /// Label when known.
    pub label: Reading<String>,
}

/// A partition of a whole disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Partition {
    /// Kernel name (`sda1`, `nvme0n1p3`, `mmcblk0p2`).
    pub name: String,
    /// Partition number from `partition`.
    pub number: Reading<u64>,
    /// `major:minor`.
    pub dev: Reading<String>,
    /// First sector (512-byte units) from `start`.
    pub start_sector: Reading<u64>,
    /// Size in bytes (`size` is always counted in 512-byte sectors).
    pub size_bytes: Reading<u64>,
    /// `/dev/disk/by-*` links.
    pub links: Vec<DevLink>,
    /// What is stored on it (from the udev database when readable, else from mountinfo).
    pub signature: Reading<FsSignature>,
    /// Id of the mounted filesystem living directly on it, see [`StorageMap::filesystems`].
    pub filesystem: Option<String>,
    /// Devices stacked on top (dm/md), by kernel name.
    pub holders: Vec<String>,
}

/// A whole block device: a physical disk or a virtual/stacked device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockDevice {
    /// Kernel name (`sda`, `nvme0n1`, `dm-0`, `md0`, `zram0`).
    pub name: String,
    /// Resolved sysfs path (logical, e.g. `/sys/devices/pci0000:00/.../block/sda`).
    pub sysfs_path: Reading<String>,
    /// `major:minor`.
    pub dev: Reading<String>,
    /// Class decided from the sysfs location and flags.
    pub class: DeviceClass,
    /// How sure the class is (USB bridges make the SSD/HDD distinction unreliable).
    pub class_confidence: Confidence,
    /// Why the class was chosen (one short string per signal), for the UI "details" view.
    pub class_reasons: Vec<String>,
    /// Set for [`DeviceClass::Virtual`].
    pub virtual_kind: Option<VirtualKind>,
    /// Rotational hint from `queue/rotational`.
    pub media: Reading<MediaKind>,
    /// Size in bytes (`size` x 512).
    pub size_bytes: Reading<u64>,
    /// `queue/logical_block_size`.
    pub logical_block_size: Reading<u64>,
    /// `queue/physical_block_size`.
    pub physical_block_size: Reading<u64>,
    /// `removable` flag.
    pub removable: Reading<bool>,
    /// `ro` flag.
    pub read_only: Reading<bool>,
    /// `device/vendor` (SCSI/ATA).
    pub vendor: Reading<String>,
    /// `device/model`.
    pub model: Reading<String>,
    /// `device/serial` (often root-only or absent; treat as sensitive).
    pub serial: Reading<String>,
    /// `device/firmware_rev` (NVMe) or `device/rev` (SCSI).
    pub firmware: Reading<String>,
    /// `wwid` attribute.
    pub wwid: Reading<String>,
    /// USB vendor:product ids of the nearest USB ancestor (`152d:0578`), if USB.
    pub usb_ids: Option<String>,
    /// `/dev/disk/by-*` links.
    pub links: Vec<DevLink>,
    /// Partitions of this disk.
    pub partitions: Vec<Partition>,
    /// What is stored on the whole device when it has no partition table (from udev or mountinfo).
    pub signature: Reading<FsSignature>,
    /// Id of the mounted filesystem living directly on the whole device.
    pub filesystem: Option<String>,
    /// Devices stacked directly on the whole device (dm/md), by kernel name.
    pub holders: Vec<String>,
    /// Devices below this one (for dm/md): partitions or disks, by kernel name.
    pub slaves: Vec<String>,
    /// Role of a dm/md device.
    pub layer: Option<LayerKind>,
    /// dm name (`/dev/mapper/<name>`) for device-mapper devices.
    pub dm_name: Reading<String>,
    /// `loop/backing_file` for loop devices.
    pub loop_backing_file: Reading<String>,
}

impl BlockDevice {
    /// The partition (or the device itself) names that belong to this device, whole device first.
    #[must_use]
    pub fn all_node_names(&self) -> Vec<&str> {
        std::iter::once(self.name.as_str()).chain(self.partitions.iter().map(|p| p.name.as_str())).collect()
    }
}

/// One mount of a filesystem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MountPoint {
    /// Where it is mounted (octal escapes in mountinfo decoded).
    pub mount_point: String,
    /// Root of the mount inside the filesystem (a btrfs subvolume path, a bind-mounted directory, `/`).
    pub root: String,
    /// Per-mount options (`rw,relatime`).
    pub options: Vec<String>,
    /// Per-superblock options (`rw,compress=zstd:1,subvol=/@`).
    pub super_options: Vec<String>,
    /// `true` when the mount (or superblock) is read-only.
    pub read_only: bool,
    /// Space usage (statvfs), or why it was not taken.
    pub usage: Reading<FsUsage>,
}

/// Space usage of a mounted filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsUsage {
    /// Total size in bytes.
    pub total_bytes: u64,
    /// Free bytes including those reserved for root.
    pub free_bytes: u64,
    /// Bytes available to unprivileged users.
    pub available_bytes: u64,
    /// Inodes in total (0 means the filesystem has no fixed inode table, for example btrfs).
    pub inodes_total: u64,
    /// Inodes free.
    pub inodes_free: u64,
}

impl FsUsage {
    /// Bytes in use (`total - free`).
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    /// Percent used as `used / (used + available)` (what `df` shows), or `None` for an empty filesystem.
    #[must_use]
    pub fn used_percent(&self) -> Option<f64> {
        let denom = self.used_bytes().saturating_add(self.available_bytes);
        (denom > 0).then(|| self.used_bytes() as f64 * 100.0 / denom as f64)
    }
}

/// A mounted filesystem: one superblock, possibly mounted several times, possibly spanning devices.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Filesystem {
    /// Stable id inside one map: `btrfs:<uuid>` when the uuid is known, else `<fstype>:<device name>`.
    pub id: String,
    /// Filesystem type from mountinfo.
    pub fs_type: String,
    /// UUID when known.
    pub uuid: Reading<String>,
    /// Label when known.
    pub label: Reading<String>,
    /// Kernel names of every block device that backs it (several for multi-device btrfs).
    pub devices: Vec<String>,
    /// `true` when the member list came from `/sys/fs/btrfs/<uuid>/devices` (complete) rather than a single source.
    pub members_complete: bool,
    /// Every mount.
    pub mounts: Vec<MountPoint>,
}

/// A mount that is not backed by a block device the map knows (tmpfs, proc, nfs, fuse, ...).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OtherMount {
    /// Filesystem type.
    pub fs_type: String,
    /// Source as printed by the kernel (`tmpfs`, `server:/export`). UNTRUSTED text.
    pub source: String,
    /// Where it is mounted.
    pub mount_point: String,
    /// `true` for tmpfs/ramfs (RAM), `false` for pseudo filesystems and network/FUSE.
    pub is_memory_backed: bool,
    /// Usage is only taken for local block-backed mounts; the reason is in the detail.
    pub usage: Reading<FsUsage>,
}

/// The whole storage topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageMap {
    /// Every whole block device (physical, then virtual), sorted by kernel name.
    pub devices: Vec<BlockDevice>,
    /// Mounted filesystems backed by block devices.
    pub filesystems: Vec<Filesystem>,
    /// Mounts not backed by a known block device.
    pub other_mounts: Vec<OtherMount>,
    /// Unused loop/ram devices (size 0 and no backing file) that were left out.
    pub hidden_idle_virtual_devices: usize,
    /// Things that could not be read while building the map (never silent).
    pub warnings: Vec<Missing>,
}

impl StorageMap {
    /// Finds a whole device by kernel name.
    #[must_use]
    pub fn device(&self, name: &str) -> Option<&BlockDevice> {
        self.devices.iter().find(|d| d.name == name)
    }

    /// Finds a partition by kernel name together with its disk.
    #[must_use]
    pub fn partition(&self, name: &str) -> Option<(&BlockDevice, &Partition)> {
        self.devices.iter().find_map(|d| d.partitions.iter().find(|p| p.name == name).map(|p| (d, p)))
    }

    /// Finds a mounted filesystem by id.
    #[must_use]
    pub fn filesystem(&self, id: &str) -> Option<&Filesystem> {
        self.filesystems.iter().find(|f| f.id == id)
    }

    /// Devices that nothing is stacked below: physical disks and virtual devices such as zram.
    #[must_use]
    pub fn roots(&self) -> Vec<&BlockDevice> {
        self.devices.iter().filter(|d| d.slaves.is_empty()).collect()
    }

    /// Stacked devices that sit directly on `name` (a disk or a partition), found through the
    /// `slaves` links of the upper devices.
    #[must_use]
    pub fn stacked_on(&self, name: &str) -> Vec<&BlockDevice> {
        self.devices.iter().filter(|d| d.slaves.iter().any(|s| s == name)).collect()
    }

    /// Whole disks that eventually back the filesystem `id` (walks dm/md slaves down to real disks).
    #[must_use]
    pub fn physical_disks_of(&self, fs_id: &str) -> Vec<&BlockDevice> {
        let Some(fs) = self.filesystem(fs_id) else { return Vec::new() };
        let mut seen: Vec<String> = Vec::new();
        let mut stack: Vec<String> = fs.devices.clone();
        let mut out: Vec<&BlockDevice> = Vec::new();
        while let Some(n) = stack.pop() {
            if seen.contains(&n) {
                continue;
            }
            seen.push(n.clone());
            if let Some(d) = self.device(&n) {
                if d.slaves.is_empty() {
                    if !out.iter().any(|o| o.name == d.name) {
                        out.push(d);
                    }
                } else {
                    stack.extend(d.slaves.iter().cloned());
                }
            } else if let Some((d, _)) = self.partition(&n)
                && !out.iter().any(|o| o.name == d.name)
            {
                out.push(d);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Renders the map as an indented text tree (disks, partitions, layers, filesystems, mounts).
    #[must_use]
    pub fn render_tree(&self) -> String {
        crate::storage::render::render_tree(self)
    }
}
