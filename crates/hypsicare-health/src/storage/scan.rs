//! The scanner that builds a [`StorageMap`] from `/sys`, `/proc/self/mountinfo`, `/dev/disk/by-*` and
//! the udev database, all through a [`SysRoot`].

use super::classify::classify;
use super::model::{
    BlockDevice, DevLink, DeviceClass, Filesystem, FsSignature, LayerKind, MediaKind, MountPoint, OtherMount,
    Partition, StorageMap, VirtualKind,
};
use super::mountinfo::{MountInfoEntry, parse_mountinfo};
use super::usage::FsUsageProvider;
use crate::util::clean_text;
use hypsicare_core::{Missing, Reading, SysRoot, Unavailable};
use std::collections::HashMap;
use std::path::Path;

/// Directories under `/dev/disk` that are indexed.
const BY_DIRS: [&str; 6] = ["id", "uuid", "label", "partuuid", "partlabel", "path"];

/// Builds [`StorageMap`]s.
pub struct StorageScanner<'a> {
    root: &'a SysRoot,
    usage: &'a dyn FsUsageProvider,
}

fn text(root: &SysRoot, path: &str) -> Reading<String> {
    root.read_trimmed(path).and_then(|s| {
        let c = clean_text(&s);
        if c.is_empty() {
            Reading::Unavailable(Missing::unsupported(format!("{path}: empty")))
        } else {
            Reading::Value(c)
        }
    })
}

fn first_value(rs: Vec<Reading<String>>) -> Reading<String> {
    let mut last = None;
    for r in rs {
        if r.is_value() {
            return r;
        }
        last = Some(r);
    }
    last.unwrap_or_else(|| Reading::Unavailable(Missing::not_present("no candidate attribute")))
}

fn flag(root: &SysRoot, path: &str) -> Reading<bool> {
    root.read_u64(path).and_then(|v| match v {
        0 => Reading::Value(false),
        1 => Reading::Value(true),
        _ => Reading::Unavailable(Missing::error(format!("{path}: unexpected flag value {v}"))),
    })
}

