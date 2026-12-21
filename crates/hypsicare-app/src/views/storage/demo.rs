//! Synthetic storage data for `--demo` and the tests. Everything here is invented. The machine is built so
//! that every data state and both outcomes (a drive that reports problems, one that reports none; a helper
//! that works, one that is refused) are on screen. The demo provider never reads a device and never runs a
//! command: the "helper" only records the argv it was given and moves a small in-memory state machine.

use super::provider::{DeviceDetail, Scan, StorageProvider, detail_from};
use hypsicare_core::{CancelToken, Confidence, Event, EventOrigin, EventSource, Missing, Reading, Severity, Timestamp};
use hypsicare_health::events::DeviceEventIdentity;
use hypsicare_health::smart::access::{ToolAttempt, smartctl_argv};
use hypsicare_health::smart::{
    AtaAttribute, DriveHealth, DriveProtocol, HealthReport, HealthSource, HelperInvocation, NvmeHwmonTemps, NvmeIdCtrl,
    NvmeSmartLog, SelfTestEntry, SelfTestInfo, SelfTestKind, SelfTestRequest, SelfTestResult, SelfTestState,
    SmartAssessment,
};
use hypsicare_health::storage::{
    BlockDevice, DeviceClass, Filesystem, FsSignature, FsUsage, LayerKind, MediaKind, MountPoint, OtherMount,
    Partition, StorageMap, VirtualKind,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// The fixed "now" of a provider built without a clock (2026-12-20 03:00 UTC, the instant the tests use).
const FIXED_NOW_MS: i64 = 1_797_735_600_000;

const GIB: u64 = 1 << 30;

/// Which synthetic machine the provider describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DemoMachine {
    /// Several drives, one in every state: readable, needs permission, reports problems, asleep, USB bridge
    /// without SMART, read failed, virtual.
    Workstation,
    /// The same drives, but neither `smartctl` nor `nvme` is installed.
    NoTools,
    /// A machine with no block devices at all.
    Empty,
    /// The scan itself fails.
    ScanFailed,
}

/// The argv log shared with the tests: every command the "helper" was asked to run.
pub(crate) type ArgvLog = Arc<std::sync::Mutex<Vec<Vec<String>>>>;

struct Run {
    kind: SelfTestKind,
    remaining: u8,
}

#[derive(Default)]
struct DemoState {
    runs: HashMap<String, Run>,
    extra_history: HashMap<String, Vec<SelfTestEntry>>,
}

/// The synthetic provider.
pub(crate) struct DemoStorageProvider {
    machine: DemoMachine,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    log: ArgvLog,
    refuse: bool,
    state: Mutex<DemoState>,
}

impl DemoStorageProvider {
    /// A provider for `machine` placed at a fixed instant.
    pub(crate) fn new(machine: DemoMachine) -> Self {
        Self::with_clock(machine, Arc::new(|| FIXED_NOW_MS))
    }

    /// A provider for `machine` placed at `now` (the demo clock of the application).
    pub(crate) fn with_clock(machine: DemoMachine, now: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self { machine, now, log: ArgvLog::default(), refuse: false, state: Mutex::new(DemoState::default()) }
    }

    /// Makes the helper refuse every request (the user dismissed the password prompt).
    pub(crate) fn refusing(mut self) -> Self {
        self.refuse = true;
        self
    }

    /// The log of the argv the helper was asked to run.
    pub(crate) fn log(&self) -> ArgvLog {
        Arc::clone(&self.log)
    }

    fn record(&self, argv: &[String]) -> Result<(), Missing> {
        self.log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(argv.to_vec());
        if self.refuse {
            Err(Missing::permission_denied("the authorization dialog was dismissed (demo); nothing was run"))
        } else {
            Ok(())
        }
    }

