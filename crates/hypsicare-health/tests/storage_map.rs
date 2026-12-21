//! Storage map against fixture sysfs trees: LUKS-on-NVMe + btrfs, btrfs RAID1 over two SATA disks,
//! mdraid, USB stick, SD card, virtual devices and hostile/absent inputs.
#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use hypsicare_core::{Confidence, Reading, SysRoot, Unavailable};
use hypsicare_health::storage::{
    DeviceClass, FixedUsage, FsUsage, FsUsageProvider, LayerKind, MediaKind, StorageScanner, VirtualKind, scan_storage,
};
use std::path::Path;
use std::sync::Mutex;

fn usage(total: u64, free: u64) -> FsUsage {
    FsUsage { total_bytes: total, free_bytes: free, available_bytes: free, inodes_total: 0, inodes_free: 0 }
}

const NVME_PATH: &str = "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/nvme/nvme0/nvme0n1";
const BTRFS_UUID: &str = "11111111-2222-3333-4444-555555555555";
const LUKS_UUID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

fn build_nvme_luks_btrfs(fx: &Fx) {
    add_disk(
        fx,
        &Disk {
            name: "nvme0n1",
            path: NVME_PATH,
            dev: (259, 0),
            sectors: 1_953_525_168,
            rotational: 0,
            removable: 0,
            device_attrs: vec![
                ("model", "Samsung SSD 980 PRO 1TB"),
                ("serial", "S5GXNX0TEST01"),
                ("firmware_rev", "5B2QGXA7"),
            ],
            device_link: "..",
        },
    );
    add_part(fx, NVME_PATH, "nvme0n1p1", 1, 2048, 1_048_576, (259, 1));
    add_part(fx, NVME_PATH, "nvme0n1p2", 2, 1_050_624, 2_097_152, (259, 2));
    add_part(fx, NVME_PATH, "nvme0n1p3", 3, 3_147_776, 1_949_000_000, (259, 3));
    add_udev(fx, (259, 1), "vfat", "ABCD-1234", Some("EFI"));
    add_udev(fx, (259, 2), "ext4", "99999999-8888-7777-6666-555555555555", None);
    add_udev(fx, (259, 3), "crypto_LUKS", LUKS_UUID, None);
    // dm-0 = the opened LUKS container, holder of p3.
    let dm = "/sys/devices/virtual/block/dm-0";
    fx.put(&format!("{dm}/size"), "1948000000\n");
    fx.put(&format!("{dm}/dev"), "253:0\n");
    fx.put(&format!("{dm}/removable"), "0\n");
    fx.put(&format!("{dm}/ro"), "0\n");
    fx.put(&format!("{dm}/queue/rotational"), "0\n");
    fx.put(&format!("{dm}/dm/name"), "luks-aaaaaaaa\n");
    fx.put(&format!("{dm}/dm/uuid"), &format!("CRYPT-LUKS2-{LUKS_UUID}-luks-aaaaaaaa\n"));
    fx.mkdir(&format!("{dm}/holders"));
    add_slave(fx, dm, "nvme0n1p3");
    fx.link_to("/sys/block/dm-0", dm);
    fx.link_to("/sys/class/block/dm-0", dm);
    add_holder(fx, &format!("{NVME_PATH}/nvme0n1p3"), "dm-0");
    // /dev/mapper link and btrfs membership.
    fx.link_raw("/dev/mapper/luks-aaaaaaaa", "../dm-0");
    fx.put(&format!("/sys/fs/btrfs/{BTRFS_UUID}/label"), "fedora\n");
    fx.link_raw(&format!("/sys/fs/btrfs/{BTRFS_UUID}/devices/dm-0"), "../../../../devices/virtual/block/dm-0");
    fx.mkdir("/sys/fs/btrfs/features");
    add_by_link(fx, "label", "EFI", "nvme0n1p1");
    add_by_link(fx, "id", "nvme-Samsung_SSD_980_PRO_1TB_S5GXNX0TEST01", "nvme0n1");
    add_by_link(fx, "id", "nvme-Samsung_SSD_980_PRO_1TB_S5GXNX0TEST01-part1", "nvme0n1p1");
    fx.put(
        "/proc/self/mountinfo",
        "46 1 0:37 /@ / rw,relatime shared:1 - btrfs /dev/mapper/luks-aaaaaaaa rw,compress=zstd:1,ssd,subvolid=256,subvol=/@\n\
         47 46 0:37 /@home /home rw,relatime shared:2 - btrfs /dev/mapper/luks-aaaaaaaa rw,compress=zstd:1,ssd,subvolid=257,subvol=/@home\n\
         48 46 259:2 / /boot rw,relatime shared:3 - ext4 /dev/nvme0n1p2 rw\n\
         49 48 259:1 / /boot/efi rw,relatime shared:4 - vfat /dev/nvme0n1p1 rw,fmask=0077\n\
         30 46 0:26 / /sys rw,nosuid,nodev,noexec,relatime shared:5 - sysfs sysfs rw\n\
         31 46 0:5 / /proc rw,nosuid,nodev,noexec,relatime shared:6 - proc proc rw\n",
    );
}

