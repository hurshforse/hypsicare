//! Synthetic board data for `--demo` and the tests. Everything here is invented; it is built so that every
//! data state and both outcomes (counters that moved, counters that did not) are on screen.

use super::provider::{BoardBundle, BoardProvider, bundle_from};
use hypsicare_core::{
    CancelToken, Confidence, Event, EventOrigin, EventSource, MetricId, Missing, Reading, Severity, Timestamp,
};
use hypsicare_health::board::{
    AerCounters, AerDevice, AerSnapshot, BoardSnapshot, EdacSnapshot, HwmonChip, HwmonSnapshot, MachineCheckInfo,
    MceCounts, MceTools, RailGuess, SensorChannel, SensorKind,
};
use std::sync::Arc;

/// The fixed "now" of a provider built without a clock (2026-12-20 03:00 UTC, the same instant the tests use).
const FIXED_NOW_MS: i64 = 1_797_735_600_000;

/// Which synthetic machine the provider describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DemoBoard {
    /// A desktop without ECC: sensors of several quality levels, AER counters that moved, no EDAC, no MCE counters.
    Desktop,
    /// A server with ECC memory: EDAC controllers with counters, machine-check counts and tools.
    Server,
}

/// The synthetic provider.
pub(crate) struct DemoBoardProvider {
    machine: DemoBoard,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl DemoBoardProvider {
    /// A provider for `machine` whose events are placed relative to a fixed instant.
    pub(crate) fn new(machine: DemoBoard) -> Self {
        Self { machine, now: Arc::new(|| FIXED_NOW_MS) }
    }

    /// A provider for `machine` whose events are placed relative to `now` (the demo clock of the application).
    pub(crate) fn with_clock(machine: DemoBoard, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self { machine, now }
    }
}

impl BoardProvider for DemoBoardProvider {
    fn synthetic(&self) -> bool {
        true
    }