    fn health(&self, dev: &str, unlocked: bool) -> Option<(Reading<DriveHealth>, Option<HelperInvocation>)> {
        if self.machine == DemoMachine::NoTools {
            let what =
                if dev.starts_with("nvme") { "smartctl and nvme-cli (nvme) are not installed" } else { "smartctl" };
            return matches!(dev, "nvme0n1" | "sda" | "sdb" | "sdc" | "sdd" | "sde")
                .then(|| (Reading::Unavailable(Missing::service_absent(what)), None));
        }
        let mut h = match dev {
            "nvme0n1" => nvme_health(),
            "sda" if unlocked => sata_ssd_health(),
            "sda" => {
                return Some((
                    Reading::Unavailable(Missing::permission_denied("smartctl: /dev/sda: Permission denied")),
                    Some(HelperInvocation::smart_read("sda")),
                ));
            }
            "sdb" => hdd_health(),
            "sdc" => {
                return Some((
                    Reading::Unavailable(Missing::asleep(
                        "the drive is in standby; smartctl -n standby did not wake it",
                    )),
                    None,
                ));
            }
            "sdd" => {
                return Some((
                    Reading::Unavailable(Missing::unsupported(
                        "SMART commands are not passed through this USB bridge (try -d sat)",
                    )),
                    None,
                ));
            }
            "sde" => {
                return Some((
                    Reading::Unavailable(Missing::error("smartctl exited with status 2: the JSON could not be parsed")),
                    None,
                ));
            }
            _ => return None,
        };
        h.device = Some(dev.to_string());
        if unlocked {
            h.source = HealthSource::Helper;
        }
        Some((Reading::Value(h), None))
    }

    fn detail(&self, dev: &str, unlocked: bool) -> Result<DeviceDetail, Missing> {
        let (health, unlock) = self
            .health(dev, unlocked)
            .ok_or_else(|| Missing::not_present(format!("{dev}: no such block device (demo)")))?;
        let now = (self.now)();
        let nvme = dev.starts_with("nvme");
        let temperature_c = health.value().map_or_else(
            || Reading::Unavailable(health.missing_reason().cloned().unwrap_or_else(|| Missing::error("no reading"))),
            |h| h.temperature_c.clone(),
        );
        let hwmon = if nvme && health.is_value() {
            Reading::Value(NvmeHwmonTemps {
                hwmon_path: "/sys/class/hwmon/hwmon3".into(),
                composite_c: Reading::Value(41.0),
                max_c: Reading::Value(83.0),
                crit_c: Reading::Value(87.0),
                alarm: Reading::Value(false),
                sensors_c: vec![("Sensor 1".into(), Reading::Value(43.0))],
            })
        } else {
            Reading::Unavailable(Missing::not_present(if nvme { "NVMe hwmon not read" } else { "not an NVMe device" }))
        };
        let report = HealthReport {
            device: dev.to_string(),
            health,
            unlock,
            hwmon,
            temperature_c,
            attempts: vec![ToolAttempt { argv: smartctl_argv(dev), outcome: "demo".to_string() }],
        };
        let events = Reading::Value(demo_events(now));
        Ok(detail_from(dev, report, events, &Reading::Value(demo_identity(dev)), now))
    }
}

impl StorageProvider for DemoStorageProvider {
    fn synthetic(&self) -> bool {
        true
    }

    fn poll_secs(&self) -> f64 {
        0.5
    }

    fn scan(&self, _cancel: &CancelToken) -> Result<Scan, Missing> {
        let taken_ms = (self.now)();
        match self.machine {
            DemoMachine::ScanFailed => Err(Missing::error("/sys/block could not be read (demo failure)")),
            DemoMachine::Empty => Ok(Scan {
                map: StorageMap {
                    devices: Vec::new(),
                    filesystems: Vec::new(),
                    other_mounts: Vec::new(),
                    hidden_idle_virtual_devices: 0,
                    warnings: Vec::new(),
                },
                taken_ms,
            }),
            DemoMachine::Workstation | DemoMachine::NoTools => Ok(Scan { map: workstation_map(), taken_ms }),
        }
    }

    fn read_device(&self, device: &str, _cancel: &CancelToken) -> Result<DeviceDetail, Missing> {
        self.detail(device, false)
    }

