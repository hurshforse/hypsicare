//! Walks sysfs and builds a [`DeviceSnapshot`].

use super::modalias::{AliasIndex, BlacklistSet, normalize_module};
use super::modinfo::{fetch_modinfo, firmware_presence};
use super::taint::TaintInfo;
use super::updates::{PackageUpdateInfo, check_package_update};
use super::{ClassDevice, DeviceRecord, DeviceSnapshot, DriverBinding, ModuleCandidate, ModuleRecord};
use crate::common::valid_module_name;
use hypsicare_core::{CancelToken, CommandRunner, Missing, Reading, SysRoot, Unavailable};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

/// Buses on which "no driver bound" is a meaningful observation.
const JUDGED_BUSES: [&str; 11] =
    ["pci", "usb", "hid", "i2c", "serio", "thunderbolt", "mmc", "virtio", "wmi", "hdaudio", "spi"];
/// Classes in `/sys/class` that hold thousands of nodes and no driver information.
const SKIPPED_CLASSES: [&str; 6] = ["tty", "vc", "vtconsole", "mem", "bdi", "dmi"];
/// PCI base classes for which a missing driver matters: storage, network, display, multimedia,
/// communication, serial bus (USB/FireWire controllers), wireless.
const JUDGED_PCI_BASE_CLASSES: [u32; 7] = [0x01, 0x02, 0x03, 0x04, 0x07, 0x0c, 0x0d];

/// Scan limits and switches.
#[derive(Debug, Clone)]
pub struct DeviceScanOptions {
    /// Run `modinfo` for modules of interest (versions, firmware lists, in-tree state).
    pub run_modinfo: bool,
    /// At most this many `modinfo` invocations.
    pub modinfo_limit: usize,
    /// Stop after this many devices (a note says so).
    pub max_devices: usize,
    /// Only these buses (all when `None`).
    pub buses: Option<Vec<String>>,
}

impl Default for DeviceScanOptions {
    fn default() -> Self {
        Self { run_modinfo: true, modinfo_limit: 80, max_devices: 4000, buses: None }
    }
}

/// Reads devices, drivers and modules.
pub struct DeviceScanner {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
}

impl std::fmt::Debug for DeviceScanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceScanner").finish_non_exhaustive()
    }
}

fn safe_component(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s != "." && s != ".." && !s.contains('/') && !s.contains('\0')
}

fn last_component(p: &Path) -> Option<String> {
    p.file_name().map(|n| n.to_string_lossy().into_owned())
}