struct Recording {
    inner: FixedUsage,
    asked: Mutex<Vec<String>>,
}

impl FsUsageProvider for Recording {
    fn usage(&self, mp: &Path) -> Reading<FsUsage> {
        self.asked.lock().unwrap().push(mp.display().to_string());
        self.inner.usage(mp)
    }
}

#[test]
fn luks_on_nvme_with_btrfs_subvolumes() {
    let fx = Fx::new();
    build_nvme_luks_btrfs(&fx);
    let prov = FixedUsage::new()
        .with("/", usage(1_000_000_000, 400_000_000))
        .with("/home", usage(1_000_000_000, 400_000_000))
        .with("/boot", usage(1_000_000_000, 900_000_000));
    let map = scan_storage(&fx.root, &prov);

    let nvme = map.device("nvme0n1").expect("nvme0n1");
    assert_eq!(nvme.class, DeviceClass::Nvme);
    assert_eq!(nvme.class_confidence, Confidence::Verified);
    assert_eq!(nvme.size_bytes, Reading::Value(1_953_525_168u64 * 512));
    assert_eq!(nvme.media, Reading::Value(MediaKind::SolidState));
    assert_eq!(nvme.model.value().map(String::as_str), Some("Samsung SSD 980 PRO 1TB"));
    assert_eq!(nvme.firmware.value().map(String::as_str), Some("5B2QGXA7"));
    assert_eq!(nvme.partitions.len(), 3);
    assert_eq!(nvme.partitions[0].name, "nvme0n1p1");
    assert_eq!(nvme.partitions[2].signature.value().map(|s| s.fs_type.as_str()), Some("crypto_LUKS"));
    assert_eq!(nvme.partitions[2].holders, vec!["dm-0"]);
    assert_eq!(nvme.links.len(), 1);
    assert_eq!(nvme.partitions[0].links[0].name, "nvme-Samsung_SSD_980_PRO_1TB_S5GXNX0TEST01-part1");

    let dm = map.device("dm-0").expect("dm-0");
    assert_eq!(dm.class, DeviceClass::Virtual);
    assert_eq!(dm.virtual_kind, Some(VirtualKind::DeviceMapper));
    assert_eq!(dm.layer, Some(LayerKind::Luks { version: Some(2) }));
    assert_eq!(dm.slaves, vec!["nvme0n1p3"]);
    assert_eq!(dm.dm_name.value().map(String::as_str), Some("luks-aaaaaaaa"));
    assert_eq!(map.stacked_on("nvme0n1p3").len(), 1);

    // One btrfs filesystem, two mounts (subvolumes), identified by the sysfs uuid and member.
    let btrfs: Vec<_> = map.filesystems.iter().filter(|f| f.fs_type == "btrfs").collect();
    assert_eq!(btrfs.len(), 1, "subvolume mounts share one filesystem: {:?}", map.filesystems);
    let fs = btrfs[0];
    assert_eq!(fs.uuid.value().map(String::as_str), Some(BTRFS_UUID));
    assert_eq!(fs.label.value().map(String::as_str), Some("fedora"));
    assert_eq!(fs.devices, vec!["dm-0"]);
    assert!(fs.members_complete);
    let roots: Vec<_> = fs.mounts.iter().map(|m| (m.mount_point.as_str(), m.root.as_str())).collect();
    assert_eq!(roots, vec![("/", "/@"), ("/home", "/@home")]);
    assert_eq!(fs.mounts[0].usage.value().map(FsUsage::used_bytes), Some(600_000_000));
    assert_eq!(dm.filesystem.as_deref(), Some(fs.id.as_str()));
    let disks = map.physical_disks_of(&fs.id);
    assert_eq!(disks.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), vec!["nvme0n1"]);

    // ext4 /boot via major:minor, vfat on the ESP; uuid of /boot from udev.
    let boot = map.filesystems.iter().find(|f| f.fs_type == "ext4").expect("ext4");
    assert_eq!(boot.devices, vec!["nvme0n1p2"]);
    assert_eq!(boot.uuid.value().map(String::as_str), Some("99999999-8888-7777-6666-555555555555"));
    assert_eq!(
        map.partition("nvme0n1p1").expect("p1").1.filesystem.as_deref(),
        map.filesystems.iter().find(|f| f.fs_type == "vfat").map(|f| f.id.as_str())
    );
    // sysfs/proc are not block filesystems.
    assert!(map.other_mounts.iter().any(|m| m.fs_type == "proc"));
    // Rendering mentions the layers.
    let tree = map.render_tree();
    assert!(tree.contains("LUKS2"), "{tree}");
    assert!(tree.contains("/home"), "{tree}");
    // Roots do not include the stacked dm device.
    assert!(map.roots().iter().all(|d| d.name != "dm-0"));
}