    fn unlock(
        &self,
        device: &str,
        invocation: &HelperInvocation,
        _cancel: &CancelToken,
    ) -> Result<DeviceDetail, Missing> {
        self.record(&invocation.argv)?;
        self.detail(device, true)
    }

    fn start_selftest(
        &self,
        request: &SelfTestRequest,
        argv: &[String],
        _cancel: &CancelToken,
    ) -> Result<String, Missing> {
        self.record(argv)?;
        let dev = request.device().to_string();
        let mut st = self.state.lock();
        match request.kind() {
            SelfTestKind::Abort => {
                st.runs.remove(&dev);
                let entry = SelfTestEntry {
                    kind: SelfTestKind::Short,
                    kind_text: "Short offline".into(),
                    result: SelfTestResult::Aborted("Interrupted (host reset or abort)".into()),
                    lifetime_hours: Reading::Value(4211),
                    failing_lba: Reading::Unavailable(Missing::not_present("no failure")),
                };
                st.extra_history.entry(dev).or_default().insert(0, entry);
                Ok("The drive was told to abort the running self-test.".to_string())
            }
            kind => {
                st.runs.insert(dev, Run { kind, remaining: 100 });
                Ok("The drive accepted the self-test and runs it in the background.".to_string())
            }
        }
    }

    fn poll_selftest(&self, device: &str, _cancel: &CancelToken) -> Reading<SelfTestInfo> {
        let Some((Reading::Value(h), _)) = self.health(device, device == "sda") else {
            return Reading::Unavailable(Missing::permission_denied("smartctl: Permission denied"));
        };
        let mut info = h.self_tests;
        let mut st = self.state.lock();
        if let Some(run) = st.runs.get_mut(device) {
            run.remaining = run.remaining.saturating_sub(34);
            if run.remaining == 0 {
                let kind = run.kind;
                st.runs.remove(device);
                let entry = SelfTestEntry {
                    kind,
                    kind_text: if kind == SelfTestKind::Short { "Short offline" } else { "Extended offline" }.into(),
                    result: SelfTestResult::Passed,
                    lifetime_hours: Reading::Value(4212),
                    failing_lba: Reading::Unavailable(Missing::not_present("no failure")),
                };
                st.extra_history.entry(device.to_string()).or_default().insert(0, entry);
            } else {
                info.state = Reading::Value(SelfTestState::InProgress {
                    remaining_percent: run.remaining,
                    kind: Some(run.kind),
                });
            }
        }
        if let Some(extra) = st.extra_history.get(device)
            && let Reading::Value(old) = &info.history
        {
            let mut all = extra.clone();
            all.extend(old.iter().cloned());
            info.history = Reading::Value(all);
        }
        Reading::Value(info)
    }
}

fn demo_identity(dev: &str) -> DeviceEventIdentity {
    match dev {
        "sdb" => DeviceEventIdentity {
            kernel_name: "sdb".into(),
            partitions: vec!["sdb1".into()],
            scsi_address: Some("2:0:0:0".into()),
            ata_port: Some(3),
            ..DeviceEventIdentity::default()
        },
        "nvme0n1" => DeviceEventIdentity {
            kernel_name: "nvme0n1".into(),
            partitions: vec!["nvme0n1p1".into(), "nvme0n1p2".into()],
            nvme_controller: Some("nvme0".into()),
            nvme_controllers: vec!["nvme0".into()],
            holders: vec!["dm-0".into()],
            ..DeviceEventIdentity::default()
        },
        other => DeviceEventIdentity { kernel_name: other.to_string(), ..DeviceEventIdentity::default() },
    }
}

fn kernel_event(now_ms: i64, offset_s: i64, severity: Severity, message: &str, serial: u32) -> Event {
    let mut e = Event::new(
        Timestamp::new(now_ms + offset_s * 1000, 0),
        severity,
        EventSource::Kernel,
        message,
        EventOrigin::new("kmsg", format!("demo-storage:{serial}")),
    );
    e.component = Some("kernel".to_string());
    e
}