    fn read(&self, _cancel: &CancelToken) -> Result<BoardBundle, Missing> {
        let now_ms = (self.now)();
        let ts = Timestamp::new(now_ms, 0);
        let (snapshot, events) = match self.machine {
            DemoBoard::Desktop => (desktop_snapshot(ts), desktop_events(now_ms)),
            DemoBoard::Server => (server_snapshot(ts), server_events(now_ms)),
        };
        Ok(bundle_from(snapshot, Reading::Value(events)))
    }
}

#[allow(clippy::too_many_arguments)]
fn channel(
    kind: SensorKind,
    index: u32,
    metric: &str,
    label: Option<&str>,
    display: &str,
    conf: Confidence,
    note: &str,
    value: Reading<f64>,
) -> SensorChannel {
    let prefix = match kind {
        SensorKind::Temperature => "temp",
        SensorKind::Fan => "fan",
        SensorKind::Voltage => "in",
        SensorKind::Power => "power",
        SensorKind::Current => "curr",
    };
    SensorChannel {
        kind,
        index,
        metric: MetricId::new(metric),
        label: label.map_or_else(
            || Reading::Unavailable(Missing::unsupported("the driver provides no label")),
            |l| Reading::Value(l.to_string()),
        ),
        display_name: display.to_string(),
        mapping_confidence: conf,
        mapping_note: note.to_string(),
        value,
        min: Reading::Unavailable(Missing::unsupported("no minimum limit")),
        max: Reading::Unavailable(Missing::unsupported("no maximum limit")),
        crit: Reading::Unavailable(Missing::unsupported("no critical limit")),
        alarm: Reading::Unavailable(Missing::unsupported("no alarm flag")),
        source: format!("/sys/class/hwmon/hwmonN/{prefix}{index}_input"),
        rail_guess: None,
    }
}

fn chip(id: &str, name: &str, bus: &str, driver: &str, device: &str, channels: Vec<SensorChannel>) -> HwmonChip {
    HwmonChip {
        id: id.to_string(),
        name: name.to_string(),
        hwmon_dir: "/sys/class/hwmon/hwmonN".to_string(),
        device_path: Reading::Value(format!("/sys/devices/{device}")),
        device_name: Some(device.to_string()),
        bus: bus.to_string(),
        driver: Reading::Value(driver.to_string()),
        channels,
    }
}

const DRIVER_LABEL: &str = "label comes from the driver, which defines its meaning";
const BOARD_LABEL: &str = "label comes from the driver or firmware; board vendors may wire channels differently";
const NO_LABEL: &str = "the driver provides no label; what this sensor measures is board-specific";

fn desktop_hwmon() -> HwmonSnapshot {
    let v = Confidence::Verified;
    let s = Confidence::Suspected;
    let u = Confidence::Uncertain;
    let t = SensorKind::Temperature;

    let mut tctl = channel(t, 1, "cpu.package.0.temp", Some("Tctl"), "Tctl", v, DRIVER_LABEL, Reading::Value(61.4));
    tctl.crit = Reading::Value(95.0);
    let tccd = channel(t, 3, "hwmon.k10temp.tccd1", Some("Tccd1"), "Tccd1", v, DRIVER_LABEL, Reading::Value(58.9));

    let mut systin =
        channel(t, 1, "hwmon.nct6798.systin", Some("SYSTIN"), "SYSTIN", s, BOARD_LABEL, Reading::Value(33.0));
    systin.max = Reading::Value(80.0);
    let cputin = channel(t, 2, "hwmon.nct6798.cputin", Some("CPUTIN"), "CPUTIN", s, BOARD_LABEL, Reading::Value(44.5));
    let faulty = channel(
        t,
        7,
        "hwmon.nct6798.temp7",
        None,
        "temp7",
        u,
        NO_LABEL,
        Reading::Unavailable(Missing::error("driver reports a sensor fault")),
    );
    let fan1 = channel(SensorKind::Fan, 1, "hwmon.nct6798.fan1", None, "fan1", u, NO_LABEL, Reading::Value(1180.0));
    let fan2 = channel(SensorKind::Fan, 2, "hwmon.nct6798.fan2", None, "fan2", u, NO_LABEL, Reading::Value(842.0));
    let fan5 = channel(
        SensorKind::Fan,
        5,
        "hwmon.nct6798.fan5",
        None,
        "fan5",
        u,
        NO_LABEL,
        Reading::Unavailable(Missing::asleep("the fan controller is in standby")),
    );
    let vin = |i: u32, name: &str, val: f64, guess: Option<f64>| {
        let mut c = channel(
            SensorKind::Voltage,
            i,
            &format!("hwmon.nct6798.in{i}"),
            None,
            name,
            u,
            NO_LABEL,
            Reading::Value(val),
        );
        c.rail_guess = guess.map(|g| RailGuess {
            nominal_volts: g,
            confidence: Confidence::Uncertain,
            note: format!("closest nominal rail: {g:.1} V (a guess, not a measurement of that rail)"),
        });
        c
    };
    let in0 = vin(0, "in0", 1.112, None);
    let in1 = vin(1, "in1", 1.008, None);
    let in3 = vin(3, "in3", 3.344, Some(3.3));
    let in4 = vin(4, "in4", 11.904, Some(12.0));

    let edge = channel(t, 1, "gpu.0.temp", Some("edge"), "edge", v, DRIVER_LABEL, Reading::Value(54.0));
    let mut junction =
        channel(t, 2, "hwmon.amdgpu.junction", Some("junction"), "junction", v, DRIVER_LABEL, Reading::Value(58.0));
    junction.crit = Reading::Value(110.0);
    let gfan = channel(SensorKind::Fan, 1, "hwmon.amdgpu.fan1", None, "fan1", u, NO_LABEL, Reading::Value(1210.0));
    let ppt = channel(SensorKind::Power, 1, "gpu.0.power", Some("PPT"), "PPT", v, DRIVER_LABEL, Reading::Value(142.0));

    let composite =
        channel(t, 1, "hwmon.nvme.composite", Some("Composite"), "Composite", v, DRIVER_LABEL, Reading::Value(41.9));
    let mut acpi = channel(t, 1, "hwmon.acpitz.temp1", None, "temp1", u, NO_LABEL, Reading::Value(27.8));
    acpi.alarm = Reading::Value(true);
    acpi.crit = Reading::Value(105.0);

    HwmonSnapshot {
        chips: vec![
            chip("acpitz", "acpitz", "acpi", "thermal", "LNXTHERM:00", vec![acpi]),
            chip("amdgpu", "amdgpu", "pci", "amdgpu", "0000:09:00.0", vec![edge, junction, gfan, ppt]),
            chip("k10temp", "k10temp", "pci", "k10temp", "0000:00:18.3", vec![tctl, tccd]),
            chip(
                "nct6798",
                "nct6798",
                "platform",
                "nct6775",
                "nct6775.656",
                vec![systin, cputin, faulty, fan1, fan2, fan5, in0, in1, in3, in4],
            ),
            chip("nvme", "nvme", "nvme", "nvme", "nvme0", vec![composite]),
        ],
    }
}

fn counters(entries: &[(&str, u64)]) -> Reading<AerCounters> {
    let total: u64 = entries.iter().map(|(_, c)| *c).sum();
    Reading::Value(AerCounters {
        entries: entries.iter().map(|(n, c)| ((*n).to_string(), *c)).collect(),
        total: Reading::Value(total),
    })
}

fn aer_device(address: &str, class: &str, driver: &str, ce: Reading<AerCounters>) -> AerDevice {
    AerDevice {
        address: address.to_string(),
        vendor_id: Reading::Value("0x1022".into()),
        device_id: Reading::Value("0x1633".into()),
        class_code: Reading::Value(0x0604),
        class_name: Some(class.to_string()),
        driver: Reading::Value(driver.to_string()),
        correctable: ce,
        nonfatal: counters(&[("Undefined", 0)]),
        fatal: counters(&[("Undefined", 0)]),
        rootport_totals: None,
        last_seen: None,
        last_correctable_seen: None,
        last_nonfatal_seen: None,
        last_fatal_seen: None,
    }
}

fn unreadable_aer(address: &str) -> AerDevice {
    let denied = || Reading::Unavailable(Missing::permission_denied("aer_dev_correctable is readable only by root"));
    let mut d = aer_device(address, "Non-Volatile memory controller", "nvme", denied());
    d.nonfatal = denied();
    d.fatal = denied();
    d
}

fn desktop_snapshot(ts: Timestamp) -> BoardSnapshot {
    let denied_all = Missing::unsupported("this kernel has no machine-check rows in /proc/interrupts (demo)");
    let unsupported = || Reading::<u64>::Unavailable(denied_all.clone());
    BoardSnapshot {
        taken_at: Some(ts),
        hwmon: Reading::Value(desktop_hwmon()),
        edac: Reading::Unavailable(Missing::not_present(
            "no EDAC memory controller is registered; without ECC memory errors cannot be observed this way, \
             and that says nothing about the memory",
        )),
        aer: Reading::Value(AerSnapshot {
            devices: vec![
                aer_device(
                    "0000:00:01.2",
                    "PCI bridge",
                    "pcieport",
                    counters(&[("RxErr", 2), ("BadTLP", 1), ("BadDLLP", 0)]),
                ),
                aer_device("0000:00:01.1", "PCI bridge", "pcieport", counters(&[("RxErr", 0), ("BadTLP", 0)])),
                unreadable_aer("0000:02:00.0"),
            ],
            devices_without_aer: 14,
        }),
        machine_check: MachineCheckInfo {
            sysfs_cpus: Reading::Unavailable(Missing::unsupported("/sys/devices/system/machinecheck is absent")),
            banks: Reading::Unavailable(Missing::unsupported("/sys/devices/system/machinecheck is absent")),
            check_interval_s: Reading::Unavailable(Missing::unsupported("/sys/devices/system/machinecheck is absent")),
            ignore_ce: Reading::Unavailable(Missing::unsupported("/sys/devices/system/machinecheck is absent")),
            dont_log_ce: Reading::Unavailable(Missing::unsupported("/sys/devices/system/machinecheck is absent")),
            cmci_disabled: Reading::Unavailable(Missing::unsupported("/sys/devices/system/machinecheck is absent")),
            counts: MceCounts {
                exceptions: unsupported(),
                exceptions_per_cpu: Reading::Unavailable(denied_all.clone()),
                polls: unsupported(),
                threshold_interrupts: unsupported(),
                deferred_interrupts: unsupported(),
                thermal_events: unsupported(),
            },
            tools: MceTools {
                rasdaemon_installed: false,
                rasdaemon_database: false,
                mcelog_installed: false,
                mcelog_log: false,
            },
            last_seen: None,
        },
    }
}

fn server_snapshot(ts: Timestamp) -> BoardSnapshot {
    use hypsicare_health::board::{EdacController, EdacDimm};
    let dimm = |i: u32, ce: u64| EdacDimm {
        name: format!("dimm{i}"),
        label: Reading::Value(format!("CPU_SrcID#0_Ha#0_Chan#{i}_DIMM#0")),
        location: Reading::Value(format!("channel {i} slot 0")),
        size_mb: Reading::Value(32_768),
        mem_type: Reading::Value("DDR4".into()),
        ce_count: Reading::Value(ce),
        ue_count: Reading::Value(0),
    };
    let ctrl = EdacController {
        name: "mc0".into(),
        index: 0,
        mc_name: Reading::Value("Skylake Socket#0".into()),
        size_mb: Reading::Value(131_072),
        seconds_since_reset: Reading::Value(86_400 * 9),
        ce_count: Reading::Value(7),
        ue_count: Reading::Value(0),
        ce_noinfo_count: Reading::Value(0),
        ue_noinfo_count: Reading::Value(0),
        dimms: vec![dimm(0, 0), dimm(1, 7), dimm(2, 0), dimm(3, 0)],
        csrows: Vec::new(),
        last_seen: None,
        last_ce_seen: None,
        last_ue_seen: None,
    };
    let mut snap = desktop_snapshot(ts);
    snap.edac = Reading::Value(EdacSnapshot { controllers: vec![ctrl] });
    snap.machine_check.sysfs_cpus = Reading::Value(32);
    snap.machine_check.banks = Reading::Value(22);
    snap.machine_check.check_interval_s = Reading::Value(300);
    snap.machine_check.counts = MceCounts {
        exceptions: Reading::Value(0),
        exceptions_per_cpu: Reading::Value((0..4).map(|c| (c, 0)).collect()),
        polls: Reading::Value(1_204),
        threshold_interrupts: Reading::Value(3),
        deferred_interrupts: Reading::Value(0),
        thermal_events: Reading::Value(0),
    };
    snap.machine_check.tools.rasdaemon_installed = true;
    snap
}

fn kernel_event(now_ms: i64, offset_s: i64, severity: Severity, message: &str, serial: u32) -> Event {
    let mut e = Event::new(
        Timestamp::new(now_ms + offset_s * 1000, 0),
        severity,
        EventSource::Kernel,
        message,
        EventOrigin::new("kmsg", format!("demo:{serial}")),
    );
    e.component = Some("kernel".to_string());
    e
}

fn desktop_events(now_ms: i64) -> Vec<Event> {
    vec![
        kernel_event(
            now_ms,
            -1500,
            Severity::Warning,
            "pcieport 0000:00:01.2: AER: Corrected error received: 0000:00:01.2",
            4701,
        ),
        kernel_event(
            now_ms,
            -1499,
            Severity::Warning,
            "pcieport 0000:00:01.2: PCIe Bus Error: severity=Corrected, type=Physical Layer, (Receiver ID)",
            4702,
        ),
        kernel_event(
            now_ms,
            -900,
            Severity::Warning,
            "pcieport 0000:00:01.2: AER: Corrected error received: 0000:00:01.2",
            4755,
        ),
        // a boot-time line that reports no error must never become "last seen" evidence
        kernel_event(now_ms, -7200, Severity::Notice, "pcieport 0000:00:01.2: AER: enabled with IRQ 26", 12),
    ]
}

fn server_events(now_ms: i64) -> Vec<Event> {
    vec![kernel_event(
        now_ms,
        -300,
        Severity::Warning,
        "EDAC MC0: 1 CE memory read error on CPU_SrcID#0_Ha#0_Chan#1_DIMM#0 (channel:1 slot:0 page:0x1a2b3 offset:0x0)",
        5120,
    )]
}