#[test]
fn btrfs_raid1_spans_two_sata_disks() {
    let fx = Fx::new();
    let uuid = "deadbeef-0000-1111-2222-333344445555";
    for (name, ata, host, dev, wwn) in [("sda", 1, 0, (8, 0), "A"), ("sdb", 2, 1, (8, 16), "B")] {
        let p = format!(
            "/sys/devices/pci0000:00/0000:00:1f.2/ata{ata}/host{host}/target{host}:0:0/{host}:0:0:0/block/{name}"
        );
        add_disk(
            &fx,
            &Disk {
                name,
                path: &p,
                dev,
                sectors: 7_814_037_168,
                rotational: 1,
                removable: 0,
                device_attrs: vec![("model", "ST4000DM004-2CV104"), ("vendor", "ATA"), ("rev", "0001"), ("wwid", wwn)],
                device_link: "../..",
            },
        );
        add_part(&fx, &p, &format!("{name}1"), 1, 2048, 7_814_000_000, (dev.0, dev.1 + 1));
        fx.link_raw(&format!("/sys/fs/btrfs/{uuid}/devices/{name}1"), "../../../../devices/x");
    }
    add_udev(&fx, (8, 1), "btrfs", uuid, Some("data"));
    fx.put(
        "/proc/self/mountinfo",
        "60 1 0:50 / /data rw,relatime shared:9 - btrfs /dev/sda1 rw,space_cache=v2,subvolid=5,subvol=/\n",
    );
    fx.put(&format!("/sys/fs/btrfs/{uuid}/label"), "data\n");
    let map = scan_storage(&fx.root, &FixedUsage::new().with("/data", usage(8_000_000_000_000, 1_000_000_000_000)));
    assert_eq!(map.device("sda").expect("sda").class, DeviceClass::Hdd);
    assert_eq!(map.filesystems.len(), 1);
    let fs = &map.filesystems[0];
    assert_eq!(fs.devices, vec!["sda1", "sdb1"]);
    assert!(fs.members_complete);
    assert_eq!(map.partition("sdb1").expect("sdb1").1.filesystem.as_deref(), Some(fs.id.as_str()));
    assert_eq!(map.partition("sda1").expect("sda1").1.filesystem.as_deref(), Some(fs.id.as_str()));
    assert_eq!(map.physical_disks_of(&fs.id).iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), vec!["sda", "sdb"]);
    assert!(map.render_tree().contains("spans sda1+sdb1"));
}