fn demo_events(now_ms: i64) -> Vec<Event> {
    vec![
        kernel_event(
            now_ms,
            -7200,
            Severity::Warning,
            "ata3.00: exception Emask 0x0 SAct 0x0 SErr 0x0 action 0x0",
            8101,
        ),
        kernel_event(now_ms, -7199, Severity::Error, "ata3.00: failed command: READ FPDMA QUEUED", 8102),
        kernel_event(
            now_ms,
            -7198,
            Severity::Error,
            "sd 2:0:0:0: [sdb] tag#12 FAILED Result: hostbyte=DID_OK driverbyte=DRIVER_OK",
            8103,
        ),
        kernel_event(
            now_ms,
            -7197,
            Severity::Error,
            "I/O error, dev sdb, sector 1953525168 op 0x0:(READ) flags 0x80700 phys_seg 1 prio class 2",
            8104,
        ),
        kernel_event(now_ms, -600, Severity::Warning, "nvme nvme0: I/O 412 QID 3 timeout, completion polled", 8105),
        kernel_event(
            now_ms,
            -300,
            Severity::Warning,
            "usb 1-4: reset high-speed USB device number 5 using xhci_hcd",
            8106,
        ),
    ]
}

fn missing<T>(why: &str) -> Reading<T> {
    Reading::Unavailable(Missing::unsupported(why))
}

fn attr(id: u8, name: &str, value: u64, worst: u64, thresh: u64, pre: bool, raw: u64) -> AtaAttribute {
    AtaAttribute {
        id,
        name: name.to_string(),
        value: Reading::Value(value),
        worst: Reading::Value(worst),
        threshold: Reading::Value(thresh),
        when_failed: None,
        prefailure: Reading::Value(pre),
        raw_value: Reading::Value(raw),
        raw_string: Reading::Value(raw.to_string()),
    }
}

fn entry(kind: SelfTestKind, text: &str, result: SelfTestResult, hours: u64, lba: Option<u64>) -> SelfTestEntry {
    SelfTestEntry {
        kind,
        kind_text: text.to_string(),
        result,
        lifetime_hours: Reading::Value(hours),
        failing_lba: lba.map_or_else(|| Reading::Unavailable(Missing::not_present("no failure")), Reading::Value),
    }
}

fn base_health(protocol: DriveProtocol) -> DriveHealth {
    let mut h =
        DriveHealth::unreported(HealthSource::Smartctl { version: Reading::Value("7.4".to_string()) }, protocol);
    h.assessment = Reading::Value(SmartAssessment::ReportsPassed);
    h
}

