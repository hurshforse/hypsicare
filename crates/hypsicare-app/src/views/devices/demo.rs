//! The synthetic machine behind `--demo` and the tests: a fixed set of devices that exercises every state
//! the view has to show (no driver, load failure, firmware failure, a driver conflict, an update, a sleeping
//! device, unreadable data). All names and ids are made up; nothing is read from this computer.

use super::{DevicesData, DevicesProvider};
use hypsicare_core::{
    CancelToken, Confidence, Event, EventOrigin, EventSource, Evidence, Finding, Missing, Novelty, Reading, Severity,
    Timestamp,
};
use hypsicare_sysmgmt::ProposedChange;
use hypsicare_sysmgmt::devices::{
    BlacklistEntry, BlacklistKind, BlacklistSet, ClassDevice, DeviceAnalysis, DeviceFinding, DeviceIssueKind,
    DeviceRecord, DeviceSnapshot, DriverBinding, FirmwareObservation, FirmwareOutcome, ModInfo, ModuleCandidate,
    ModuleRecord, PackageManager, PackageUpdateInfo, TaintInfo, UpdateStatus,
};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// What the demo does with an approved change: it records the exact command and touches nothing.
pub(crate) struct DemoDevices {
    now_ms: i64,
    applied: Mutex<Vec<String>>,
    fail_apply: bool,
    /// The confirm flow is switched on (tests of it); otherwise Apply is disabled like on a real machine.
    allow_apply: bool,
}

impl DemoDevices {
    /// The demo machine. Apply is disabled, as on a real machine: this version does not apply changes.
    pub(crate) fn new(now_ms: i64) -> Self {
        Self { now_ms, applied: Mutex::new(Vec::new()), fail_apply: false, allow_apply: false }
    }

    /// A demo machine whose Apply works (synthetically), for exercising the confirmation flow in tests.
    pub(crate) fn applying(now_ms: i64) -> Self {
        Self { allow_apply: true, ..Self::new(now_ms) }
    }

    /// A demo whose applied changes fail (the unhappy path of the confirm flow).
    pub(crate) fn failing(now_ms: i64) -> Self {
        Self { fail_apply: true, ..Self::applying(now_ms) }
    }
}

impl DevicesProvider for DemoDevices {
    fn load(&self, _cancel: &CancelToken) -> Result<DevicesData, Missing> {
        Ok(data(self.now_ms))
    }

    fn apply_blocker(&self) -> Option<String> {
        (!self.allow_apply).then(|| super::APPLY_NOT_PROVIDED.to_string())
    }

    fn apply(&self, change: &ProposedChange, _cancel: &CancelToken) -> Result<String, String> {
        let cmd = change.display_command();
        self.applied.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(cmd.clone());
        if self.fail_apply {
            Err("modprobe: ERROR: could not insert 'xyz_fake': Operation not permitted (synthetic failure)".into())
        } else {
            Ok(format!("{cmd}: finished (synthetic, nothing was changed)"))
        }
    }

    fn is_demo(&self) -> bool {
        true
    }