#[test]
fn mdraid_over_two_partitions() {
    let fx = Fx::new();
    for (name, ata, host, dev) in [("sdc", 3, 2, (8, 32)), ("sdd", 4, 3, (8, 48))] {
        let p = format!(
            "/sys/devices/pci0000:00/0000:00:1f.2/ata{ata}/host{host}/target{host}:0:0/{host}:0:0:0/block/{name}"
        );
        add_disk(
            &fx,
            &Disk {
                name,
                path: &p,
                dev,
                sectors: 3_907_029_168,
                rotational: 1,
                removable: 0,
                device_attrs: vec![("model", "WDC WD20EZRZ"), ("vendor", "ATA")],
                device_link: "../..",
            },
        );
        let part = format!("{name}1");
        add_part(&fx, &p, &part, 1, 2048, 3_907_000_000, (dev.0, dev.1 + 1));
        add_holder(&fx, &format!("{p}/{part}"), "md0");
    }
    let md = "/sys/devices/virtual/block/md0";
    fx.put(&format!("{md}/size"), "3906000000\n");
    fx.put(&format!("{md}/dev"), "9:0\n");
    fx.put(&format!("{md}/removable"), "0\n");
    fx.put(&format!("{md}/queue/rotational"), "1\n");
    fx.put(&format!("{md}/md/level"), "raid1\n");
    fx.put(&format!("{md}/md/array_state"), "clean\n");
    fx.put(&format!("{md}/md/raid_disks"), "2\n");
    fx.put(&format!("{md}/md/sync_action"), "idle\n");
    fx.put(&format!("{md}/md/dev-sdc1/state"), "in_sync\n");
    fx.put(&format!("{md}/md/dev-sdd1/state"), "faulty\n");
    add_slave(&fx, md, "sdc1");
    add_slave(&fx, md, "sdd1");
    fx.link_to("/sys/block/md0", md);
    fx.link_to("/sys/class/block/md0", md);
    add_udev(&fx, (9, 0), "ext4", "77777777-0000-0000-0000-000000000000", None);
    fx.put("/proc/self/mountinfo", "70 1 9:0 / /srv rw,relatime shared:12 - ext4 /dev/md0 rw,stripe=256\n");
    let map = scan_storage(&fx.root, &FixedUsage::new().with("/srv", usage(10, 5)));
    let md = map.device("md0").expect("md0");
    assert_eq!(md.virtual_kind, Some(VirtualKind::Md));
    match &md.layer {
        Some(LayerKind::MdRaid { level, state, raid_disks, in_sync_disks, sync_action }) => {
            assert_eq!(level.value().map(String::as_str), Some("raid1"));
            assert_eq!(state.value().map(String::as_str), Some("clean"));
            assert_eq!(raid_disks, &Reading::Value(2));
            assert_eq!(in_sync_disks, &Reading::Value(1), "one member is faulty, not in sync");
            assert_eq!(sync_action.value().map(String::as_str), Some("idle"));
        }
        other => panic!("not md raid: {other:?}"),
    }
    assert_eq!(md.slaves, vec!["sdc1", "sdd1"]);
    assert_eq!(md.filesystem.as_deref().map(|s| s.starts_with("ext4:")), Some(true));
    let fs = &map.filesystems[0];
    assert_eq!(map.physical_disks_of(&fs.id).iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), vec!["sdc", "sdd"]);
    assert!(map.render_tree().contains("md-raid1 state=clean in_sync=1/2"));
}

#[test]
fn usb_stick_with_escaped_label_and_mount_point() {
    let fx = Fx::new();
    let p = "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdf";
    add_disk(
        &fx,
        &Disk {
            name: "sdf",
            path: p,
            dev: (8, 80),
            sectors: 30_031_872,
            rotational: 0,
            removable: 1,
            device_attrs: vec![("model", "Ultra"), ("vendor", "SanDisk")],
            device_link: "../..",
        },
    );
    fx.put("/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/idVendor", "0781\n");
    fx.put("/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/idProduct", "5581\n");
    add_part(&fx, p, "sdf1", 1, 2048, 30_029_824, (8, 81));
    add_udev(&fx, (8, 81), "vfat", "1A2B-3C4D", Some("MY STICK"));
    fx.link_raw("/dev/disk/by-label/MY\\x20STICK", "../../sdf1");
    fx.put(
        "/proc/self/mountinfo",
        "80 1 8:81 / /run/media/user/MY\\040STICK rw,nosuid,nodev,relatime shared:20 - vfat /dev/sdf1 rw,uid=1000\n",
    );
    let map = scan_storage(
        &fx.root,
        &FixedUsage::new().with("/run/media/user/MY STICK", usage(15_000_000_000, 14_000_000_000)),
    );
    let d = map.device("sdf").expect("sdf");
    assert_eq!(d.class, DeviceClass::Usb);
    assert_eq!(d.removable, Reading::Value(true));
    assert_eq!(d.usb_ids.as_deref(), Some("0781:5581"));
    assert!(d.class_reasons.iter().any(|r| r.contains("bridge")), "rotational hint caveat must be stated");
    assert_eq!(d.partitions[0].links[0].name, "MY STICK");
    let fs = &map.filesystems[0];
    assert_eq!(fs.mounts[0].mount_point, "/run/media/user/MY STICK");
    assert_eq!(fs.label.value().map(String::as_str), Some("MY STICK"));
    assert!(fs.mounts[0].usage.is_value());
    assert!(map.render_tree().contains("removable"));
}