fn nvme_health() -> DriveHealth {
    let mut h = base_health(DriveProtocol::Nvme);
    h.identity.model = Reading::Value("Demo NVMe 1TB".into());
    h.identity.serial = Reading::Value("DEMO-NVME-0001".into());
    h.identity.firmware = Reading::Value("DM1.0".into());
    h.identity.capacity_bytes = Reading::Value(1_000_204_886_016);
    h.temperature_c = Reading::Value(41.0);
    h.temperature_limits.warning_c = Reading::Value(83.0);
    h.temperature_limits.critical_c = Reading::Value(87.0);
    h.power_on_hours = Reading::Value(4210);
    h.power_cycles = Reading::Value(612);
    h.unsafe_shutdowns = Reading::Value(38);
    h.wear.percentage_used = Reading::Value(3.0);
    h.wear.available_spare_pct = Reading::Value(100.0);
    h.wear.spare_threshold_pct = Reading::Value(10.0);
    h.wear.bytes_written = Reading::Value(31_400_000_000_000);
    h.wear.bytes_read = Reading::Value(52_100_000_000_000);
    h.media_errors = Reading::Value(0);
    h.error_log_count = Reading::Value(0);
    h.critical_warning = Reading::Value(0);
    h.self_tests = SelfTestInfo {
        state: Reading::Value(SelfTestState::Idle),
        short_minutes: Reading::Value(2),
        extended_minutes: Reading::Value(40),
        history: Reading::Value(vec![entry(SelfTestKind::Short, "Short offline", SelfTestResult::Passed, 3900, None)]),
    };
    let r = |v: u64| Reading::Value(v);
    h.nvme_log = Reading::Value(NvmeSmartLog {
        critical_warning: Reading::Value(0),
        temperature_c: Reading::Value(41.0),
        available_spare: Reading::Value(100.0),
        available_spare_threshold: Reading::Value(10.0),
        percentage_used: Reading::Value(3.0),
        endurance_group_critical_warning: missing("endurance group"),
        data_units_read: r(101_757_812),
        data_units_written: r(61_328_125),
        host_reads: r(1_204_552_117),
        host_writes: r(902_331_664),
        controller_busy_time_min: r(2_840),
        power_cycles: r(612),
        power_on_hours: r(4210),
        unsafe_shutdowns: r(38),
        media_errors: r(0),
        num_err_log_entries: r(0),
        warning_temp_time_min: r(0),
        critical_comp_time_min: r(0),
        temperature_sensors_c: vec![(1, Reading::Value(41.0)), (2, Reading::Value(43.0))],
        thm_temp1_trans_count: r(0),
        thm_temp2_trans_count: r(0),
        thm_temp1_total_time_s: r(0),
        thm_temp2_total_time_s: r(0),
    });
    h.nvme_id_ctrl = Reading::Value(NvmeIdCtrl {
        model: Reading::Value("Demo NVMe 1TB".into()),
        serial: Reading::Value("DEMO-NVME-0001".into()),
        firmware: Reading::Value("DM1.0".into()),
        warning_temp_c: Reading::Value(83.0),
        critical_temp_c: Reading::Value(87.0),
        total_capacity_bytes: Reading::Value(1_000_204_886_016),
        namespaces: Reading::Value(1),
        oacs: Reading::Value(23),
    });
    h
}

fn sata_ssd_health() -> DriveHealth {
    let mut h = base_health(DriveProtocol::Ata);
    h.identity.model = Reading::Value("Demo SATA SSD 500GB".into());
    h.identity.serial = Reading::Value("DEMO-SSD-0002".into());
    h.identity.firmware = Reading::Value("SB2.1".into());
    h.identity.capacity_bytes = Reading::Value(500_107_862_016);
    h.identity.rotation_rpm = Reading::Value(0);
    h.temperature_c = Reading::Value(33.0);
    h.power_on_hours = Reading::Value(11_870);
    h.power_cycles = Reading::Value(904);
    h.reallocated_sectors = Reading::Value(0);
    h.pending_sectors = Reading::Value(0);
    h.offline_uncorrectable = Reading::Value(0);
    h.crc_errors = Reading::Value(0);
    h.error_log_count = Reading::Value(0);
    h.wear.ata_life_remaining_pct = Reading::Value(92.0);
    h.wear.ata_wear_attribute = Reading::Value("Wear_Leveling_Count".into());
    h.wear.bytes_written = Reading::Value(18_900_000_000_000);
    h.self_tests = SelfTestInfo {
        state: Reading::Value(SelfTestState::Idle),
        short_minutes: Reading::Value(2),
        extended_minutes: Reading::Value(20),
        history: Reading::Value(Vec::new()),
    };
    h.ata_attributes = Reading::Value(vec![
        attr(5, "Reallocated_Sector_Ct", 100, 100, 10, true, 0),
        attr(9, "Power_On_Hours", 94, 94, 0, false, 11_870),
        attr(12, "Power_Cycle_Count", 99, 99, 0, false, 904),
        attr(177, "Wear_Leveling_Count", 92, 92, 0, false, 82),
        attr(194, "Temperature_Celsius", 67, 52, 0, false, 33),
        attr(199, "UDMA_CRC_Error_Count", 100, 100, 0, false, 0),
        attr(241, "Total_LBAs_Written", 99, 99, 0, false, 36_914_062_500),
    ]);
    h
}