fn parse_uevent(text: &str) -> HashMap<String, String> {
    text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn strip_hex(s: &str) -> String {
    s.trim().trim_start_matches("0x").to_ascii_lowercase()
}

impl DeviceScanner {
    /// A scanner reading through `root`, running `modinfo` and package tools through `runner`.
    #[must_use]
    pub fn new(root: &SysRoot, runner: Arc<dyn CommandRunner>) -> Self {
        Self { root: root.clone(), runner }
    }

    fn module_exists(&self, m: &str) -> bool {
        valid_module_name(m) && self.root.is_dir(format!("/sys/module/{m}"))
    }

    /// Loaded (live) or built in.
    fn module_present(&self, m: &str) -> bool {
        self.module_exists(m)
    }

    fn is_builtin(&self, m: &str) -> bool {
        self.module_exists(m) && !self.root.exists(format!("/sys/module/{m}/initstate"))
    }

    fn class_devices(&self, notes: &mut Vec<String>) -> HashMap<String, Vec<ClassDevice>> {
        let mut map: HashMap<String, Vec<ClassDevice>> = HashMap::new();
        let classes = match self.root.list_dir("/sys/class") {
            Reading::Value(v) => v,
            Reading::Unavailable(m) => {
                notes.push(format!("/sys/class unreadable: {m}"));
                return map;
            }
        };
        let mut budget = 6000_usize;
        for class in classes.iter().filter(|c| safe_component(c) && !SKIPPED_CLASSES.contains(&c.as_str())) {
            let Reading::Value(names) = self.root.list_dir(format!("/sys/class/{class}")) else { continue };
            for name in names.into_iter().filter(|n| safe_component(n)) {
                if budget == 0 {
                    notes.push("/sys/class scan stopped at the entry cap".into());
                    return map;
                }
                budget -= 1;
                if let Reading::Value(target) = self.root.read_link(format!("/sys/class/{class}/{name}/device"))
                    && let Some(parent) = last_component(&target)
                {
                    map.entry(parent).or_default().push(ClassDevice { class: class.clone(), name });
                }
            }
        }
        map
    }

    fn judged(bus: &str, name: &str, uevent: &HashMap<String, String>, class_code: Option<u32>) -> bool {
        if !JUDGED_BUSES.contains(&bus) {
            return false;
        }
        match bus {
            "pci" => class_code.is_some_and(|c| JUDGED_PCI_BASE_CLASSES.contains(&(c >> 16))),
            // Only interfaces carry drivers; the device node itself is bound to the generic `usb` driver.
            "usb" => name.contains(':'),
            "i2c" => uevent.get("DEVTYPE").map(String::as_str) != Some("i2c_adapter"),
            _ => true,
        }
    }

    fn device(
        &self,
        bus: &str,
        name: &str,
        aliases: &Reading<AliasIndex>,
        blacklist: &BlacklistSet,
        class_map: &HashMap<String, Vec<ClassDevice>>,
    ) -> DeviceRecord {
        let base = format!("/sys/bus/{bus}/devices/{name}");
        let uevent =
            self.root.read_to_string(format!("{base}/uevent")).value().map(|t| parse_uevent(t)).unwrap_or_default();
        let modalias = match self.root.read_trimmed(format!("{base}/modalias")) {
            Reading::Value(s) if !s.is_empty() => Reading::Value(s),
            other => uevent.get("MODALIAS").filter(|m| !m.is_empty()).map_or_else(
                || match other {
                    Reading::Unavailable(m) => Reading::Unavailable(m),
                    Reading::Value(_) => Reading::missing_with(Unavailable::NotPresent, "device has no modalias"),
                },
                |m| Reading::Value(m.clone()),
            ),
        };
        let (mut vendor_id, mut device_id) = (None, None);
        if let Some(id) = uevent.get("PCI_ID").and_then(|v| v.split_once(':')) {
            vendor_id = Some(id.0.to_ascii_lowercase());
            device_id = Some(id.1.to_ascii_lowercase());
        } else if let Some(p) = uevent.get("PRODUCT") {
            let mut it = p.split('/');
            vendor_id = it.next().map(|v| format!("{v:0>4}").to_ascii_lowercase());
            device_id = it.next().map(|v| format!("{v:0>4}").to_ascii_lowercase());
        }
        if vendor_id.is_none() {
            vendor_id = self.root.read_trimmed(format!("{base}/vendor")).value().map(|v| strip_hex(v));
            device_id = self.root.read_trimmed(format!("{base}/device")).value().map(|v| strip_hex(v));
        }
        let class_code = self
            .root
            .read_trimmed(format!("{base}/class"))
            .value()
            .and_then(|c| u32::from_str_radix(strip_hex(c).as_str(), 16).ok())
            .or_else(|| uevent.get("PCI_CLASS").and_then(|c| u32::from_str_radix(c.trim(), 16).ok()));
        let description = self
            .root
            .read_trimmed(format!("{base}/product"))
            .into_value()
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(128).collect());

        let driver = match self.root.read_link(format!("{base}/driver")) {
            Reading::Value(t) => last_component(&t),
            Reading::Unavailable(_) => uevent.get("DRIVER").cloned(),
        }
        .filter(|d| safe_component(d));
        let binding = match driver {
            Some(drv) => {
                let module = match self.root.read_link(format!("/sys/bus/{bus}/drivers/{drv}/module")) {
                    Reading::Value(t) => last_component(&t),
                    Reading::Unavailable(_) => {
                        let guess = normalize_module(&drv);
                        self.module_exists(&guess).then_some(guess)
                    }
                }
                .map(|m| normalize_module(&m));
                let rivals = match (&modalias, aliases) {
                    (Reading::Value(ma), Reading::Value(idx)) => idx
                        .lookup(ma)
                        .into_iter()
                        .filter(|m| Some(normalize_module(&m.module)) != module)
                        .map(|m| ModuleCandidate {
                            loaded: m.builtin || self.module_present(&m.module),
                            blocked_by: blacklist.blocking(&m.module).cloned(),
                            builtin: m.builtin,
                            module: m.module,
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                DriverBinding::Bound { driver: drv, module, rivals }
            }
            None => {
                let (candidates, known) = match (&modalias, aliases) {
                    (Reading::Value(ma), Reading::Value(idx)) => (
                        idx.lookup(ma)
                            .into_iter()
                            .map(|m| ModuleCandidate {
                                loaded: m.builtin || self.module_present(&m.module),
                                blocked_by: blacklist.blocking(&m.module).cloned(),
                                builtin: m.builtin,
                                module: m.module,
                            })
                            .collect(),
                        true,
                    ),
                    // nothing to look up: no module can claim the device, whatever the list holds
                    (Reading::Unavailable(m), _) if m.kind == Unavailable::NotPresent => (Vec::new(), true),
                    _ => (Vec::new(), false),
                };
                DriverBinding::Unbound { candidates, candidates_known: known }
            }
        };
        DeviceRecord {
            bus: bus.to_string(),
            name: name.to_string(),
            syspath: base,
            judged: Self::judged(bus, name, &uevent, class_code),
            modalias,
            vendor_id,
            device_id,
            class_code,
            description,
            class_devices: class_map.get(name).cloned().unwrap_or_default(),
            binding,
        }
    }

    /// Walks `/sys/bus/*/devices` and `/sys/class`, reads module state, and (optionally) `modinfo`.
    #[must_use]
    pub fn scan(&self, opts: &DeviceScanOptions, cancel: &CancelToken) -> DeviceSnapshot {
        let mut notes = Vec::new();
        let kernel_release = self.root.read_trimmed("/proc/sys/kernel/osrelease");
        let taint = self.root.read_u64("/proc/sys/kernel/tainted").map(TaintInfo::decode);
        let aliases = match &kernel_release {
            Reading::Value(r) => AliasIndex::load(&self.root, r),
            Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
        };
        if let Reading::Unavailable(m) = &aliases {
            notes.push(format!("module aliases unavailable ({m}); 'no driver' findings cannot name candidate modules"));
        }
        let blacklist = BlacklistSet::load(&self.root);
        let class_map = self.class_devices(&mut notes);

        let mut devices = Vec::new();
        match self.root.list_dir("/sys/bus") {
            Reading::Value(buses) => {
                'outer: for bus in buses.into_iter().filter(|b| safe_component(b)) {
                    if opts.buses.as_ref().is_some_and(|w| !w.contains(&bus)) {
                        continue;
                    }
                    let Reading::Value(names) = self.root.list_dir(format!("/sys/bus/{bus}/devices")) else { continue };
                    for name in names.into_iter().filter(|n| safe_component(n)) {
                        if cancel.is_cancelled() {
                            notes.push("scan cancelled; the device list is incomplete".into());
                            break 'outer;
                        }
                        if devices.len() >= opts.max_devices {
                            notes.push(format!("device scan stopped at {} devices", opts.max_devices));
                            break 'outer;
                        }
                        devices.push(self.device(&bus, &name, &aliases, &blacklist, &class_map));
                    }
                }
            }
            Reading::Unavailable(m) => notes.push(format!("/sys/bus unreadable: {m}")),
        }

        // Modules of interest: those behind a bound driver plus anything that tainted the kernel.
        let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for d in &devices {
            if let DriverBinding::Bound { module: Some(m), .. } = &d.binding {
                wanted.entry(m.clone()).or_default().push(format!("{}:{}", d.bus, d.name));
            }
        }
        let mut present_modules: Vec<String> = Vec::new();
        if let Reading::Value(all) = self.root.list_dir("/sys/module") {
            for m in all.into_iter().filter(|m| valid_module_name(m)) {
                present_modules.push(normalize_module(&m));
                let taint_letters =
                    self.root.read_trimmed(format!("/sys/module/{m}/taint")).into_value().unwrap_or_default();
                if !taint_letters.is_empty() {
                    wanted.entry(normalize_module(&m)).or_default();
                }
            }
        }
        let mut modinfo_budget = if opts.run_modinfo { opts.modinfo_limit } else { 0 };
        let mut modules = Vec::new();
        let mut seen = BTreeSet::new();
        for (name, bound) in wanted {
            if cancel.is_cancelled() {
                notes.push("scan cancelled; the module list is incomplete".into());
                break;
            }
            if !valid_module_name(&name) || !seen.insert(name.clone()) {
                continue;
            }
            // `/sys/module` uses the module's real spelling; our names are underscore-normalised.
            let dir_name = if self.module_exists(&name) { name.clone() } else { name.replace('_', "-") };
            let builtin = self.is_builtin(&dir_name);
            let read = |f: &str| {
                if self.module_exists(&dir_name) {
                    self.root.read_trimmed(format!("/sys/module/{dir_name}/{f}"))
                } else {
                    Reading::Unavailable(Missing::not_present(format!("/sys/module/{name}")))
                }
            };
            let taint_letters = read("taint");
            let info = if modinfo_budget > 0 && !builtin {
                modinfo_budget -= 1;
                fetch_modinfo(&*self.runner, &name)
            } else if builtin {
                Reading::missing_with(Unavailable::Unsupported, "built into the kernel: no module file")
            } else {
                Reading::missing_with(Unavailable::NotSampled, "modinfo not run (disabled or limit reached)")
            };
            let in_tree = match (&info, &taint_letters) {
                (Reading::Value(i), _) => {
                    Reading::Value(i.intree && !taint_letters.value().is_some_and(|t| t.contains('O')))
                }
                (_, Reading::Value(t)) if t.contains('O') => Reading::Value(false),
                (_, _) if builtin => Reading::Value(true),
                _ => Reading::missing_with(Unavailable::NotSampled, "needs modinfo to tell in-tree from out-of-tree"),
            };
            let firmware_on_disk = match &info {
                Reading::Value(i) if !i.firmware.is_empty() => {
                    Reading::Value(firmware_presence(&self.root, &i.firmware))
                }
                Reading::Value(_) => Reading::missing_with(Unavailable::NotPresent, "module declares no firmware"),
                Reading::Unavailable(m) => Reading::Unavailable(m.clone()),
            };
            modules.push(ModuleRecord {
                version: read("version"),
                srcversion: read("srcversion"),
                taint: taint_letters,
                in_tree,
                bound_devices: bound,
                info,
                firmware_on_disk,
                builtin,
                name,
            });
        }
        present_modules.sort();
        present_modules.dedup();
        DeviceSnapshot { kernel_release, taint, devices, modules, present_modules, blacklist, notes }
    }

    /// Package ownership and update state for the out-of-tree and bound modules of `snap` (at most `limit`
    /// distinct module files).
    #[must_use]
    pub fn check_updates(&self, snap: &DeviceSnapshot, limit: usize, cancel: &CancelToken) -> Vec<PackageUpdateInfo> {
        let mut out = Vec::new();
        let mut files = BTreeSet::new();
        // Third-party modules first: they are the ones whose drivers ship as separate packages.
        let mut mods: Vec<&ModuleRecord> = snap.modules.iter().filter(|m| !m.builtin).collect();
        mods.sort_by_key(|m| m.in_tree.value().copied().unwrap_or(true));
        for m in mods {
            if cancel.is_cancelled() || out.len() >= limit {
                break;
            }
            let Some(file) = m.info.value().and_then(|i| i.filename.clone()) else { continue };
            if files.insert(file.clone()) {
                out.push(check_package_update(&*self.runner, &m.name, &file));
            }
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    //! A small, programmatic sysfs fixture tree.

    use hypsicare_core::SysRoot;
    use std::path::Path;

    pub(crate) struct Fx {
        _dir: tempfile::TempDir,
        pub(crate) root: SysRoot,
    }

    impl Fx {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().expect("tmp");
            let root = SysRoot::new(dir.path());
            Self { _dir: dir, root }
        }
        pub(crate) fn file(&self, logical: &str, content: &str) {
            let p = self.root.path(logical);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, content).expect("write");
        }
        pub(crate) fn dir(&self, logical: &str) {
            std::fs::create_dir_all(self.root.path(logical)).expect("mkdir");
        }
        pub(crate) fn link(&self, logical: &str, target: &str) {
            let p = self.root.path(logical);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::os::unix::fs::symlink(Path::new(target), p).expect("symlink");
        }
        /// A PCI device with real directory under /sys/devices and the usual links.
        pub(crate) fn pci(&self, addr: &str, vendor: &str, device: &str, class: &str, driver: Option<&str>) {
            let real = format!("/sys/devices/pci0000:00/{addr}");
            self.file(&format!("{real}/vendor"), &format!("0x{vendor}\n"));
            self.file(&format!("{real}/device"), &format!("0x{device}\n"));
            self.file(&format!("{real}/class"), &format!("0x{class}\n"));
            let modalias = format!(
                "pci:v0000{}d0000{}sv00001043sd00008877bc{}sc{}i{}",
                vendor.to_uppercase(),
                device.to_uppercase(),
                &class[0..2],
                &class[2..4],
                &class[4..6]
            );
            self.file(&format!("{real}/modalias"), &format!("{modalias}\n"));
            self.file(
                &format!("{real}/uevent"),
                &format!(
                    "{}PCI_ID={}:{}\nPCI_SLOT_NAME={addr}\nMODALIAS={modalias}\n",
                    driver.map_or(String::new(), |d| format!("DRIVER={d}\n")),
                    vendor.to_uppercase(),
                    device.to_uppercase()
                ),
            );
            self.link(&format!("/sys/bus/pci/devices/{addr}"), &format!("../../../devices/pci0000:00/{addr}"));
            if let Some(d) = driver {
                self.link(&format!("{real}/driver"), &format!("../../../bus/pci/drivers/{d}"));
                self.dir(&format!("/sys/bus/pci/drivers/{d}"));
            }
        }
        pub(crate) fn driver_module(&self, bus: &str, driver: &str, module: &str, loaded: bool) {
            self.link(&format!("/sys/bus/{bus}/drivers/{driver}/module"), &format!("../../../../module/{module}"));
            self.dir(&format!("/sys/module/{module}"));
            if loaded {
                self.file(&format!("/sys/module/{module}/initstate"), "live\n");
                self.file(&format!("/sys/module/{module}/taint"), "\n");
                self.file(&format!("/sys/module/{module}/refcnt"), "0\n");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::Fx;
    use super::*;
    use crate::devices::BlacklistKind;
    use hypsicare_core::ScriptedCommandRunner;

    fn scanner(fx: &Fx, r: Arc<ScriptedCommandRunner>) -> DeviceScanner {
        let runner: Arc<dyn CommandRunner> = r;
        DeviceScanner::new(&fx.root, runner)
    }

    fn base() -> Fx {
        let fx = Fx::new();
        fx.file("/proc/sys/kernel/osrelease", "6.8.0-test\n");
        fx.file("/proc/sys/kernel/tainted", "12289\n"); // P, O, E
        fx.file("/proc/cmdline", "ro quiet\n");
        fx.file(
            "/lib/modules/6.8.0-test/modules.alias",
            "alias pci:v00001002d000073BFsv*sd*bc03sc*i* amdgpu\nalias pci:v00001002d000073BFsv*sd*bc03sc*i* radeon\nalias pci:v000010ECd00008168sv*sd*bc02sc*i* r8169\nalias pci:v000014C3d00007961sv*sd*bc02sc*i* mt7921e\nalias pci:v00008086d0000A0F0sv*sd*bc02sc*i* iwlwifi\nalias pci:v000010DEd00002684sv*sd*bc03sc*i* nouveau\nalias pci:v000010DEd00002684sv*sd*bc03sc*i* nvidia\n",
        );
        fx
    }

    #[test]
    fn bound_device_resolves_driver_module_and_class_devices() {
        let fx = base();
        fx.pci("0000:0c:00.0", "1002", "73bf", "030000", Some("amdgpu"));
        fx.driver_module("pci", "amdgpu", "amdgpu", true);
        fx.file("/sys/module/amdgpu/version", "6.8.5\n");
        fx.file("/sys/module/amdgpu/srcversion", "ABCDEF\n");
        // class devices
        fx.dir("/sys/devices/pci0000:00/0000:0c:00.0/drm/card0");
        fx.link("/sys/devices/pci0000:00/0000:0c:00.0/drm/card0/device", "../../../0000:0c:00.0");
        fx.link("/sys/class/drm/card0", "../../devices/pci0000:00/0000:0c:00.0/drm/card0");
        let r = Arc::new(ScriptedCommandRunner::new());
        r.ok("modinfo", &["amdgpu"], "filename: /lib/modules/6.8.0-test/kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko.zst\nintree: Y\nfirmware: amdgpu/navi21_ce.bin\nversion: 6.8.5\n");
        let snap = scanner(&fx, r).scan(&DeviceScanOptions::default(), &CancelToken::new());
        assert_eq!(snap.kernel_release.value().map(String::as_str), Some("6.8.0-test"));
        assert_eq!(snap.taint.value().map(|t| t.letters()), Some("POE".to_string()));
        let d = snap.devices.iter().find(|d| d.name == "0000:0c:00.0").expect("device");
        assert_eq!(
            d.binding,
            DriverBinding::Bound {
                driver: "amdgpu".into(),
                module: Some("amdgpu".into()),
                // radeon also claims this alias in the fixture's modules.alias: recorded as a (dormant) rival.
                rivals: vec![ModuleCandidate {
                    module: "radeon".into(),
                    builtin: false,
                    loaded: false,
                    blocked_by: None
                }],
            }
        );
        assert_eq!(d.vendor_id.as_deref(), Some("1002"));
        assert_eq!(d.device_id.as_deref(), Some("73bf"));
        assert_eq!(d.class_code, Some(0x03_0000));
        assert!(d.judged);
        assert_eq!(d.class_devices, vec![ClassDevice { class: "drm".into(), name: "card0".into() }]);
        let m = snap.module("amdgpu").expect("module");
        assert!(!m.builtin);
        assert_eq!(m.version.value().map(String::as_str), Some("6.8.5"));
        assert_eq!(m.in_tree.value(), Some(&true));
        assert_eq!(m.bound_devices, vec!["pci:0000:0c:00.0".to_string()]);
        assert_eq!(m.firmware_on_disk.value(), Some(&(0, 1)));
    }

    #[test]
    fn unbound_device_lists_candidates_with_loaded_and_blocked_state() {
        let fx = base();
        fx.pci("0000:01:00.0", "10de", "2684", "030000", None);
        fx.dir("/sys/module/nouveau");
        fx.file("/sys/module/nouveau/initstate", "live\n");
        fx.file("/etc/modprobe.d/blacklist-nouveau.conf", "blacklist nouveau\ninstall nvidia /bin/false\n");
        let r = Arc::new(ScriptedCommandRunner::new());
        let snap = scanner(&fx, r).scan(&DeviceScanOptions::default(), &CancelToken::new());
        let d = &snap.devices[0];
        let DriverBinding::Unbound { candidates, candidates_known } = &d.binding else { panic!("bound") };
        assert!(*candidates_known);
        let by = |n: &str| candidates.iter().find(|c| c.module == n).expect("candidate");
        assert!(by("nouveau").loaded);
        assert_eq!(by("nouveau").blocked_by.as_ref().map(|b| b.kind), Some(BlacklistKind::AliasOnly));
        assert!(!by("nvidia").loaded);
        assert_eq!(by("nvidia").blocked_by.as_ref().map(|b| b.kind), Some(BlacklistKind::InstallOverride));
    }

    #[test]
    fn unjudged_buses_and_classes_are_not_flagged() {
        let fx = base();
        fx.pci("0000:00:00.0", "1022", "1480", "060000", None); // host bridge: not judged
        fx.pci("0000:03:00.0", "14c3", "7961", "028000", None); // wireless/network: judged
        fx.dir("/sys/devices/platform/foo");
        fx.link("/sys/bus/platform/devices/foo", "../../../devices/platform/foo");
        fx.file("/sys/devices/usb1/1-2/uevent", "DEVTYPE=usb_device\nPRODUCT=46d/c52b/1211\n");
        fx.file("/sys/devices/usb1/1-2/product", "USB Receiver\n");
        fx.link("/sys/bus/usb/devices/1-2", "../../../devices/usb1/1-2");
        fx.file("/sys/devices/usb1/1-2:1.0/uevent", "DEVTYPE=usb_interface\nDRIVER=usbhid\nINTERFACE=3/1/2\n");
        fx.link("/sys/bus/usb/devices/1-2:1.0", "../../../devices/usb1/1-2:1.0");
        let snap = scanner(&fx, Arc::new(ScriptedCommandRunner::new()))
            .scan(&DeviceScanOptions { run_modinfo: false, ..Default::default() }, &CancelToken::new());
        let get = |b: &str, n: &str| snap.devices.iter().find(|d| d.bus == b && d.name == n).expect("device");
        assert!(!get("pci", "0000:00:00.0").judged);
        assert!(get("pci", "0000:03:00.0").judged);
        assert!(!get("platform", "foo").judged);
        assert!(!get("usb", "1-2").judged, "usb device node is not judged");
        assert_eq!(get("usb", "1-2").description.as_deref(), Some("USB Receiver"));
        assert_eq!(get("usb", "1-2").vendor_id.as_deref(), Some("046d"));
        assert!(get("usb", "1-2:1.0").judged);
        assert_eq!(
            get("usb", "1-2:1.0").binding,
            DriverBinding::Bound { driver: "usbhid".into(), module: None, rivals: Vec::new() }
        );
    }

    #[test]
    fn a_device_without_a_modalias_is_not_reported_as_an_unreadable_alias_list() {
        let fx = Fx::new();
        fx.file("/proc/sys/kernel/osrelease", "6.8.0-test\n");
        fx.file("/lib/modules/6.8.0-test/modules.alias", "alias acpi*:PNP0C0A:* battery\n");
        fx.pci("0000:03:00.0", "14c3", "7961", "028000", None);
        let base = "/sys/devices/pci0000:00/0000:03:00.0";
        fx.file(&format!("{base}/modalias"), "\n");
        fx.file(&format!("{base}/uevent"), "PCI_ID=14C3:7961\n");
        let snap = scanner(&fx, Arc::new(ScriptedCommandRunner::new()))
            .scan(&DeviceScanOptions::default(), &CancelToken::new());
        let d = &snap.devices[0];
        assert!(d.modalias.value().is_none(), "{:?}", d.modalias);
        let DriverBinding::Unbound { candidates, candidates_known } = &d.binding else { panic!("bound") };
        assert!(candidates.is_empty() && *candidates_known);
        let found = crate::devices::analyze_devices(&snap, &[], &[]);
        let f = &found.findings.iter().find(|f| f.subject.ends_with("0000:03:00.0")).expect("finding").finding;
        assert!(f.summary.contains("reports no modalias"), "{}", f.summary);
        assert!(!f.summary.contains("could not be read") && f.missing.is_empty(), "{f:?}");
    }

    #[test]
    fn missing_alias_file_makes_candidates_unknown_not_empty() {
        let fx = Fx::new();
        fx.file("/proc/sys/kernel/osrelease", "9.9.9\n");
        fx.pci("0000:03:00.0", "14c3", "7961", "028000", None);
        let snap = scanner(&fx, Arc::new(ScriptedCommandRunner::new()))
            .scan(&DeviceScanOptions::default(), &CancelToken::new());
        let DriverBinding::Unbound { candidates_known, .. } = &snap.devices[0].binding else { panic!("bound") };
        assert!(!candidates_known);
        assert!(snap.notes.iter().any(|n| n.contains("aliases unavailable")));
        assert!(snap.taint.is_unavailable());
    }

    #[test]
    fn tainting_module_is_recorded_out_of_tree() {
        let fx = base();
        fx.dir("/sys/module/nvidia");
        fx.file("/sys/module/nvidia/initstate", "live\n");
        fx.file("/sys/module/nvidia/taint", "PO\n");
        fx.file("/sys/module/nvidia/version", "565.57.01\n");
        let r = Arc::new(ScriptedCommandRunner::new());
        r.ok(
            "modinfo",
            &["nvidia"],
            "filename: /lib/modules/6.8.0-test/extra/nvidia.ko.xz\nlicense: NVIDIA\nsigner: akmods\n",
        );
        let snap = scanner(&fx, r).scan(&DeviceScanOptions::default(), &CancelToken::new());
        let m = snap.module("nvidia").expect("module");
        assert_eq!(m.taint.value().map(String::as_str), Some("PO"));
        assert_eq!(m.in_tree.value(), Some(&false));
    }

    #[test]
    fn builtin_driver_module_and_caps() {
        let fx = base();
        fx.pci("0000:00:01.1", "1022", "1483", "060400", Some("pcieport"));
        fx.driver_module("pci", "pcieport", "pcieportdrv", false);
        let snap = scanner(&fx, Arc::new(ScriptedCommandRunner::new()))
            .scan(&DeviceScanOptions::default(), &CancelToken::new());
        let m = snap.module("pcieportdrv").expect("builtin module recorded");
        assert!(m.builtin);
        assert_eq!(m.in_tree.value(), Some(&true));
        assert!(m.info.is_unavailable());
        let capped = scanner(&fx, Arc::new(ScriptedCommandRunner::new()))
            .scan(&DeviceScanOptions { max_devices: 0, ..Default::default() }, &CancelToken::new());
        assert!(capped.devices.is_empty());
        assert!(capped.notes.iter().any(|n| n.contains("stopped")));
        let c = CancelToken::new();
        c.cancel();
        let cancelled = scanner(&fx, Arc::new(ScriptedCommandRunner::new())).scan(&DeviceScanOptions::default(), &c);
        assert!(cancelled.notes.iter().any(|n| n.contains("cancelled")));
    }

    #[test]
    fn scan_of_an_empty_machine_reports_unavailable_not_zero() {
        let fx = Fx::new();
        let snap = scanner(&fx, Arc::new(ScriptedCommandRunner::new()))
            .scan(&DeviceScanOptions::default(), &CancelToken::new());
        assert!(snap.devices.is_empty());
        assert!(snap.kernel_release.is_unavailable());
        assert!(snap.taint.is_unavailable());
        assert!(snap.notes.iter().any(|n| n.contains("/sys/bus unreadable")));
    }

    #[test]
    fn update_check_uses_module_files_and_dedups() {
        let fx = base();
        fx.dir("/sys/module/nvidia");
        fx.file("/sys/module/nvidia/initstate", "live\n");
        fx.file("/sys/module/nvidia/taint", "PO\n");
        let r = Arc::new(ScriptedCommandRunner::new());
        let f = "/lib/modules/6.8.0-test/extra/nvidia.ko.xz";
        r.ok("modinfo", &["nvidia"], &format!("filename: {f}\n"));
        r.ok("rpm", &["-qf", "--queryformat", "%{NAME}\\t%{VERSION}-%{RELEASE}\\n", "--", f], "kmod-nvidia\t1-1\n");
        r.exit("dnf", &["--quiet", "--cacheonly", "check-update", "--", "kmod-nvidia"], 0, "", "");
        let s = scanner(&fx, r);
        let snap = s.scan(&DeviceScanOptions::default(), &CancelToken::new());
        let ups = s.check_updates(&snap, 10, &CancelToken::new());
        assert_eq!(ups.len(), 1);
        assert_eq!(ups[0].module, "nvidia");
    }
}