/// Decodes udev's `\xNN` escapes in link names.
fn decode_udev_escapes(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1] == b'x'
            && let (Some(hi), Some(lo)) = ((b[i + 2] as char).to_digit(16), (b[i + 3] as char).to_digit(16))
        {
            out.push((hi * 16 + lo) as u8);
            i += 4;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn basename(p: &Path) -> Option<String> {
    p.file_name().map(|n| n.to_string_lossy().into_owned())
}

fn sectors_to_bytes(root: &SysRoot, path: &str) -> Reading<u64> {
    root.read_u64(path).and_then(|s| {
        s.checked_mul(512)
            .map_or_else(|| Reading::Unavailable(Missing::error(format!("{path}: size overflows u64"))), Reading::Value)
    })
}

/// Parses `E:KEY=value` lines of a udev database file into the filesystem signature.
fn parse_udev_signature(text: &str) -> Reading<FsSignature> {
    let mut ty = None;
    let mut uuid = None;
    let mut label = None;
    for line in text.lines() {
        let Some(kv) = line.strip_prefix("E:") else { continue };
        let Some((k, v)) = kv.split_once('=') else { continue };
        match k {
            "ID_FS_TYPE" => ty = Some(clean_text(v)),
            "ID_FS_UUID" => uuid = Some(clean_text(v)),
            "ID_FS_LABEL" => label = Some(clean_text(v)),
            _ => {}
        }
    }
    match ty.filter(|t| !t.is_empty()) {
        Some(fs_type) => Reading::Value(FsSignature {
            fs_type,
            uuid: uuid
                .filter(|u| !u.is_empty())
                .map_or_else(|| Reading::Unavailable(Missing::unsupported("no ID_FS_UUID")), Reading::Value),
            label: label
                .filter(|u| !u.is_empty())
                .map_or_else(|| Reading::Unavailable(Missing::unsupported("no ID_FS_LABEL")), Reading::Value),
        }),
        None => Reading::Unavailable(Missing::unsupported("udev database has no filesystem signature")),
    }
}

/// Parses udev database text (exposed for tests and other crates).
#[must_use]
pub fn udev_signature_from_text(t: &str) -> Reading<FsSignature> {
    parse_udev_signature(t)
}

fn is_network_or_fuse(t: &str) -> bool {
    t.starts_with("fuse")
        || t.starts_with("nfs")
        || matches!(
            t,
            "cifs"
                | "smb3"
                | "smbfs"
                | "9p"
                | "ceph"
                | "glusterfs"
                | "afs"
                | "ncpfs"
                | "lustre"
                | "gfs2"
                | "ocfs2"
                | "sshfs"
                | "davfs"
        )
}

fn is_memory_fs(t: &str) -> bool {
    matches!(t, "tmpfs" | "ramfs" | "devtmpfs")
}

/// Intermediate: one node (whole disk or partition) the scan has seen.
struct Node {
    disk_index: usize,
    /// `None` for the whole disk, else index into the disk's partitions.
    part_index: Option<usize>,
}

impl<'a> StorageScanner<'a> {
    /// A scanner reading from `root`, taking usage figures from `usage`.
    #[must_use]
    pub fn new(root: &'a SysRoot, usage: &'a dyn FsUsageProvider) -> Self {
        Self { root, usage }
    }

    fn by_links(&self) -> HashMap<String, Vec<DevLink>> {
        let mut out: HashMap<String, Vec<DevLink>> = HashMap::new();
        for kind in BY_DIRS {
            let dir = format!("/dev/disk/by-{kind}");
            let Reading::Value(names) = self.root.list_dir(&dir) else { continue };
            for n in names {
                if let Reading::Value(target) = self.root.read_link(format!("{dir}/{n}"))
                    && let Some(dev) = basename(&target)
                {
                    out.entry(dev).or_default().push(DevLink { kind: kind.to_string(), name: decode_udev_escapes(&n) });
                }
            }
        }
        for v in out.values_mut() {
            v.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
        }
        out
    }

    fn device_path(&self, name: &str) -> Reading<String> {
        for base in ["/sys/class/block", "/sys/block"] {
            if let Reading::Value(p) = self.root.resolve_link(format!("{base}/{name}")) {
                return Reading::Value(p.display().to_string());
            }
        }
        Reading::Unavailable(Missing::not_present(format!("/sys/block/{name} is not a symlink to a device")))
    }

    fn usb_ids(&self, device_path: &str) -> Option<String> {
        let mut cur = Path::new(device_path).parent();
        while let Some(p) = cur {
            let ps = p.display().to_string();
            if ps.len() <= "/sys".len() {
                break;
            }
            if let (Reading::Value(v), Reading::Value(d)) =
                (text(self.root, &format!("{ps}/idVendor")), text(self.root, &format!("{ps}/idProduct")))
            {
                return Some(format!("{v}:{d}"));
            }
            cur = p.parent();
        }
        None
    }

    fn udev_signature(&self, dev: &Reading<String>) -> Reading<FsSignature> {
        let Reading::Value(d) = dev else { return Reading::Unavailable(Missing::not_present("no major:minor")) };
        self.root.read_to_string(format!("/run/udev/data/b{d}")).and_then(|t| parse_udev_signature(&t))
    }

    fn layer(&self, name: &str, vk: Option<VirtualKind>) -> (Option<LayerKind>, Reading<String>) {
        let base = format!("/sys/block/{name}");
        match vk {
            Some(VirtualKind::DeviceMapper) => {
                let dm_name = text(self.root, &format!("{base}/dm/name"));
                let uuid = self.root.read_trimmed(format!("{base}/dm/uuid"));
                let kind = match uuid.value().map(String::as_str) {
                    Some(u) if u.starts_with("CRYPT-LUKS2") => LayerKind::Luks { version: Some(2) },
                    Some(u) if u.starts_with("CRYPT-LUKS1") => LayerKind::Luks { version: Some(1) },
                    Some(u) if u.starts_with("CRYPT-LUKS") => LayerKind::Luks { version: None },
                    Some(u) if u.starts_with("LVM-") => LayerKind::Lvm,
                    Some(u) if u.starts_with("mpath-") => LayerKind::Multipath,
                    Some(u) => LayerKind::DeviceMapper {
                        uuid_prefix: u.split('-').next().filter(|p| !p.is_empty()).map(str::to_string),
                    },
                    None => LayerKind::DeviceMapper { uuid_prefix: None },
                };
                (Some(kind), dm_name)
            }
            Some(VirtualKind::Md) => {
                let in_sync = self.root.list_dir(format!("{base}/md")).map(|names| {
                    names
                        .iter()
                        .filter(|n| n.starts_with("dev-"))
                        .filter(|n| {
                            self.root
                                .read_trimmed(format!("{base}/md/{n}/state"))
                                .value()
                                .is_some_and(|s| s.split(',').any(|t| t.trim() == "in_sync"))
                        })
                        .count() as u64
                });
                (
                    Some(LayerKind::MdRaid {
                        level: text(self.root, &format!("{base}/md/level")),
                        state: text(self.root, &format!("{base}/md/array_state")),
                        raid_disks: self.root.read_u64(format!("{base}/md/raid_disks")),
                        in_sync_disks: in_sync,
                        sync_action: text(self.root, &format!("{base}/md/sync_action")),
                    }),
                    Reading::Unavailable(Missing::not_present("md devices have no dm name")),
                )
            }
            _ => (None, Reading::Unavailable(Missing::not_present("not a device-mapper device"))),
        }
    }

    fn list_names(&self, dir: &str) -> Vec<String> {
        self.root.list_dir(dir).into_value().unwrap_or_default()
    }

    fn read_partition(&self, disk: &str, part: &str, links: &HashMap<String, Vec<DevLink>>) -> Option<Partition> {
        let base = format!("/sys/block/{disk}/{part}");
        // A sub-directory is a partition only if it has a `partition` attribute.
        let number = self.root.read_u64(format!("{base}/partition"));
        if number.is_unavailable() {
            return None;
        }
        let dev = text(self.root, &format!("{base}/dev"));
        Some(Partition {
            name: part.to_string(),
            number,
            start_sector: self.root.read_u64(format!("{base}/start")),
            size_bytes: sectors_to_bytes(self.root, &format!("{base}/size")),
            links: links.get(part).cloned().unwrap_or_default(),
            signature: self.udev_signature(&dev),
            dev,
            filesystem: None,
            holders: self.list_names(&format!("{base}/holders")),
        })
    }

    /// Reads one whole device. `None` when it should be left out (hidden attribute set).
    fn read_device(&self, name: &str, links: &HashMap<String, Vec<DevLink>>) -> Option<BlockDevice> {
        let base = format!("/sys/block/{name}");
        if flag(self.root, &format!("{base}/hidden")).value() == Some(&true) {
            return None;
        }
        let sysfs_path = self.device_path(name);
        let media = flag(self.root, &format!("{base}/queue/rotational"))
            .map(|r| if r { MediaKind::Rotational } else { MediaKind::SolidState });
        let device_type = self.root.read_u64(format!("{base}/device/type")).into_value();
        let c = classify(name, sysfs_path.value().map(String::as_str), &media, device_type);
        let dev = text(self.root, &format!("{base}/dev"));
        let (layer, dm_name) = self.layer(name, c.virtual_kind);
        let usb_ids = (c.class == DeviceClass::Usb).then(|| sysfs_path.value().and_then(|p| self.usb_ids(p))).flatten();

        let mut part_names = self.list_names(&base);
        part_names.retain(|n| n.starts_with(name));
        let mut partitions: Vec<Partition> =
            part_names.iter().filter_map(|p| self.read_partition(name, p, links)).collect();
        partitions.sort_by(|a, b| a.number.value().cmp(&b.number.value()).then_with(|| a.name.cmp(&b.name)));

        Some(BlockDevice {
            name: name.to_string(),
            sysfs_path,
            class: c.class,
            class_confidence: c.confidence,
            class_reasons: c.reasons,
            virtual_kind: c.virtual_kind,
            media,
            size_bytes: sectors_to_bytes(self.root, &format!("{base}/size")),
            logical_block_size: self.root.read_u64(format!("{base}/queue/logical_block_size")),
            physical_block_size: self.root.read_u64(format!("{base}/queue/physical_block_size")),
            removable: flag(self.root, &format!("{base}/removable")),
            read_only: flag(self.root, &format!("{base}/ro")),
            vendor: text(self.root, &format!("{base}/device/vendor")),
            model: text(self.root, &format!("{base}/device/model")),
            serial: text(self.root, &format!("{base}/device/serial")),
            firmware: first_value(vec![
                text(self.root, &format!("{base}/device/firmware_rev")),
                text(self.root, &format!("{base}/device/rev")),
            ]),
            wwid: first_value(vec![
                text(self.root, &format!("{base}/wwid")),
                text(self.root, &format!("{base}/device/wwid")),
            ]),
            usb_ids,
            links: links.get(name).cloned().unwrap_or_default(),
            partitions,
            signature: self.udev_signature(&dev),
            dev,
            filesystem: None,
            holders: self.list_names(&format!("{base}/holders")),
            slaves: self.list_names(&format!("{base}/slaves")),
            layer,
            dm_name,
            loop_backing_file: if c.virtual_kind == Some(VirtualKind::Loop) {
                text(self.root, &format!("{base}/loop/backing_file"))
            } else {
                Reading::Unavailable(Missing::not_present("not a loop device"))
            },
        })
    }

    /// Resolves a mount source such as `/dev/mapper/x` or `/dev/disk/by-uuid/...` to a kernel name.
    fn source_to_name(&self, source: &str) -> Option<String> {
        if !source.starts_with("/dev/") {
            return None;
        }
        if let Reading::Value(p) = self.root.resolve_link(source) {
            return basename(&p);
        }
        basename(Path::new(source))
    }

    /// Finds the btrfs filesystem directory (uuid) under `/sys/fs/btrfs` that has `node` as a member.
    fn btrfs_for(&self, node: &str) -> Option<(String, Vec<String>, Reading<String>)> {
        let uuids = self.root.list_dir("/sys/fs/btrfs").into_value()?;
        for u in uuids {
            let members = self.list_names(&format!("/sys/fs/btrfs/{u}/devices"));
            if members.iter().any(|m| m == node) {
                let label = text(self.root, &format!("/sys/fs/btrfs/{u}/label"));
                return Some((u, members, label));
            }
        }
        None
    }

    /// Scans everything and returns the map. Never panics; unreadable parts become `warnings`.
    #[must_use]
    pub fn scan(&self) -> StorageMap {
        let mut warnings = Vec::new();
        let links = self.by_links();
        let names = match self.root.list_dir("/sys/block") {
            Reading::Value(n) => n,
            Reading::Unavailable(m) => {
                warnings.push(m);
                Vec::new()
            }
        };
        let mut hidden_idle = 0usize;
        let mut devices: Vec<BlockDevice> = Vec::new();
        for n in &names {
            if !crate::util::valid_device_name(n) {
                warnings.push(Missing::error(format!("ignored block device with unusable name {n:?}")));
                continue;
            }
            let Some(d) = self.read_device(n, &links) else { continue };
            let idle = matches!(d.virtual_kind, Some(VirtualKind::Loop | VirtualKind::Ram))
                && d.size_bytes.value() == Some(&0)
                && d.loop_backing_file.is_unavailable();
            if idle {
                hidden_idle += 1;
                continue;
            }
            devices.push(d);
        }
        devices.sort_by(|a, b| {
            let ka = (a.class == DeviceClass::Virtual, natural_key(&a.name));
            let kb = (b.class == DeviceClass::Virtual, natural_key(&b.name));
            ka.cmp(&kb)
        });

        // Lookup tables: kernel name -> node, "major:minor" -> kernel name.
        let mut nodes: HashMap<String, Node> = HashMap::new();
        let mut by_dev: HashMap<String, String> = HashMap::new();
        for (di, d) in devices.iter().enumerate() {
            nodes.insert(d.name.clone(), Node { disk_index: di, part_index: None });
            if let Reading::Value(dv) = &d.dev {
                by_dev.insert(dv.clone(), d.name.clone());
            }
            for (pi, p) in d.partitions.iter().enumerate() {
                nodes.insert(p.name.clone(), Node { disk_index: di, part_index: Some(pi) });
                if let Reading::Value(dv) = &p.dev {
                    by_dev.insert(dv.clone(), p.name.clone());
                }
            }
        }

        let (filesystems, other_mounts) = match self.root.read_to_string("/proc/self/mountinfo") {
            Reading::Value(t) => {
                let (entries, bad) = parse_mountinfo(&t);
                if bad > 0 {
                    warnings.push(Missing::error(format!(
                        "{} skipped",
                        crate::util::counted(bad as u64, "malformed mountinfo line", "malformed mountinfo lines")
                    )));
                }
                self.build_filesystems(&entries, &nodes, &by_dev)
            }
            Reading::Unavailable(m) => {
                warnings.push(m);
                (Vec::new(), Vec::new())
            }
        };

        // Attach filesystem ids and mountinfo-derived signatures to nodes.
        let mut filesystems = filesystems;
        for fs in &mut filesystems {
            for member in &fs.devices {
                let Some(node) = nodes.get(member) else { continue };
                let d = &mut devices[node.disk_index];
                let sig_missing = |r: &Reading<FsSignature>| r.is_unavailable();
                let derived =
                    FsSignature { fs_type: fs.fs_type.clone(), uuid: fs.uuid.clone(), label: fs.label.clone() };
                match node.part_index {
                    None => {
                        d.filesystem = Some(fs.id.clone());
                        if sig_missing(&d.signature) {
                            d.signature = Reading::Value(derived);
                        }
                    }
                    Some(pi) => {
                        let p = &mut d.partitions[pi];
                        p.filesystem = Some(fs.id.clone());
                        if sig_missing(&p.signature) {
                            p.signature = Reading::Value(derived);
                        }
                    }
                }
            }
        }

        StorageMap { devices, filesystems, other_mounts, hidden_idle_virtual_devices: hidden_idle, warnings }
    }

    fn build_filesystems(
        &self,
        entries: &[MountInfoEntry],
        nodes: &HashMap<String, Node>,
        by_dev: &HashMap<String, String>,
    ) -> (Vec<Filesystem>, Vec<OtherMount>) {
        let mut groups: Vec<(String, Filesystem)> = Vec::new();
        let mut other: Vec<OtherMount> = Vec::new();

        for e in entries {
            let t = e.fs_type.as_str();
            let other_mount = |usage: Reading<super::model::FsUsage>, mem: bool| OtherMount {
                fs_type: e.fs_type.clone(),
                source: e.source.clone(),
                mount_point: e.mount_point.clone(),
                is_memory_backed: mem,
                usage,
            };
            if t == "autofs" {
                other.push(other_mount(
                    Reading::Unavailable(Missing::unsupported("autofs trigger: not touched, statvfs would mount it")),
                    false,
                ));
                continue;
            }
            if is_network_or_fuse(t) {
                other.push(other_mount(
                    Reading::Unavailable(Missing::unsupported("network/FUSE filesystem: not statted (could block)")),
                    false,
                ));
                continue;
            }
            // Resolve the backing node: major:minor first (not for anonymous devices), then the source path.
            let node_name = (e.major != 0)
                .then(|| by_dev.get(&format!("{}:{}", e.major, e.minor)).cloned())
                .flatten()
                .or_else(|| self.source_to_name(&e.source).filter(|n| nodes.contains_key(n)));
            let Some(node_name) = node_name else {
                let mem = is_memory_fs(t);
                let usage = if mem {
                    self.usage.usage(Path::new(&e.mount_point))
                } else {
                    Reading::Unavailable(Missing::unsupported("not backed by a known block device"))
                };
                other.push(other_mount(usage, mem));
                continue;
            };

            let (uuid, members, label, complete) = self.fs_identity(t, &node_name, nodes);
            let key = if e.major != 0 && members.len() <= 1 {
                format!("{}:{}", e.major, e.minor)
            } else {
                format!("{t}:{}", members.first().cloned().unwrap_or_else(|| node_name.clone()))
            };
            let mount = MountPoint {
                mount_point: e.mount_point.clone(),
                root: e.root.clone(),
                options: e.options.clone(),
                super_options: e.super_options.clone(),
                read_only: e.is_read_only(),
                usage: self.usage.usage(Path::new(&e.mount_point)),
            };
            if let Some((_, fs)) = groups.iter_mut().find(|(k, _)| *k == key) {
                fs.mounts.push(mount);
                continue;
            }
            let id = match uuid.value() {
                Some(u) => format!("{t}:{u}"),
                None => format!("{t}:{node_name}"),
            };
            groups.push((
                key,
                Filesystem {
                    id,
                    fs_type: e.fs_type.clone(),
                    uuid,
                    label,
                    devices: members,
                    members_complete: complete,
                    mounts: vec![mount],
                },
            ));
        }
        let mut fss: Vec<Filesystem> = groups.into_iter().map(|(_, f)| f).collect();
        // Ids must be unique even if two superblocks share a uuid (cloned disks): suffix a counter.
        let mut seen: HashMap<String, usize> = HashMap::new();
        for f in &mut fss {
            let n = seen.entry(f.id.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                f.id = format!("{}#{}", f.id, n);
            }
        }
        (fss, other)
    }

    /// uuid, member devices, label and whether the member list is complete.
    fn fs_identity(
        &self,
        fs_type: &str,
        node_name: &str,
        nodes: &HashMap<String, Node>,
    ) -> (Reading<String>, Vec<String>, Reading<String>, bool) {
        if fs_type == "btrfs"
            && let Some((uuid, members, label)) = self.btrfs_for(node_name)
        {
            return (Reading::Value(uuid), members, label, true);
        }
        // Whatever udev knows about the node.
        let sig = nodes.contains_key(node_name).then(|| self.signature_for_name(node_name)).flatten();
        let (uuid, label) = match sig {
            Some(FsSignature { uuid, label, .. }) => (uuid, label),
            None => (
                Reading::Unavailable(Missing::unsupported("filesystem uuid unknown (udev database unreadable)")),
                Reading::Unavailable(Missing::unsupported("filesystem label unknown")),
            ),
        };
        (uuid, vec![node_name.to_string()], label, false)
    }

    fn signature_for_name(&self, name: &str) -> Option<FsSignature> {
        let dev = text(self.root, &format!("/sys/class/block/{name}/dev"));
        self.udev_signature(&dev).into_value()
    }
}

/// Sort key so `sda2` < `sda10` and `nvme0n1` < `nvme1n1`.
fn natural_key(name: &str) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut alpha = String::new();
    let mut num = String::new();
    for c in name.chars() {
        if c.is_ascii_digit() {
            if !alpha.is_empty() {
                out.push((std::mem::take(&mut alpha), 0));
            }
            num.push(c);
        } else {
            if !num.is_empty() {
                out.push((String::new(), num.parse().unwrap_or(u64::MAX)));
                num.clear();
            }
            alpha.push(c);
        }
    }
    if !alpha.is_empty() {
        out.push((alpha, 0));
    }
    if !num.is_empty() {
        out.push((String::new(), num.parse().unwrap_or(u64::MAX)));
    }
    out
}