fn hdd_health() -> DriveHealth {
    let mut h = base_health(DriveProtocol::Ata);
    h.identity.model = Reading::Value("Demo HDD 4TB".into());
    h.identity.family = Reading::Value("Demo Desktop HDD".into());
    h.identity.serial = Reading::Value("DEMO-HDD-0003".into());
    h.identity.firmware = Reading::Value("HD04".into());
    h.identity.capacity_bytes = Reading::Value(4_000_787_030_016);
    h.identity.rotation_rpm = Reading::Value(5400);
    h.temperature_c = Reading::Value(38.0);
    h.temperature_limits.operating_max_c = Reading::Value(60.0);
    h.power_on_hours = Reading::Value(31_200);
    h.power_cycles = Reading::Unavailable(Missing::not_sampled());
    h.reallocated_sectors = Reading::Value(8);
    h.pending_sectors = Reading::Value(2);
    h.offline_uncorrectable = Reading::Value(0);
    h.crc_errors = Reading::Value(14);
    h.error_log_count = Reading::Value(3);
    h.self_tests = SelfTestInfo {
        state: Reading::Value(SelfTestState::Idle),
        short_minutes: Reading::Value(2),
        extended_minutes: Reading::Value(480),
        history: Reading::Value(vec![
            entry(SelfTestKind::Short, "Short offline", SelfTestResult::Passed, 31_100, None),
            entry(
                SelfTestKind::Extended,
                "Extended offline",
                SelfTestResult::Failed("read failure".into()),
                30_890,
                Some(1_953_525_168),
            ),
            entry(
                SelfTestKind::Extended,
                "Extended offline",
                SelfTestResult::Aborted("Interrupted (host reset)".into()),
                30_000,
                None,
            ),
        ]),
    };
    let mut no_thresholds = attr(194, "Temperature_Celsius", 62, 45, 0, false, 38);
    no_thresholds.threshold = Reading::Unavailable(Missing::unsupported("the drive reports no threshold"));
    h.ata_attributes = Reading::Value(vec![
        attr(1, "Raw_Read_Error_Rate", 100, 100, 16, true, 0),
        attr(5, "Reallocated_Sector_Ct", 98, 98, 5, true, 8),
        attr(9, "Power_On_Hours", 63, 63, 0, false, 31_200),
        attr(10, "Spin_Retry_Count", 100, 100, 97, true, 0),
        attr(12, "Power_Cycle_Count", 99, 99, 20, false, 1180),
        attr(187, "Reported_Uncorrect", 97, 97, 0, false, 3),
        attr(188, "Command_Timeout", 100, 100, 0, false, 0),
        no_thresholds,
        attr(197, "Current_Pending_Sector", 99, 99, 0, false, 2),
        attr(198, "Offline_Uncorrectable", 100, 100, 0, false, 0),
        attr(199, "UDMA_CRC_Error_Count", 200, 200, 0, false, 14),
    ]);
    h
}

fn usage(total_gib: u64, used_percent: u64) -> Reading<FsUsage> {
    let total = total_gib * GIB;
    let used = total / 100 * used_percent;
    Reading::Value(FsUsage {
        total_bytes: total,
        free_bytes: total - used,
        available_bytes: total - used,
        inodes_total: 10_000_000,
        inodes_free: 7_400_000,
    })
}

fn mount(point: &str, usage: Reading<FsUsage>, read_only: bool) -> MountPoint {
    MountPoint {
        mount_point: point.to_string(),
        root: "/".to_string(),
        options: vec![if read_only { "ro" } else { "rw" }.to_string(), "relatime".to_string()],
        super_options: Vec::new(),
        read_only,
        usage,
    }
}