#[test]
fn sd_card_is_mmc_class() {
    let fx = Fx::new();
    let p = "/sys/devices/pci0000:00/0000:00:1a.0/mmc_host/mmc0/mmc0:aaaa/block/mmcblk0";
    add_disk(
        &fx,
        &Disk {
            name: "mmcblk0",
            path: p,
            dev: (179, 0),
            sectors: 62_333_952,
            rotational: 0,
            removable: 0,
            device_attrs: vec![("type", "SD"), ("name", "SD64G")],
            device_link: "..",
        },
    );
    add_part(&fx, p, "mmcblk0p1", 1, 8192, 524_288, (179, 1));
    add_part(&fx, p, "mmcblk0p2", 2, 532_480, 61_800_000, (179, 2));
    // boot partitions of eMMC are separate disks that must not be mistaken for partitions of mmcblk0
    fx.put("/proc/self/mountinfo", "90 1 179:2 / / rw,relatime - ext4 /dev/mmcblk0p2 rw\n");
    let map = scan_storage(&fx.root, &FixedUsage::new());
    let d = map.device("mmcblk0").expect("mmcblk0");
    assert_eq!(d.class, DeviceClass::MmcSd);
    assert_eq!(d.partitions.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["mmcblk0p1", "mmcblk0p2"]);
    assert_eq!(d.partitions[1].number, Reading::Value(2));
    assert!(
        map.filesystems[0].mounts[0].usage.is_unavailable(),
        "usage unavailable (not provided) is a reading, not 0"
    );
}

#[test]
fn virtual_devices_network_and_autofs_are_not_statted() {
    let fx = Fx::new();
    // zram0
    let z = "/sys/devices/virtual/block/zram0";
    fx.put(&format!("{z}/size"), "16777216\n");
    fx.put(&format!("{z}/dev"), "251:0\n");
    fx.put(&format!("{z}/removable"), "0\n");
    fx.put(&format!("{z}/queue/rotational"), "0\n");
    fx.link_to("/sys/block/zram0", z);
    // idle loop0 (hidden) and loop1 with a backing file mounted as squashfs
    for (n, size, backing) in [("loop0", 0, None), ("loop1", 262_144, Some("/var/lib/snapd/snaps/core.snap"))] {
        let p = format!("/sys/devices/virtual/block/{n}");
        fx.put(&format!("{p}/size"), &format!("{size}\n"));
        fx.put(&format!("{p}/dev"), &format!("7:{}\n", &n[4..]));
        fx.put(&format!("{p}/removable"), "0\n");
        fx.put(&format!("{p}/queue/rotational"), "0\n");
        if let Some(b) = backing {
            fx.put(&format!("{p}/loop/backing_file"), &format!("{b}\n"));
        }
        fx.link_to(&format!("/sys/block/{n}"), &p);
    }
    fx.put(
        "/proc/self/mountinfo",
        "1 0 7:1 / /snap/core ro,nodev,relatime shared:1 - squashfs /dev/loop1 ro\n\
         2 1 0:30 / /dev/shm rw,nosuid,nodev shared:2 - tmpfs tmpfs rw\n\
         3 1 0:40 / /mnt/nas rw,relatime shared:3 - nfs4 server:/export rw,vers=4.2\n\
         4 1 0:41 / /mnt/sshfs rw,nosuid,nodev - fuse.sshfs user@host:/ rw,user_id=1000\n\
         5 1 0:42 / /misc rw,relatime shared:4 - autofs systemd-1 rw,fd=30\n\
         6 1 0:43 / /mnt/zfs rw - zfs pool/data rw\n",
    );
    let rec = Recording {
        inner: FixedUsage::new().with("/snap/core", usage(100, 0)).with("/dev/shm", usage(1000, 900)),
        asked: Mutex::new(vec![]),
    };
    let map = StorageScanner::new(&fx.root, &rec).scan();
    assert_eq!(map.hidden_idle_virtual_devices, 1);
    assert!(map.device("loop0").is_none());
    let z = map.device("zram0").expect("zram0");
    assert_eq!((z.class, z.virtual_kind), (DeviceClass::Virtual, Some(VirtualKind::Zram)));
    assert_eq!(
        map.device("loop1").expect("loop1").loop_backing_file.value().map(String::as_str),
        Some("/var/lib/snapd/snaps/core.snap")
    );
    assert_eq!(map.filesystems.len(), 1);
    assert_eq!(map.filesystems[0].fs_type, "squashfs");
    assert!(map.filesystems[0].mounts[0].read_only);
    let asked = rec.asked.lock().unwrap().clone();
    assert!(asked.contains(&"/snap/core".to_string()));
    for forbidden in ["/mnt/nas", "/mnt/sshfs", "/misc", "/mnt/zfs"] {
        assert!(!asked.contains(&forbidden.to_string()), "statvfs must not touch {forbidden}");
    }
    let shm = map.other_mounts.iter().find(|m| m.mount_point == "/dev/shm").expect("tmpfs");
    assert!(shm.is_memory_backed);
    assert!(shm.usage.is_value());
    let nas = map.other_mounts.iter().find(|m| m.mount_point == "/mnt/nas").expect("nfs");
    assert_eq!(nas.usage.missing_reason().map(|m| m.kind), Some(Unavailable::Unsupported));
    assert!(!nas.is_memory_backed);
    assert_eq!(
        map.other_mounts
            .iter()
            .find(|m| m.mount_point == "/misc")
            .and_then(|m| m.usage.missing_reason())
            .map(|m| m.kind),
        Some(Unavailable::Unsupported)
    );
}

