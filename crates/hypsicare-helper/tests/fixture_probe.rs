//! `HostProbe` and `SystemTools` against fixture trees (no root, no real devices).
#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use hypsicare_helper::error::ProbeError;
use hypsicare_helper::names::DeviceName;
use hypsicare_helper::plan::{SystemTools, Tool, ToolLocator};
use hypsicare_helper::probe::{
    DevNum, DeviceProbe, HostProbe, NodeKind, Purpose, SysScope, parse_devnum, verify_device,
};

fn tree() -> (tempfile::TempDir, HostProbe) {
    let t = tempfile::tempdir().unwrap();
    let sys = t.path().join("sys");
    let dev = t.path().join("dev");
    fs::create_dir_all(sys.join("block/sda")).unwrap();
    fs::write(sys.join("block/sda/dev"), "8:0\n").unwrap();
    fs::create_dir_all(sys.join("block/sdb")).unwrap();
    fs::write(sys.join("block/sdb/dev"), "garbage").unwrap();
    fs::create_dir_all(sys.join("block/sdc")).unwrap();
    fs::create_dir_all(sys.join("class/nvme/nvme0")).unwrap();
    fs::write(sys.join("class/nvme/nvme0/dev"), "241:0\n").unwrap();
    fs::create_dir_all(&dev).unwrap();
    fs::write(dev.join("sda"), "").unwrap(); // regular file pretending to be a disk
    symlink("/etc/passwd", dev.join("sdb")).unwrap();
    symlink("sda", dev.join("sdd")).unwrap();
    let p = HostProbe::with_roots(sys, dev);
    (t, p)
}

#[test]
fn parse_devnum_table() {
    assert_eq!(parse_devnum("259:0\n"), Some(DevNum { major: 259, minor: 0 }));
    assert_eq!(parse_devnum("8:16"), Some(DevNum { major: 8, minor: 16 }));
    for bad in ["", "8", ":", "8:", ":1", "a:b", "8:1:2", "-1:0", " 8:0", "8:0 \n", "99999999999:0", "8:0\n\n"] {
        assert_eq!(parse_devnum(bad), None, "{bad:?}");
    }
}

#[test]
fn sysfs_reading() {
    let (_t, p) = tree();
    assert_eq!(p.sysfs_devnum(SysScope::Block, "sda").unwrap(), Some(DevNum { major: 8, minor: 0 }));
    assert_eq!(p.sysfs_devnum(SysScope::NvmeController, "nvme0").unwrap(), Some(DevNum { major: 241, minor: 0 }));
    assert_eq!(p.sysfs_devnum(SysScope::Block, "nope").unwrap(), None);
    assert_eq!(p.sysfs_devnum(SysScope::Block, "nvme0").unwrap(), None);
    assert_eq!(p.sysfs_devnum(SysScope::Block, "sdb"), Err(ProbeError::SysfsDevUnreadable));
    assert_eq!(p.sysfs_devnum(SysScope::Block, "sdc"), Err(ProbeError::SysfsDevUnreadable));
}

#[test]
fn nodes_are_classified_without_following_symlinks() {
    let (_t, p) = tree();
    assert_eq!(p.stat_node("sda").unwrap().kind, NodeKind::Other);
    assert_eq!(p.stat_node("sdb").unwrap().kind, NodeKind::Symlink);
    assert_eq!(p.stat_node("sdd").unwrap().kind, NodeKind::Symlink);
    assert_eq!(p.stat_node("missing"), Err(ProbeError::NodeMissing));
    // the real /dev/null is a character device
    let real = HostProbe::with_roots("/sys", "/dev");
    let n = real.stat_node("null").unwrap();
    assert_eq!((n.kind, n.rdev), (NodeKind::Char, DevNum { major: 1, minor: 3 }));
}

#[test]
fn verify_against_fixture_tree() {
    let (_t, p) = tree();
    let name = |s: &str| DeviceName::parse(s).unwrap();
    assert_eq!(verify_device(&p, &name("sda"), Purpose::Smart), Err(ProbeError::WrongNodeType));
    assert_eq!(verify_device(&p, &name("sdb"), Purpose::Smart), Err(ProbeError::SysfsDevUnreadable));
    assert_eq!(verify_device(&p, &name("sdd"), Purpose::Smart), Err(ProbeError::NotInSysfs));
    assert_eq!(verify_device(&p, &name("nvme0"), Purpose::NvmeLog), Err(ProbeError::NodeMissing));
}

#[test]
fn tool_lookup_uses_only_the_given_directories() {
    let t = tempfile::tempdir().unwrap();
    let (a, b) = (t.path().join("a"), t.path().join("b"));
    fs::create_dir_all(&a).unwrap();
    fs::create_dir_all(&b).unwrap();
    let make = |dir: &std::path::Path, name: &str, mode: u32| {
        let f = dir.join(name);
        fs::write(&f, "#!/bin/true\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(mode)).unwrap();
    };
    make(&a, "smartctl", 0o644); // not executable
    make(&b, "smartctl", 0o755);
    make(&a, "nvme", 0o775); // group-writable
    make(&a, "real-dmidecode", 0o755);
    symlink("real-dmidecode", a.join("dmidecode")).unwrap(); // a symlink to a trusted file is followed
    fs::create_dir(a.join("sub")).unwrap();
    let tools = SystemTools::in_dirs(vec![a.clone(), b.clone()]);
    assert_eq!(tools.locate(Tool::Smartctl), Some(b.join("smartctl")));
    assert_eq!(tools.locate(Tool::Nvme), None);
    assert_eq!(tools.locate(Tool::Dmidecode), Some(a.join("dmidecode")));
    // PATH is never consulted: an empty directory list finds nothing even though the system has these tools.
    assert_eq!(SystemTools::in_dirs(vec![]).locate(Tool::Smartctl), None);
    assert_eq!(SystemTools::in_dirs(vec![t.path().join("missing")]).locate(Tool::Smartctl), None);
}