fn filesystem(id: &str, fs_type: &str, label: Option<&str>, devices: &[&str], mounts: Vec<MountPoint>) -> Filesystem {
    Filesystem {
        id: id.to_string(),
        fs_type: fs_type.to_string(),
        uuid: Reading::Value(format!("{id}-0000-demo")),
        label: label
            .map_or_else(|| Reading::Unavailable(Missing::not_present("no label")), |l| Reading::Value(l.into())),
        devices: devices.iter().map(|d| (*d).to_string()).collect(),
        members_complete: true,
        mounts,
    }
}

fn partition(name: &str, number: u64, start: u64, size: u64, fs: Option<&str>, fs_type: &str) -> Partition {
    Partition {
        name: name.to_string(),
        number: Reading::Value(number),
        dev: Reading::Value(format!("259:{number}")),
        start_sector: Reading::Value(start),
        size_bytes: Reading::Value(size),
        links: Vec::new(),
        signature: Reading::Value(FsSignature {
            fs_type: fs_type.to_string(),
            uuid: Reading::Unavailable(Missing::not_present("no uuid")),
            label: Reading::Unavailable(Missing::not_present("no label")),
        }),
        filesystem: fs.map(str::to_string),
        holders: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn disk(
    name: &str,
    class: DeviceClass,
    media: MediaKind,
    size: u64,
    vendor: &str,
    model: &str,
    serial: &str,
    parts: Vec<Partition>,
) -> BlockDevice {
    BlockDevice {
        name: name.to_string(),
        sysfs_path: Reading::Value(format!("/sys/block/{name}")),
        dev: Reading::Value("8:0".to_string()),
        class,
        class_confidence: Confidence::Verified,
        class_reasons: vec![format!("demo: {} ({})", class.label(), name)],
        virtual_kind: None,
        media: Reading::Value(media),
        size_bytes: Reading::Value(size),
        logical_block_size: Reading::Value(512),
        physical_block_size: Reading::Value(4096),
        removable: Reading::Value(class == DeviceClass::Usb),
        read_only: Reading::Value(false),
        vendor: Reading::Value(vendor.to_string()),
        model: Reading::Value(model.to_string()),
        serial: Reading::Value(serial.to_string()),
        firmware: Reading::Unavailable(Missing::not_present("not exposed by this driver")),
        wwid: Reading::Unavailable(Missing::not_present("no wwid")),
        usb_ids: None,
        links: Vec::new(),
        partitions: parts,
        signature: Reading::Unavailable(Missing::not_present("partitioned")),
        filesystem: None,
        holders: Vec::new(),
        slaves: Vec::new(),
        layer: None,
        dm_name: Reading::Unavailable(Missing::not_present("not a device-mapper device")),
        loop_backing_file: Reading::Unavailable(Missing::not_present("not a loop device")),
    }
}

fn workstation_map() -> StorageMap {
    let mut nvme = disk(
        "nvme0n1",
        DeviceClass::Nvme,
        MediaKind::SolidState,
        1_000_204_886_016,
        "",
        "Demo NVMe 1TB",
        "DEMO-NVME-0001",
        vec![
            partition("nvme0n1p1", 1, 2048, 512 << 20, Some("efi0"), "vfat"),
            partition("nvme0n1p2", 2, 1_050_624, 930 * GIB, None, "crypto_LUKS"),
        ],
    );
    nvme.partitions[1].holders = vec!["dm-0".to_string()];

    let mut luks = disk("dm-0", DeviceClass::Virtual, MediaKind::SolidState, 930 * GIB, "", "", "", Vec::new());
    luks.virtual_kind = Some(VirtualKind::DeviceMapper);
    luks.layer = Some(LayerKind::Luks { version: Some(2) });
    luks.dm_name = Reading::Value("cryptroot".to_string());
    luks.slaves = vec!["nvme0n1p2".to_string()];
    luks.filesystem = Some("btrfs0".to_string());
    luks.model = Reading::Unavailable(Missing::not_present("virtual device"));
    luks.serial = Reading::Unavailable(Missing::not_present("virtual device"));
    luks.class_reasons = vec!["dm-crypt layer".to_string()];

    let sda = disk(
        "sda",
        DeviceClass::SataSsd,
        MediaKind::SolidState,
        500_107_862_016,
        "ATA",
        "Demo SATA SSD 500GB",
        "DEMO-SSD-0002",
        vec![partition("sda1", 1, 2048, 465 * GIB, Some("ext4data"), "ext4")],
    );
    let sdb = disk(
        "sdb",
        DeviceClass::Hdd,
        MediaKind::Rotational,
        4_000_787_030_016,
        "ATA",
        "Demo HDD 4TB",
        "DEMO-HDD-0003",
        vec![partition("sdb1", 1, 2048, 3725 * GIB, Some("xfsmedia"), "xfs")],
    );
    let sdc = disk(
        "sdc",
        DeviceClass::Hdd,
        MediaKind::Rotational,
        8_001_563_222_016,
        "ATA",
        "Demo Archive HDD 8TB",
        "DEMO-HDD-0004",
        vec![partition("sdc1", 1, 2048, 7450 * GIB, Some("ext4arch"), "ext4")],
    );
    let mut sdd = disk(
        "sdd",
        DeviceClass::Usb,
        MediaKind::SolidState,
        64_023_257_088,
        "Demo",
        "USB Stick 64GB",
        "DEMO-USB-0005",
        vec![partition("sdd1", 1, 2048, 59 * GIB, Some("exfat0"), "exfat")],
    );
    sdd.usb_ids = Some("0781:5581".to_string());
    let sde = disk(
        "sde",
        DeviceClass::SataSsd,
        MediaKind::SolidState,
        250_059_350_016,
        "ATA",
        "Demo SATA SSD 250GB",
        "DEMO-SSD-0006",
        Vec::new(),
    );
    let mut zram = disk("zram0", DeviceClass::Virtual, MediaKind::SolidState, 16 * GIB, "", "", "", Vec::new());
    zram.virtual_kind = Some(VirtualKind::Zram);
    zram.model = Reading::Unavailable(Missing::not_present("virtual device"));
    zram.serial = Reading::Unavailable(Missing::not_present("virtual device"));
    zram.class_reasons = vec!["zram device".to_string()];

    let filesystems = vec![
        filesystem("efi0", "vfat", Some("EFI"), &["nvme0n1p1"], vec![mount("/boot/efi", usage(1, 6), false)]),
        filesystem(
            "btrfs0",
            "btrfs",
            Some("root"),
            &["dm-0"],
            vec![mount("/", usage(930, 71), false), mount("/home", usage(930, 71), false)],
        ),
        filesystem("ext4data", "ext4", Some("data"), &["sda1"], vec![mount("/data", usage(465, 88), false)]),
        filesystem("xfsmedia", "xfs", Some("media"), &["sdb1"], vec![mount("/srv/media", usage(3725, 63), false)]),
        filesystem(
            "ext4arch",
            "ext4",
            Some("archive"),
            &["sdc1"],
            vec![mount(
                "/mnt/archive",
                Reading::Unavailable(Missing::error("statvfs /mnt/archive: Input/output error")),
                false,
            )],
        ),
        filesystem("exfat0", "exfat", Some("USB"), &["sdd1"], vec![mount("/run/media/demo/USB", usage(59, 12), true)]),
    ];
    let other_mounts = vec![
        OtherMount {
            fs_type: "nfs4".into(),
            source: "nas.lan:/export/backup".into(),
            mount_point: "/mnt/nas".into(),
            is_memory_backed: false,
            usage: usage(8000, 41),
        },
        OtherMount {
            fs_type: "tmpfs".into(),
            source: "tmpfs".into(),
            mount_point: "/tmp".into(),
            is_memory_backed: true,
            usage: usage(16, 2),
        },
    ];
    let warnings =
        vec![Missing::permission_denied("udev database: not readable, filesystem labels come from /dev/disk links")];
    StorageMap {
        devices: vec![nvme, luks, sda, sdb, sdc, sdd, sde, zram],
        filesystems,
        other_mounts,
        hidden_idle_virtual_devices: 4,
        warnings,
    }
}