    fn applied(&self) -> Vec<String> {
        self.applied.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

/// A provider whose scan fails (the read-failed state of the whole view).
pub(crate) struct FailingDevices;

impl DevicesProvider for FailingDevices {
    fn load(&self, _cancel: &CancelToken) -> Result<DevicesData, Missing> {
        Err(Missing::error("could not read /sys/bus: Input/output error (synthetic)"))
    }
    fn apply_blocker(&self) -> Option<String> {
        Some("nothing was read".into())
    }
    fn apply(&self, _c: &ProposedChange, _k: &CancelToken) -> Result<String, String> {
        Err("nothing was read".into())
    }
    fn is_demo(&self) -> bool {
        true
    }
    fn applied(&self) -> Vec<String> {
        Vec::new()
    }
}

/// A provider with no devices and no findings (the empty state).
pub(crate) struct EmptyDevices;

impl DevicesProvider for EmptyDevices {
    fn load(&self, _cancel: &CancelToken) -> Result<DevicesData, Missing> {
        Ok(DevicesData {
            snapshot: DeviceSnapshot {
                kernel_release: Reading::Value("6.99.0-demo".into()),
                taint: Reading::Value(TaintInfo::decode(0)),
                devices: Vec::new(),
                modules: Vec::new(),
                present_modules: Vec::new(),
                blacklist: BlacklistSet::default(),
                notes: Vec::new(),
            },
            analysis: DeviceAnalysis::default(),
            updates: Vec::new(),
            events: Vec::new(),
            log_gap: None,
        })
    }
    fn apply_blocker(&self) -> Option<String> {
        None
    }
    fn apply(&self, _c: &ProposedChange, _k: &CancelToken) -> Result<String, String> {
        Err("nothing to apply".into())
    }
    fn is_demo(&self) -> bool {
        true
    }
    fn applied(&self) -> Vec<String> {
        Vec::new()
    }
}

fn ev(now_ms: i64, ago_s: i64, id: u32, sev: Severity, msg: &str) -> Event {
    let mut e = Event::new(
        Timestamp::new(now_ms - ago_s * 1000, (86_400 - ago_s.unsigned_abs()) * 1_000_000_000),
        sev,
        EventSource::Kernel,
        msg,
        EventOrigin::new("kmsg", format!("demo:dev:{id}")),
    );
    e.component = Some("kernel".into());
    e
}

#[allow(clippy::too_many_arguments)]
fn dev(
    bus: &str,
    name: &str,
    description: Option<&str>,
    ids: Option<(&str, &str)>,
    class_code: Option<u32>,
    class_devices: &[(&str, &str)],
    modalias: Reading<String>,
    binding: DriverBinding,
) -> DeviceRecord {
    DeviceRecord {
        bus: bus.into(),
        name: name.into(),
        syspath: format!("/sys/bus/{bus}/devices/{name}"),
        modalias,
        vendor_id: ids.map(|i| i.0.into()),
        device_id: ids.map(|i| i.1.into()),
        class_code,
        description: description.map(Into::into),
        class_devices: class_devices
            .iter()
            .map(|(c, n)| ClassDevice { class: (*c).into(), name: (*n).into() })
            .collect(),
        binding,
        judged: true,
    }
}

fn bound(driver: &str, module: Option<&str>) -> DriverBinding {
    DriverBinding::Bound { driver: driver.into(), module: module.map(Into::into), rivals: Vec::new() }
}

fn cand(module: &str, loaded: bool, blocked: Option<BlacklistEntry>) -> ModuleCandidate {
    ModuleCandidate { module: module.into(), builtin: false, loaded, blocked_by: blocked }
}

fn module(
    name: &str,
    version: Reading<String>,
    in_tree: Reading<bool>,
    fw: Reading<(usize, usize)>,
    taint: &str,
    bound_devices: &[&str],
    fw_files: &[&str],
) -> ModuleRecord {
    ModuleRecord {
        name: name.into(),
        builtin: false,
        version,
        srcversion: Reading::Value("A1B2C3D4E5F60718293A4B5".into()),
        taint: Reading::Value(taint.into()),
        in_tree,
        bound_devices: bound_devices.iter().map(|s| (*s).into()).collect(),
        info: Reading::Value(ModInfo {
            filename: Some(format!("/lib/modules/6.99.0-demo/kernel/drivers/{name}.ko.zst")),
            version: None,
            srcversion: None,
            vermagic: Some("6.99.0-demo SMP preempt mod_unload".into()),
            license: Some("GPL".into()),
            description: Some(format!("Synthetic description of {name}")),
            intree: true,
            signer: None,
            firmware: fw_files.iter().map(|s| (*s).into()).collect(),
            depends: Vec::new(),
        }),
        firmware_on_disk: fw,
    }
}

#[allow(clippy::too_many_arguments)]
fn finding(
    id: &str,
    title: &str,
    conf: Confidence,
    sev: Severity,
    summary: &str,
    evidence: Vec<Evidence>,
    missing: &[&str],
    next: &[&str],
) -> Finding {
    Finding {
        id: id.into(),
        title: title.into(),
        confidence: conf,
        severity: sev,
        summary: summary.into(),
        evidence,
        missing: missing.iter().map(|s| (*s).into()).collect(),
        next_tests: next.iter().map(|s| (*s).into()).collect(),
        novelty: Novelty::Unknown,
    }
}

fn evidence(description: &str, ids: &[u32]) -> Evidence {
    Evidence {
        description: description.into(),
        events: ids.iter().map(|i| EventOrigin::new("kmsg", format!("demo:dev:{i}"))).collect(),
        metrics: Vec::new(),
        test: None,
    }
}

/// The synthetic machine at `now_ms`.
#[allow(clippy::too_many_lines)]
pub(crate) fn data(now_ms: i64) -> DevicesData {
    let blocked = BlacklistEntry {
        module: "nouveau".into(),
        kind: BlacklistKind::AliasOnly,
        source: "/etc/modprobe.d/demo-nvidia.conf:2".into(),
    };
    let devices = vec![
        dev(
            "pci",
            "0000:00:02.0",
            Some("Demo Graphics Controller (integrated)"),
            Some(("8086", "46a6")),
            Some(0x03_0000),
            &[("drm", "card0")],
            Reading::Value("pci:v00008086d000046A6sv00001028sd00000A5Fbc03sc00i00".into()),
            bound("i915", Some("i915")),
        ),
        dev(
            "pci",
            "0000:01:00.0",
            Some("Demo Discrete GPU"),
            Some(("10de", "2684")),
            Some(0x03_0000),
            &[("drm", "card1")],
            Reading::Unavailable(Missing::asleep("runtime suspended (D3cold); reading it would wake the card")),
            DriverBinding::Bound {
                driver: "nvidia".into(),
                module: Some("nvidia".into()),
                rivals: vec![cand("nouveau", true, Some(blocked.clone()))],
            },
        ),
        dev(
            "pci",
            "0000:03:00.0",
            Some("Demo Wi-Fi 6E adapter"),
            Some(("10ec", "8852")),
            Some(0x02_8000),
            &[("net", "wlp3s0")],
            Reading::Value("pci:v000010ECd00008852sv000010ECsd00008852bc02sc80i00".into()),
            bound("rtw89_8852be", Some("rtw89_8852be")),
        ),
        dev(
            "pci",
            "0000:04:00.0",
            Some("Demo Gigabit Ethernet"),
            Some(("10ec", "8168")),
            Some(0x02_0000),
            &[("net", "enp4s0")],
            Reading::Value("pci:v000010ECd00008168sv00001043sd00008677bc02sc00i00".into()),
            bound("r8169", Some("r8169")),
        ),
        dev(
            "pci",
            "0000:05:00.0",
            Some("Demo NVMe SSD Controller"),
            Some(("144d", "a80a")),
            Some(0x01_0802),
            &[("nvme", "nvme0")],
            Reading::Value("pci:v0000144Dd0000A80Asv0000144Dsd0000A801bc01sc08i02".into()),
            bound("nvme", Some("nvme")),
        ),
        dev(
            "pci",
            "0000:00:1f.3",
            Some("Demo Audio Controller"),
            Some(("8086", "51c8")),
            Some(0x04_0300),
            &[("sound", "card2")],
            Reading::Value("pci:v00008086d000051C8sv00001028sd00000A5Fbc04sc03i00".into()),
            bound("snd_hda_intel", Some("snd_hda_intel")),
        ),
        dev(
            "pci",
            "0000:00:14.0",
            Some("Demo USB 3.2 xHCI Host Controller"),
            Some(("8086", "51ed")),
            Some(0x0c_0330),
            &[],
            Reading::Value("pci:v00008086d000051EDsv00001028sd00000A5Fbc0Csc03i30".into()),
            bound("xhci_hcd", None),
        ),
        dev(
            "pci",
            "0000:00:1c.0",
            Some("Demo PCIe Root Port"),
            Some(("8086", "51b8")),
            Some(0x06_0400),
            &[],
            Reading::Value("pci:v00008086d000051B8sv00000000sd00000000bc06sc04i00".into()),
            bound("pcieport", None),
        ),
        dev(
            "pci",
            "0000:06:00.0",
            Some("Demo Capture Card (vendor 1c2d)"),
            Some(("1c2d", "0042")),
            Some(0x04_8000),
            &[],
            Reading::Value("pci:v00001C2Dd00000042sv00001C2Dsd00000001bc04sc80i00".into()),
            DriverBinding::Unbound { candidates: vec![cand("demo_capture", false, None)], candidates_known: true },
        ),
        dev(
            "usb",
            "1-3",
            Some("Demo Integrated Webcam"),
            Some(("0c45", "6a10")),
            None,
            &[("video4linux", "video0")],
            Reading::Value("usb:v0C45p6A10d0100dcEFdsc02dp01ic0Eisc01ip00in00".into()),
            bound("uvcvideo", Some("uvcvideo")),
        ),
        dev(
            "usb",
            "1-4",
            Some("Demo Bluetooth Radio"),
            Some(("8087", "0033")),
            None,
            &[("bluetooth", "hci0")],
            Reading::Value("usb:v8087p0033d0001dcE0dsc01dp01icE0isc01ip01in00".into()),
            bound("btusb", Some("btusb")),
        ),
        dev(
            "usb",
            "1-5.1",
            Some("Demo Fingerprint Reader"),
            Some(("27c6", "609c")),
            None,
            &[],
            Reading::Unavailable(Missing::permission_denied("the modalias attribute is not readable by this user")),
            DriverBinding::Unbound { candidates: Vec::new(), candidates_known: false },
        ),
        dev(
            "usb",
            "2-1",
            Some("Demo Unlabelled Gadget"),
            Some(("dead", "beef")),
            None,
            &[],
            Reading::Value("usb:vDEADpBEEFd0100dc00dsc00dp00icFFisc00ip00in00".into()),
            DriverBinding::Unbound { candidates: Vec::new(), candidates_known: true },
        ),
    ];

    let modules = vec![
        module(
            "i915",
            Reading::Unavailable(Missing::not_present("in-tree module without a version")),
            Reading::Value(true),
            Reading::Value((3, 0)),
            "",
            &["pci:0000:00:02.0"],
            &["i915/tgl_dmc_ver2_12.bin", "i915/adlp_guc_70.bin", "i915/adlp_huc_7.9.3.bin"],
        ),
        module(
            "nvidia",
            Reading::Value("550.54.14".into()),
            Reading::Value(false),
            Reading::Unavailable(Missing::unsupported("firmware is bundled inside the proprietary module")),
            "PO",
            &["pci:0000:01:00.0"],
            &[],
        ),
        module(
            "rtw89_8852be",
            Reading::Unavailable(Missing::not_present("in-tree module without a version")),
            Reading::Value(true),
            Reading::Value((0, 1)),
            "",
            &["pci:0000:03:00.0"],
            &["rtw89/rtw8852b_fw-1.bin"],
        ),
        module(
            "r8169",
            Reading::Unavailable(Missing::not_present("in-tree module without a version")),
            Reading::Value(true),
            Reading::Value((1, 0)),
            "",
            &["pci:0000:04:00.0"],
            &["rtl_nic/rtl8168h-2.fw"],
        ),
        module(
            "nvme",
            Reading::Unavailable(Missing::unsupported("the module exports no version attribute")),
            Reading::Value(true),
            Reading::Value((0, 0)),
            "",
            &["pci:0000:05:00.0"],
            &[],
        ),
        module(
            "snd_hda_intel",
            Reading::Unavailable(Missing::not_present("in-tree module without a version")),
            Reading::Value(true),
            Reading::Value((0, 0)),
            "",
            &["pci:0000:00:1f.3"],
            &[],
        ),
        module(
            "uvcvideo",
            Reading::Value("1.1.2".into()),
            Reading::Value(true),
            Reading::Value((0, 0)),
            "",
            &["usb:1-3"],
            &[],
        ),
        module(
            "btusb",
            Reading::Value("0.8".into()),
            Reading::Value(true),
            Reading::Value((1, 1)),
            "",
            &["usb:1-4"],
            &["intel/ibt-0040-0041.sfi", "intel/ibt-0040-0041.ddc"],
        ),
    ];

    let mut snapshot = DeviceSnapshot {
        kernel_release: Reading::Value("6.99.0-demo".into()),
        taint: Reading::Value(TaintInfo::decode(0x1001)),
        devices,
        modules,
        present_modules: [
            "btusb",
            "i915",
            "nouveau",
            "nvidia",
            "nvme",
            "r8169",
            "rtw89_8852be",
            "snd_hda_intel",
            "uvcvideo",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect(),
        blacklist: BlacklistSet { entries: vec![blocked], unreadable: Vec::new() },
        notes: vec!["Synthetic machine: nothing here was read from this computer.".into()],
    };
    snapshot.present_modules.sort();

    let events = vec![
        ev(now_ms, 5400, 1, Severity::Warning, "rtw89_8852be 0000:03:00.0: loading firmware rtw89/rtw8852b_fw-1.bin"),
        ev(
            now_ms,
            5399,
            2,
            Severity::Error,
            "rtw89_8852be 0000:03:00.0: Direct firmware load for rtw89/rtw8852b_fw-1.bin failed with error -2",
        ),
        ev(now_ms, 5398, 3, Severity::Error, "rtw89_8852be 0000:03:00.0: failed to load firmware (synthetic message)"),
        ev(now_ms, 5200, 4, Severity::Warning, "nouveau 0000:01:00.0: unknown chipset (synthetic message)"),
        ev(now_ms, 5190, 5, Severity::Notice, "nvidia: module license 'NVIDIA' taints kernel."),
        ev(
            now_ms,
            5180,
            6,
            Severity::Warning,
            "nvidia 0000:01:00.0: both nouveau and nvidia claim this device (synthetic message)",
        ),
        ev(
            now_ms,
            5000,
            7,
            Severity::Warning,
            "Bluetooth: hci0: Failed to load Intel firmware file intel/ibt-0040-0041.ddc (-2)",
        ),
        ev(
            now_ms,
            4000,
            8,
            Severity::Info,
            "i915 0000:00:02.0: [drm] Finished loading DMC firmware i915/tgl_dmc_ver2_12.bin (v2.12)",
        ),
        ev(
            now_ms,
            3000,
            9,
            Severity::Error,
            "demo_vboxlike: module verification failed: signature and/or required key missing - tainting kernel",
        ),
        ev(
            now_ms,
            2900,
            10,
            Severity::Error,
            "modprobe: ERROR: could not insert 'demo_vboxlike': Key was rejected by service",
        ),
    ];

    let o = |i: u32| EventOrigin::new("kmsg", format!("demo:dev:{i}"));
    let mut device_events: BTreeMap<String, Vec<EventOrigin>> = BTreeMap::new();
    device_events.insert("pci:0000:03:00.0".into(), vec![o(1), o(2), o(3)]);
    device_events.insert("pci:0000:01:00.0".into(), vec![o(4), o(5), o(6)]);
    device_events.insert("usb:1-4".into(), vec![o(7)]);
    device_events.insert("pci:0000:00:02.0".into(), vec![o(8)]);

    let findings = vec![
        DeviceFinding {
            kind: DeviceIssueKind::FirmwareLoadFailed,
            subject: "pci:0000:03:00.0".into(),
            finding: finding(
                "device.firmware.rtw89_8852be",
                "Firmware rtw89/rtw8852b_fw-1.bin did not load for the Wi-Fi adapter",
                Confidence::Verified,
                Severity::Error,
                "The kernel asked for rtw89/rtw8852b_fw-1.bin and the file was not found (error -2). The adapter may run on a fallback or not at all.",
                vec![evidence(
                    "The kernel log records the failed load, error -2 means the file is missing.",
                    &[1, 2, 3],
                )],
                &["Whether /lib/firmware holds a newer file under another name."],
                &["Wi-Fi throughput test (after the firmware package is updated)"],
            ),
            proposed: vec![ProposedChange::new(
                "Unload the module, so that it reads its firmware again when it is loaded next. Do this after the firmware package is updated.",
                ["modprobe", "-r", "rtw89_8852be"],
                true,
            )],
        },
        DeviceFinding {
            kind: DeviceIssueKind::UpdateAvailable,
            subject: "linux-firmware".into(),
            finding: finding(
                "device.update.linux-firmware",
                "A newer linux-firmware package is available",
                Confidence::Verified,
                Severity::Notice,
                "The cached package metadata lists linux-firmware 20261101-1 while 20260820-1 is installed. It ships rtw89 and Intel Bluetooth firmware.",
                vec![evidence("Package metadata (cached, not refreshed by Hypsicare).", &[])],
                &["The metadata is the last one the package manager downloaded; it may be out of date."],
                &[],
            ),
            proposed: vec![ProposedChange::new(
                "Update linux-firmware from 20260820-1 to 20261101-1. Needs root; run it yourself or through your software centre.",
                ["dnf", "upgrade", "--refresh", "linux-firmware"],
                true,
            )],
        },
        DeviceFinding {
            kind: DeviceIssueKind::SuspectedConflict,
            subject: "nouveau, nvidia".into(),
            finding: finding(
                "device.conflict.nouveau-nvidia",
                "nouveau and nvidia both claim the discrete GPU",
                Confidence::Suspected,
                Severity::Warning,
                "Both modules match the card. nouveau is loaded although a blacklist rule exists, and the rule only stops automatic loading by alias.",
                vec![evidence("Both modules logged probe messages for 0000:01:00.0.", &[4, 6])],
                &["Whether the initramfs loads nouveau early (not inspected)."],
                &["GPU stress test on the nvidia driver"],
            ),
            proposed: vec![ProposedChange::new(
                "Unload nouveau now. The blacklist rule alone does not stop an explicit or early load.",
                ["modprobe", "-r", "nouveau"],
                true,
            )],
        },
        DeviceFinding {
            kind: DeviceIssueKind::NoDriver,
            subject: "pci:0000:06:00.0".into(),
            finding: finding(
                "device.nodriver.pci:0000:06:00.0",
                "No driver is bound to the capture card",
                Confidence::Verified,
                Severity::Warning,
                "The device is present and a module claims its modalias (demo_capture), but the module is not loaded.",
                vec![evidence("Directory listing of /sys/bus/pci/devices shows no driver link.", &[])],
                &[],
                &[],
            ),
            proposed: vec![ProposedChange::new(
                "Load the demo_capture module now (as root; hypsicare-helper has no verb for this yet, so run it yourself if you decide to).",
                ["modprobe", "demo_capture"],
                true,
            )],
        },
        DeviceFinding {
            kind: DeviceIssueKind::NoDriver,
            subject: "usb:1-5.1".into(),
            finding: finding(
                "device.nodriver.usb:1-5.1",
                "No driver is bound to the fingerprint reader",
                Confidence::Uncertain,
                Severity::Notice,
                "No driver is bound. Which modules could drive it is unknown because the module alias list could not be consulted.",
                vec![evidence("The device has no driver link.", &[])],
                &["modules.alias was not readable, so candidate modules are unknown."],
                &[],
            ),
            proposed: Vec::new(),
        },
        DeviceFinding {
            kind: DeviceIssueKind::NoDriver,
            subject: "usb:2-1".into(),
            finding: finding(
                "device.nodriver.usb:2-1",
                "No driver is bound to an unlabelled USB gadget",
                Confidence::Suspected,
                Severity::Notice,
                "No module claims the device (dead:beef). This is common for vendor specific gadgets and may be harmless.",
                vec![evidence("No driver link and no matching alias.", &[])],
                &[],
                &[],
            ),
            proposed: Vec::new(),
        },
        DeviceFinding {
            kind: DeviceIssueKind::ModuleLoadFailed,
            subject: "demo_vboxlike".into(),
            finding: finding(
                "device.moduleload.demo_vboxlike",
                "Module demo_vboxlike failed to load",
                Confidence::Verified,
                Severity::Error,
                "The kernel rejected the module: its signature key is not trusted (Secure Boot). The module is out of tree.",
                vec![evidence("modprobe and the kernel log both report the rejection.", &[9, 10])],
                &["Whether the module was signed with an enrolled key."],
                &[],
            ),
            proposed: vec![ProposedChange::new(
                "Retry loading demo_vboxlike once its signing key is enrolled (as root; run it yourself if you decide to).",
                ["modprobe", "demo_vboxlike"],
                true,
            )],
        },
        DeviceFinding {
            kind: DeviceIssueKind::FirmwareLoadFailed,
            subject: "usb:1-4".into(),
            finding: finding(
                "device.firmware.btusb",
                "Intel Bluetooth firmware file intel/ibt-0040-0041.ddc is missing",
                Confidence::Verified,
                Severity::Warning,
                "The radio works with its default configuration; the optional .ddc tuning file was not found.",
                vec![evidence("The kernel log records error -2 for the file.", &[7])],
                &[],
                &[],
            ),
            proposed: Vec::new(),
        },
        DeviceFinding {
            kind: DeviceIssueKind::KernelTaint,
            subject: "kernel".into(),
            finding: finding(
                "device.taint",
                "The kernel is tainted (P, O)",
                Confidence::Verified,
                Severity::Notice,
                "A proprietary module (nvidia) is loaded and an out-of-tree module was inserted. This limits what kernel developers will debug.",
                vec![evidence("The taint value is 4097 (proprietary module, out-of-tree module).", &[5])],
                &[],
                &[],
            ),
            proposed: Vec::new(),
        },
    ];

    let analysis = DeviceAnalysis {
        findings,
        device_events,
        firmware: vec![
            FirmwareObservation {
                file: Some("rtw89/rtw8852b_fw-1.bin".into()),
                outcome: FirmwareOutcome::Failed { error: Some(-2) },
                device: Some("pci:0000:03:00.0".into()),
                module: Some("rtw89_8852be".into()),
                origin: o(2),
                wall_ms: now_ms - 5399 * 1000,
            },
            FirmwareObservation {
                file: Some("i915/tgl_dmc_ver2_12.bin".into()),
                outcome: FirmwareOutcome::Loaded { detail: Some("v2.12".into()) },
                device: Some("pci:0000:00:02.0".into()),
                module: Some("i915".into()),
                origin: o(8),
                wall_ms: now_ms - 4000 * 1000,
            },
        ],
        update_gaps: vec![(
            "nvidia".into(),
            Missing::unsupported("installed from a vendor installer, no package owns the file"),
        )],
        notes: Vec::new(),
    };

    let updates = vec![
        PackageUpdateInfo {
            module: "rtw89_8852be".into(),
            file: "/lib/modules/6.99.0-demo/kernel/drivers/rtw89_8852be.ko.zst".into(),
            manager: Some(PackageManager::Rpm),
            package: Reading::Value("linux-firmware".into()),
            installed: Reading::Value("20260820-1".into()),
            update: Reading::Value(UpdateStatus::Available { version: "20261101-1".into() }),
            is_kernel_package: false,
        },
        PackageUpdateInfo {
            module: "i915".into(),
            file: "/lib/modules/6.99.0-demo/kernel/drivers/i915.ko.zst".into(),
            manager: Some(PackageManager::Rpm),
            package: Reading::Value("kernel-modules-core".into()),
            installed: Reading::Value("6.99.0-1".into()),
            update: Reading::Value(UpdateStatus::UpToDate),
            is_kernel_package: true,
        },
    ];

    DevicesData { snapshot, analysis, updates, events, log_gap: None }
}