#[test]
fn empty_and_hostile_roots_do_not_panic() {
    let fx = Fx::new();
    let map = scan_storage(&fx.root, &FixedUsage::new());
    assert!(map.devices.is_empty());
    assert!(!map.warnings.is_empty(), "missing /sys/block must be reported, not hidden");

    // Hostile content: bad names, garbage numbers, cyclic holders/slaves, malformed mountinfo.
    let fx = Fx::new();
    let p = "/sys/devices/virtual/block/dm-0";
    fx.put(&format!("{p}/size"), "not-a-number\n");
    fx.put(&format!("{p}/dev"), "garbage\n");
    fx.link_to("/sys/block/dm-0", p);
    fx.link_raw(&format!("{p}/slaves/dm-1"), "x");
    fx.link_raw(&format!("{p}/holders/dm-1"), "x");
    let q = "/sys/devices/virtual/block/dm-1";
    fx.put(&format!("{q}/size"), "1\n");
    fx.link_to("/sys/block/dm-1", q);
    fx.link_raw(&format!("{q}/slaves/dm-0"), "x");
    fx.mkdir("/sys/block/--evil");
    fx.put("/proc/self/mountinfo", "garbage\n1 2 3\n\0\0\n");
    let map = scan_storage(&fx.root, &FixedUsage::new());
    assert!(map.device("dm-0").expect("dm-0").size_bytes.is_unavailable());
    assert!(map.warnings.iter().any(|w| w.detail.contains("--evil")));
    assert!(map.warnings.iter().any(|w| w.detail.contains("malformed")));
    let _ = map.render_tree(); // must terminate despite the slave cycle
    let _ = SysRoot::real(); // keep the import honest
}

#[test]
fn nvme_native_multipath_head_is_a_physical_nvme_disk_not_virtual() {
    use hypsicare_health::storage::classify::classify;
    let c = classify(
        "nvme0n1",
        Some("/sys/devices/virtual/nvme-subsystem/nvme-subsys0/nvme0n1"),
        &Reading::Value(MediaKind::SolidState),
        None,
    );
    assert_eq!(c.class, DeviceClass::Nvme);
    assert!(c.class.is_physical());
    assert_eq!(c.virtual_kind, None);
    // Other devices under /devices/virtual stay virtual.
    let v = classify("vdz", Some("/sys/devices/virtual/block/vdz"), &Reading::Value(MediaKind::SolidState), None);
    assert_eq!(v.class, DeviceClass::Virtual);

    // Through the scanner, from a fixture tree.
    let fx = Fx::new();
    let sub = "/sys/devices/virtual/nvme-subsystem/nvme-subsys0";
    let head = format!("{sub}/nvme0n1");
    add_disk(
        &fx,
        &Disk {
            name: "nvme0n1",
            path: &head,
            dev: (259, 0),
            sectors: 2048,
            rotational: 0,
            removable: 0,
            device_attrs: vec![("model", "Dual Port NVMe")],
            device_link: "..",
        },
    );
    let map = scan_storage(&fx.root, &FixedUsage::new());
    assert_eq!(map.device("nvme0n1").expect("disk listed").class, DeviceClass::Nvme);
}