/// Convenience: scan `root` with the given usage provider.
#[must_use]
pub fn scan_storage(root: &SysRoot, usage: &dyn FsUsageProvider) -> StorageMap {
    StorageScanner::new(root, usage).scan()
}

/// `Unavailable::PermissionDenied` check helper shared by callers that want to hint at privileges.
#[must_use]
pub fn is_permission_problem(m: &Missing) -> bool {
    m.kind == Unavailable::PermissionDenied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udev_escapes() {
        assert_eq!(decode_udev_escapes(r"MY\x20STICK"), "MY STICK");
        assert_eq!(decode_udev_escapes(r"a\x2"), r"a\x2");
        assert_eq!(decode_udev_escapes("\\x\u{e9}9"), "\\x\u{e9}9", "multibyte after the escape must not panic");
        assert_eq!(decode_udev_escapes(r"\xZZ"), r"\xZZ");
    }

    #[test]
    fn natural_order() {
        assert!(natural_key("sda2") < natural_key("sda10"));
        assert!(natural_key("nvme0n1") < natural_key("nvme1n1"));
    }

    #[test]
    fn udev_text_signature() {
        let t = "S:disk/by-uuid/x\nE:ID_FS_TYPE=btrfs\nE:ID_FS_UUID=u-1\nE:ID_FS_LABEL=fedora\nE:OTHER=1\n";
        let s = udev_signature_from_text(t).into_value().expect("signature");
        assert_eq!(s.fs_type, "btrfs");
        assert_eq!(s.label.value().map(String::as_str), Some("fedora"));
        assert!(udev_signature_from_text("E:ID_FOO=1\n").is_unavailable());
    }
}
