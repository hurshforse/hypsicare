//! Shared helpers: a fixture sysfs tree builder (built in a tempdir so symlinks work on any filesystem)
//! and the JSON corpus loader.
#![allow(dead_code, unreachable_pub, missing_docs)]

use hypsicare_core::SysRoot;
use std::path::Path;

pub struct Fx {
    pub dir: tempfile::TempDir,
    pub root: SysRoot,
}

impl Fx {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = SysRoot::new(dir.path());
        Self { dir, root }
    }

    pub fn put(&self, logical: &str, text: &str) {
        let p = self.root.path(logical);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    pub fn mkdir(&self, logical: &str) {
        std::fs::create_dir_all(self.root.path(logical)).expect("mkdir");
    }

    /// Creates a symlink at `logical` with the raw `target` text.
    pub fn link_raw(&self, logical: &str, target: &str) {
        let p = self.root.path(logical);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::os::unix::fs::symlink(target, p).expect("symlink");
    }

    /// Creates a relative symlink at `logical` pointing at the logical absolute `dest`.
    pub fn link_to(&self, logical: &str, dest: &str) {
        let from_dir = Path::new(logical).parent().expect("parent");
        let ups = from_dir.components().count() - 1; // minus the root component
        let rel = format!("{}{}", "../".repeat(ups), dest.trim_start_matches('/'));
        self.link_raw(logical, &rel);
    }
}

pub fn fixture(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("fixture {}: {e}", p.display()))
}

pub struct Disk<'a> {
    pub name: &'a str,
    /// Logical sysfs path of the block device directory.
    pub path: &'a str,
    pub dev: (u32, u32),
    pub sectors: u64,
    pub rotational: u8,
    pub removable: u8,
    /// Files relative to the `device` directory (`model`, `vendor`, ...).
    pub device_attrs: Vec<(&'a str, &'a str)>,
    /// Where `device` points, relative to the block directory (`../..` for SCSI, `..` for NVMe).
    pub device_link: &'a str,
}

pub fn add_disk(fx: &Fx, d: &Disk<'_>) {
    let p = d.path;
    fx.put(&format!("{p}/size"), &format!("{}\n", d.sectors));
    fx.put(&format!("{p}/dev"), &format!("{}:{}\n", d.dev.0, d.dev.1));
    fx.put(&format!("{p}/removable"), &format!("{}\n", d.removable));
    fx.put(&format!("{p}/ro"), "0\n");
    fx.put(&format!("{p}/hidden"), "0\n");
    fx.put(&format!("{p}/queue/rotational"), &format!("{}\n", d.rotational));
    fx.put(&format!("{p}/queue/logical_block_size"), "512\n");
    fx.put(&format!("{p}/queue/physical_block_size"), "4096\n");
    fx.mkdir(&format!("{p}/holders"));
    fx.mkdir(&format!("{p}/slaves"));
    // The device directory: a real directory next to the block dir, reached through the `device` link.
    let dev_dir = Path::new(p).join(d.device_link).display().to_string();
    let dev_dir = normalize(&dev_dir);
    for (k, v) in &d.device_attrs {
        fx.put(&format!("{dev_dir}/{k}"), &format!("{v}\n"));
    }
    fx.link_raw(&format!("{p}/device"), d.device_link);
    fx.link_to(&format!("/sys/block/{}", d.name), p);
    fx.link_to(&format!("/sys/class/block/{}", d.name), p);
}

fn normalize(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            x => parts.push(x),
        }
    }
    format!("/{}", parts.join("/"))
}

pub fn add_part(fx: &Fx, disk_path: &str, part: &str, number: u32, start: u64, sectors: u64, dev: (u32, u32)) {
    let p = format!("{disk_path}/{part}");
    fx.put(&format!("{p}/partition"), &format!("{number}\n"));
    fx.put(&format!("{p}/start"), &format!("{start}\n"));
    fx.put(&format!("{p}/size"), &format!("{sectors}\n"));
    fx.put(&format!("{p}/dev"), &format!("{}:{}\n", dev.0, dev.1));
    fx.mkdir(&format!("{p}/holders"));
    fx.link_to(&format!("/sys/class/block/{part}"), &p);
}

pub fn add_udev(fx: &Fx, dev: (u32, u32), fs_type: &str, uuid: &str, label: Option<&str>) {
    let mut t = format!("S:disk/by-uuid/{uuid}\nE:ID_FS_TYPE={fs_type}\nE:ID_FS_UUID={uuid}\n");
    if let Some(l) = label {
        t.push_str(&format!("E:ID_FS_LABEL={l}\n"));
    }
    fx.put(&format!("/run/udev/data/b{}:{}", dev.0, dev.1), &t);
}

pub fn add_by_link(fx: &Fx, kind: &str, name: &str, dev_name: &str) {
    fx.link_raw(&format!("/dev/disk/by-{kind}/{name}"), &format!("../../{dev_name}"));
}

pub fn add_holder(fx: &Fx, node_path: &str, holder: &str) {
    fx.link_raw(&format!("{node_path}/holders/{holder}"), &format!("../../../../../virtual/block/{holder}"));
}

pub fn add_slave(fx: &Fx, dm_path: &str, slave: &str) {
    fx.link_raw(&format!("{dm_path}/slaves/{slave}"), &format!("../../../../pci/block/{slave}"));
}
