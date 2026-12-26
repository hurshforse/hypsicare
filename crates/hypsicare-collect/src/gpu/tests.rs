//! Unit tests of the GPU collector against fixture trees and a fake NVML.

use super::nvml::{Nvml, NvmlClock, NvmlMemory, NvmlPolicy, NvmlProcess, NvmlProcessKind, NvmlUtilization, throttle};
use super::*;
use crate::testutil::Fixture;
use std::collections::HashSet;

fn val(s: &[Sample], id: &str) -> Reading<f64> {
    s.iter().find(|x| x.metric.0 == id).unwrap_or_else(|| panic!("no sample {id}")).value.clone()
}

fn kind(r: &Reading<f64>) -> Option<Unavailable> {
    r.missing_reason().map(|m| m.kind)
}

#[test]
fn amd_desktop_metrics() {
    let f = Fixture::from_fixture("amd_desktop");
    let mut c = GpuCollector::new(&f.root());
    let g = c.gpus();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].vendor, GpuVendor::Amd);
    assert_eq!(g[0].pci_address.as_deref(), Some("0000:08:00.0"));
    assert_eq!(g[0].driver, Reading::Value("amdgpu".into()));
    assert_eq!(g[0].name, Reading::Value("AMD Radeon RX 6800".into()));
    assert_eq!(g[0].pci_id, Reading::Value("1002:73bf".into()));
    let s = c.sample();
    assert_eq!(val(&s, "gpu.0.util"), Reading::Value(37.0));
    assert_eq!(val(&s, "gpu.0.mem_util"), Reading::Value(12.0));
    assert_eq!(val(&s, "gpu.0.vram.used"), Reading::Value(2_147_483_648.0));
    assert_eq!(val(&s, "gpu.0.vram.total"), Reading::Value(17_163_091_968.0));
    assert_eq!(val(&s, "gpu.0.temp"), Reading::Value(55.0));
    assert_eq!(val(&s, "gpu.0.temp_junction"), Reading::Value(72.0));
    assert_eq!(val(&s, "gpu.0.temp_mem"), Reading::Value(60.0));
    assert_eq!(val(&s, "gpu.0.power"), Reading::Value(95.0));
    assert_eq!(val(&s, "gpu.0.power_limit"), Reading::Value(203.0));
    assert_eq!(val(&s, "gpu.0.fan_rpm"), Reading::Value(1180.0));
    assert_eq!(val(&s, "gpu.0.fan_pct"), Reading::Value(40.0));
    assert_eq!(val(&s, "gpu.0.clock.core"), Reading::Value(2.1e9));
    assert_eq!(val(&s, "gpu.0.clock.mem"), Reading::Value(1e9));
    assert_eq!(val(&s, "gpu.0.voltage"), Reading::Value(0.95));
    assert_eq!(kind(&val(&s, "gpu.0.throttle.reasons")), Some(Unavailable::Unsupported));
    let d = c.describe();
    let t = d.iter().find(|d| d.id.0 == "gpu.0.temp").expect("temp desc");
    assert_eq!(t.mapping_confidence, Confidence::Verified);
    assert!(t.source.contains("hwmon3/temp1_input"), "{}", t.source);
}

#[test]
fn amd_sensor_loss_and_gpu_removal() {
    let f = Fixture::from_fixture("amd_desktop");
    let mut c = GpuCollector::new(&f.root());
    assert!(val(&c.sample(), "gpu.0.temp").is_value());
    f.remove("/sys/class/hwmon/hwmon3/temp1_input");
    let s = c.sample();
    assert_eq!(kind(&val(&s, "gpu.0.temp")), Some(Unavailable::NotPresent));
    assert!(val(&s, "gpu.0.temp_junction").is_value());
    f.remove("/sys/class/drm/card0/device");
    let s = c.sample();
    assert_eq!(kind(&val(&s, "gpu.0.util")), Some(Unavailable::NotPresent));
    assert_eq!(kind(&val(&s, "gpu.0.power")), Some(Unavailable::NotPresent));
}

#[test]
fn amd_pre_existing_missing_file_is_unsupported_not_not_present() {
    let f = Fixture::from_fixture("amd_desktop");
    f.remove("/sys/class/drm/card0/device/mem_busy_percent");
    let mut c = GpuCollector::new(&f.root());
    assert_eq!(kind(&val(&c.sample(), "gpu.0.mem_util")), Some(Unavailable::Unsupported));
}

#[test]
fn amd_garbage_values_are_errors() {
    let f = Fixture::from_fixture("amd_desktop");
    f.put("/sys/class/drm/card0/device/gpu_busy_percent", "250\n");
    f.put("/sys/class/drm/card0/device/mem_info_vram_used", "lots\n");
    let mut c = GpuCollector::new(&f.root());
    let s = c.sample();
    assert_eq!(kind(&val(&s, "gpu.0.util")), Some(Unavailable::Error));
    assert_eq!(kind(&val(&s, "gpu.0.vram.used")), Some(Unavailable::Error));
}

#[test]
fn amd_driver_info() {
    let f = Fixture::from_fixture("amd_desktop");
    let c = GpuCollector::new(&f.root());
    let i = &c.driver_info()[0];
    assert_eq!(i.kernel_driver, Reading::Value("amdgpu".into()));
    let m = i.module.value().expect("module");
    assert_eq!(m.srcversion, Reading::Value("ABCDEF0123456789ABCDEF0".into()));
    assert_eq!(m.in_tree, Reading::Value(true));
    assert_eq!(m.taint_flags, Reading::Value(String::new()));
    assert!(m.version.is_unavailable());
    assert_eq!(i.vbios_version, Reading::Value("113-D4120100-O03".into()));
    assert_eq!(i.cmdline_params, Reading::Value(vec!["amdgpu.ppfeaturemask=0xfff7ffff".to_string()]));
    assert_eq!(i.module_params, Reading::Value(vec![("ppfeaturemask".to_string(), "0xfff7ffff".to_string())]));
    assert_eq!(i.kernel_taint, Reading::Value(0));
    assert!(i.firmware.is_unavailable(), "debugfs is not in the fixture");
    assert!(i.nvidia.is_none());
}

#[test]
fn runtime_suspended_gpu_is_not_polled() {
    let f = Fixture::from_fixture("amd_desktop");
    let mut c = GpuCollector::new(&f.root());
    f.put("/sys/class/drm/card0/device/power/runtime_status", "suspended\n");
    let s = c.sample();
    for x in s.iter().filter(|x| x.metric.0.starts_with("gpu.0.")) {
        let m = x.value.missing_reason().unwrap_or_else(|| panic!("{} was read while suspended", x.metric.0));
        assert_eq!(m.kind, Unavailable::Asleep, "{}", x.metric.0);
        assert!(m.detail.contains("runtime-suspended"));
    }
    f.put("/sys/class/drm/card0/device/power/runtime_status", "active\n");
    assert_eq!(val(&c.sample(), "gpu.0.util"), Reading::Value(37.0));
}

#[test]
fn amd_firmware_from_unprivileged_sysfs() {
    let f = Fixture::from_fixture("amd_desktop");
    let d = "/sys/class/drm/card0/device/fw_version";
    f.put(&format!("{d}/smc_fw_version"), "0x00544f00\n");
    f.put(&format!("{d}/me_fw_version"), "0x00000042\n");
    let c = GpuCollector::new(&f.root());
    let fw = c.driver_info()[0].firmware.value().cloned().expect("sysfs firmware list");
    assert_eq!(fw.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["ME", "SMC"]);
    assert_eq!(fw[1].version, "0x00544f00");
}

#[test]
fn intel_firmware_reports_why_it_is_missing() {
    let f = Fixture::from_fixture("intel_laptop");
    let c = GpuCollector::new(&f.root());
    let r = &c.driver_info()[0].firmware;
    assert!(r.is_unavailable());
    // not a made-up value, and the reason names debugfs
    assert!(r.missing_reason().expect("why").detail.contains("debugfs"));
}

#[test]
fn intel_laptop_metrics() {
    let f = Fixture::from_fixture("intel_laptop");
    let mut c = GpuCollector::new(&f.root());
    assert_eq!(c.gpus()[0].vendor, GpuVendor::Intel);
    let a = c.sample();
    assert_eq!(kind(&val(&a, "gpu.0.util")), Some(Unavailable::Unsupported));
    assert_eq!(kind(&val(&a, "gpu.0.rc6_residency")), Some(Unavailable::NotSampled));
    assert_eq!(kind(&val(&a, "gpu.0.power")), Some(Unavailable::NotSampled));
    assert_eq!(val(&a, "gpu.0.clock.core"), Reading::Value(350e6));
    assert_eq!(val(&a, "gpu.0.clock.core_max"), Reading::Value(1350e6));
    assert_eq!(val(&a, "gpu.0.throttle.active"), Reading::Value(0.0));
    assert_eq!(val(&a, "gpu.0.power_limit"), Reading::Value(28.0));
    assert_eq!(kind(&val(&a, "gpu.0.temp")), Some(Unavailable::Unsupported));
    // 20 ms later: 10 ms more RC6 residency (~50 % idle), 0.02 J consumed (~1 W)
    f.put("/sys/class/drm/card0/gt/gt0/rc6_residency_ms", "100010\n");
    f.put("/sys/class/hwmon/hwmon4/energy1_input", "900020000\n");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let b = c.sample();
    let rc6 = val(&b, "gpu.0.rc6_residency").into_value().expect("rc6");
    assert!(rc6 > 5.0 && rc6 <= 100.0, "{rc6}");
    let w = val(&b, "gpu.0.power").into_value().expect("power");
    assert!(w > 0.1 && w < 1.1, "{w}");
}

#[test]
fn nvidia_without_nvml_is_service_absent() {
    let f = Fixture::from_fixture("nvidia_no_nvml");
    let mut c = GpuCollector::new(&f.root());
    assert!(c.nvml_status().is_some());
    let g = c.gpus();
    assert_eq!((g[0].vendor, g[0].nvml_index), (GpuVendor::Nvidia, None));
    let s = c.sample();
    let gpu: Vec<_> = s.iter().filter(|x| x.metric.0.starts_with("gpu.0.")).collect();
    assert!(gpu.len() >= 10);
    assert!(
        gpu.iter().all(|x| x.value.missing_reason().map(|m| m.kind) == Some(Unavailable::ServiceAbsent)),
        "{gpu:?}"
    );
    // an explicit path that cannot be opened behaves the same, on any root
    let c2 = GpuCollector::with_nvml_paths(&f.root(), &["/nonexistent/libnvidia-ml.so.1"]);
    assert_eq!(c2.nvml_status().map(|m| m.kind), Some(Unavailable::ServiceAbsent));
    // driver info still works without NVML
    let i = &c.driver_info()[0];
    let n = i.nvidia.as_ref().expect("nvidia block");
    assert_eq!(n.flavour, Reading::Value(NvidiaModuleFlavour::Open));
    assert!(n.proc_version.value().expect("line").contains("615.78.08"));
    assert_eq!(n.module_version, Reading::Value("615.78.08".into()));
    assert_eq!(kind_of(&n.nvml_driver_version), Some(Unavailable::ServiceAbsent));
    let m = i.module.value().expect("module");
    assert_eq!(m.taint_flags, Reading::Value("OE".into()));
    assert_eq!(m.in_tree, Reading::Value(false));
    assert_eq!(i.kernel_taint_flags, Reading::Value("OE".into()));
    assert_eq!(
        i.cmdline_params,
        Reading::Value(vec!["nvidia-drm.modeset=1".to_string(), "rd.driver.blacklist=nouveau".to_string()])
    );
}

fn kind_of<T>(r: &Reading<T>) -> Option<Unavailable> {
    r.missing_reason().map(|m| m.kind)
}

#[test]
fn minimal_vm_has_no_gpu_sensors() {
    let f = Fixture::from_fixture("minimal_vm");
    let mut c = GpuCollector::new(&f.root());
    assert_eq!(c.gpus()[0].vendor, GpuVendor::Other(0x1234));
    let s = c.sample();
    assert!(!s.is_empty());
    assert!(s.iter().all(|x| x.value.is_unavailable()));
    // and an entirely empty tree has no GPUs at all
    let e = Fixture::empty();
    let mut c = GpuCollector::new(&e.root());
    assert!(c.gpus().is_empty() && c.describe().is_empty() && c.sample().is_empty());
}

#[test]
fn describe_ids_unique_and_well_formed() {
    for name in ["amd_desktop", "intel_laptop", "nvidia_no_nvml", "minimal_vm"] {
        let f = Fixture::from_fixture(name);
        let c = GpuCollector::new(&f.root());
        let d = c.describe();
        let set: HashSet<_> = d.iter().map(|d| &d.id).collect();
        assert_eq!(set.len(), d.len(), "{name}");
        assert!(d.iter().all(|d| d.id.is_well_formed()), "{name}");
    }
}

#[test]
fn dpm_parsing() {
    assert_eq!(parse_dpm_current_hz("0: 500Mhz\n1: 1200Mhz *\n"), Some(1.2e9));
    assert_eq!(parse_dpm_current_hz("0: 500Mhz\n1: 1200Mhz\n"), None);
    assert_eq!(parse_dpm_current_hz("x: abc *\n"), None);
    assert_eq!(parse_dpm_current_hz(""), None);
}

#[test]
fn amd_dpm_clock_fallback_without_hwmon_freq() {
    let f = Fixture::from_fixture("amd_desktop");
    f.remove("/sys/class/hwmon/hwmon3/freq1_input");
    f.remove("/sys/class/hwmon/hwmon3/freq2_input");
    let mut c = GpuCollector::new(&f.root());
    let s = c.sample();
    assert_eq!(val(&s, "gpu.0.clock.core"), Reading::Value(2.1e9));
    assert_eq!(val(&s, "gpu.0.clock.mem"), Reading::Value(1e9));
}

#[test]
fn reused_hwmon_number_does_not_become_the_gpu_temperature() {
    let f = Fixture::from_fixture("amd_desktop");
    let mut c = GpuCollector::new(&f.root());
    assert_eq!(val(&c.sample(), "gpu.0.temp"), Reading::Value(55.0));
    // amdgpu's hwmon3 goes away and the kernel hands the number to an nvme drive
    std::fs::remove_dir_all(f.root().path("/sys/class/hwmon/hwmon3")).expect("rm");
    f.put("/sys/class/hwmon/hwmon3/name", "nvme\n");
    f.put("/sys/class/hwmon/hwmon3/temp1_input", "30000\n");
    f.put("/sys/class/hwmon/hwmon3/temp1_label", "Composite\n");
    for _ in 0..40 {
        let s = c.sample();
        for id in ["gpu.0.temp", "gpu.0.power", "gpu.0.fan_rpm", "gpu.0.temp_junction"] {
            assert_eq!(kind(&val(&s, id)), Some(Unavailable::NotPresent), "{id}: {:?}", val(&s, id));
        }
        // sysfs (non-hwmon) metrics of the card are unaffected
        assert!(val(&s, "gpu.0.util").is_value());
    }
}

#[test]
fn hwmon_chip_moving_to_a_new_number_is_followed_by_identity() {
    let f = Fixture::from_fixture("amd_desktop");
    let mut c = GpuCollector::new(&f.root());
    assert!(val(&c.sample(), "gpu.0.temp").is_value());
    let hw3 = f.root().path("/sys/class/hwmon/hwmon3");
    std::fs::rename(&hw3, f.root().path("/sys/class/hwmon/hwmon7")).expect("mv");
    let mut back = false;
    for _ in 0..40 {
        if val(&c.sample(), "gpu.0.temp") == Reading::Value(55.0) {
            back = true;
            break;
        }
    }
    assert!(back, "temperature resumes from the chip's new directory");
    let d = c.describe();
    assert!(d.iter().find(|d| d.id.0 == "gpu.0.temp").expect("temp").source.contains("hwmon7"));
}

#[test]
fn gpu_appearing_after_construction_is_discovered() {
    let f = Fixture::from_fixture("amd_desktop");
    let link = f.root().path("/sys/class/drm/card0/device");
    let target = std::fs::read_link(&link).expect("link");
    std::fs::remove_file(&link).expect("rm");
    let mut c = GpuCollector::new(&f.root());
    assert!(c.gpus().is_empty());
    std::os::unix::fs::symlink(target, &link).expect("relink");
    let mut found = false;
    for _ in 0..(MAINTENANCE_EVERY + 1) {
        let s = c.sample();
        if s.iter().any(|x| x.metric.0 == "gpu.0.util") {
            found = true;
            assert_eq!(val(&s, "gpu.0.util"), Reading::Value(37.0));
            break;
        }
    }
    assert!(found, "late GPU is picked up by the periodic rediscovery");
    assert_eq!(c.gpus()[0].vendor, GpuVendor::Amd);
}

#[test]
fn nvidia_driver_loading_late_rebuilds_the_device_in_place() {
    // starts on nouveau-less hardware without the nvidia driver bound, then the driver binds
    let f = Fixture::from_fixture("nvidia_no_nvml");
    let drv = f.root().path("/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0/driver");
    let saved = std::fs::read_link(&drv).ok();
    std::fs::remove_file(&drv).expect("rm driver link");
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut c = GpuCollector::with_nvml(&f.root(), Box::new(FakeNvml { state }));
    let t = saved.expect("fixture has a driver link");
    assert_eq!(c.gpus()[0].nvml_index, None);
    assert_ne!(val(&c.sample(), "gpu.0.temp"), Reading::Value(67.0));
    std::os::unix::fs::symlink(t, &drv).expect("relink");
    for _ in 0..(MAINTENANCE_EVERY + 1) {
        c.sample();
    }
    assert_eq!(c.gpus()[0].nvml_index, Some(0), "bound to NVML once the nvidia driver is attached");
    assert_eq!(val(&c.sample(), "gpu.0.util"), Reading::Value(88.0));
}

#[test]
fn gpu_that_fell_off_the_bus_is_an_error_not_an_absent_device() {
    let f = Fixture::from_fixture("nvidia_no_nvml");
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut c = GpuCollector::with_nvml(&f.root(), Box::new(FakeNvml { state: Arc::clone(&state) }));
    assert!(val(&c.sample(), "gpu.0.util").is_value());
    state.lock().bus_lost = true;
    let s = c.sample();
    let r = val(&s, "gpu.0.util");
    assert_eq!(kind(&r), Some(Unavailable::Error));
    assert!(r.missing_reason().expect("why").detail.contains("fell off the bus"));
    assert!(c.nvml_lost, "the collector notes that NVML should be re-initialised");
}

// ---------------------------------------------------------------------------------------------------------------
// fake NVML
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    lost: bool,
    bus_lost: bool,
    /// How often each query was asked.
    asked: std::collections::BTreeMap<&'static str, u32>,
}

struct FakeNvml {
    state: Arc<Mutex<FakeState>>,
}

impl FakeNvml {
    fn asked(&self, what: &'static str) {
        *self.state.lock().asked.entry(what).or_default() += 1;
    }

    fn guard<T>(&self, v: T) -> Reading<T> {
        let st = self.state.lock();
        if st.bus_lost {
            Reading::Unavailable(Missing::with_detail(
                Unavailable::Error,
                format!("nvml x: {} (code 15)", nvml::GPU_LOST),
            ))
        } else if st.lost {
            Reading::Unavailable(Missing::not_present("nvml: GPU is lost"))
        } else {
            Reading::Value(v)
        }
    }
}

impl Nvml for FakeNvml {
    fn driver_version(&self) -> Reading<String> {
        Reading::Value("615.78.08".into())
    }
    fn nvml_version(&self) -> Reading<String> {
        Reading::Value("13.615.78".into())
    }
    fn device_count(&self) -> usize {
        1
    }
    fn pci_bus_id(&self, _: usize) -> Reading<String> {
        Reading::Value("0000:01:00.0".into())
    }
    fn name(&self, _: usize) -> Reading<String> {
        Reading::Value("NVIDIA GeForce RTX 4090".into())
    }
    fn utilization(&self, _: usize) -> Reading<NvmlUtilization> {
        self.asked("utilization");
        self.guard(NvmlUtilization { gpu: 88, memory: 40 })
    }
    fn memory(&self, _: usize) -> Reading<NvmlMemory> {
        self.asked("memory");
        self.guard(NvmlMemory { total: 24 << 30, used: 6 << 30 })
    }
    fn temperature_c(&self, _: usize) -> Reading<u32> {
        self.guard(67)
    }
    fn power_mw(&self, _: usize) -> Reading<u32> {
        self.guard(310_500)
    }
    fn power_limit_mw(&self, _: usize) -> Reading<u32> {
        self.guard(450_000)
    }
    fn fan_percent(&self, _: usize) -> Reading<u32> {
        Reading::Unavailable(Missing::unsupported("nvml fan speed: not supported"))
    }
    fn clock_mhz(&self, _: usize, c: NvmlClock) -> Reading<u32> {
        self.guard(match c {
            NvmlClock::Graphics | NvmlClock::Sm => 2520,
            NvmlClock::Memory => 10501,
        })
    }
    fn throttle_reasons(&self, _: usize) -> Reading<u64> {
        self.asked("throttle");
        self.guard(throttle::SW_POWER_CAP | throttle::IDLE)
    }
    fn violation_ns(&self, _: usize, p: NvmlPolicy) -> Reading<u64> {
        self.guard(match p {
            NvmlPolicy::Power => 5_000_000,
            NvmlPolicy::Thermal => 0,
        })
    }
    fn processes(&self, _: usize) -> Reading<Vec<NvmlProcess>> {
        self.asked("processes");
        self.guard(vec![
            NvmlProcess { pid: 4242, vram_bytes: Some(1 << 30), kind: NvmlProcessKind::Graphics },
            NvmlProcess { pid: 4242, vram_bytes: Some(2 << 30), kind: NvmlProcessKind::Compute },
            NvmlProcess { pid: 77, vram_bytes: None, kind: NvmlProcessKind::Compute },
        ])
    }
    fn vbios_version(&self, _: usize) -> Reading<String> {
        Reading::Value("95.02.18.80.5B".into())
    }
    fn gsp_firmware_version(&self, _: usize) -> Reading<String> {
        Reading::Value("615.78.08".into())
    }
}

#[test]
fn nvidia_with_fake_nvml() {
    let f = Fixture::from_fixture("nvidia_no_nvml");
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut c = GpuCollector::with_nvml(&f.root(), Box::new(FakeNvml { state: Arc::clone(&state) }));
    assert!(c.nvml_status().is_none());
    let g = &c.gpus()[0];
    assert_eq!(g.nvml_index, Some(0));
    assert_eq!(g.name, Reading::Value("NVIDIA GeForce RTX 4090".into()));
    let usage = c.usage_share();
    let s = c.sample();
    assert_eq!(val(&s, "gpu.0.util"), Reading::Value(88.0));
    assert_eq!(val(&s, "gpu.0.vram.used"), Reading::Value((6u64 << 30) as f64));
    assert_eq!(val(&s, "gpu.0.temp"), Reading::Value(67.0));
    assert_eq!(val(&s, "gpu.0.power"), Reading::Value(310.5));
    assert_eq!(val(&s, "gpu.0.power_limit"), Reading::Value(450.0));
    assert_eq!(val(&s, "gpu.0.clock.core"), Reading::Value(2520e6));
    assert_eq!(val(&s, "gpu.0.throttle.power"), Reading::Value(1.0));
    assert_eq!(val(&s, "gpu.0.throttle.thermal"), Reading::Value(0.0));
    assert_eq!(val(&s, "gpu.0.violation.power_ms"), Reading::Value(5.0));
    assert_eq!(kind(&val(&s, "gpu.0.fan_pct")), Some(Unavailable::Unsupported));
    // per-process usage: pid 4242 appears in both lists, the larger memory wins; pid 77 has no memory figure
    let u = usage.lock().clone();
    assert_eq!(u.len(), 2);
    let p = u.iter().find(|x| x.pid == 4242).expect("4242");
    assert_eq!(p.vram_bytes, Reading::Value(2 << 30));
    assert_eq!(p.source, "nvml");
    assert!(u.iter().find(|x| x.pid == 77).expect("77").vram_bytes.is_unavailable());
    // driver info with NVML
    let i = &c.driver_info()[0];
    let n = i.nvidia.as_ref().expect("nvidia");
    assert_eq!(n.nvml_driver_version, Reading::Value("615.78.08".into()));
    assert_eq!(i.vbios_version, Reading::Value("95.02.18.80.5B".into()));
    assert_eq!(i.firmware.value().map(|v| v[0].name.as_str()), Some("GSP"));
    // GPU falls off the bus
    state.lock().lost = true;
    let s = c.sample();
    assert_eq!(kind(&val(&s, "gpu.0.util")), Some(Unavailable::NotPresent));
    assert!(c.usage_share().lock().is_empty());
}

#[test]
fn nvml_only_device_is_kept_and_multi_gpu_indexes() {
    // NVML knows a GPU that sysfs does not list: it is appended, never dropped
    let e = Fixture::empty();
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut c = GpuCollector::with_nvml(&e.root(), Box::new(FakeNvml { state }));
    assert_eq!(c.gpus().len(), 1);
    assert_eq!(c.gpus()[0].card, "nvml0");
    assert_eq!(val(&c.sample(), "gpu.0.temp"), Reading::Value(67.0));
    // sysfs AMD + NVIDIA through NVML: PCI order decides indexes (01:00.0 before 08:00.0)
    let f = Fixture::from_fixture("amd_desktop");
    let state = Arc::new(Mutex::new(FakeState::default()));
    let d = "/sys/devices/pci0000:00/0000:00:01.1/0000:01:00.0";
    f.put(&format!("{d}/vendor"), "0x10de\n");
    f.put(&format!("{d}/device"), "0x2684\n");
    f.symlink(&format!("{d}/driver"), "../../../../bus/pci/drivers/nvidia");
    f.symlink("/sys/class/drm/card1/device", "../../../devices/pci0000:00/0000:00:01.1/0000:01:00.0");
    let mut c = GpuCollector::with_nvml(&f.root(), Box::new(FakeNvml { state }));
    let g = c.gpus();
    assert_eq!((g[0].vendor, g[0].index, g[0].nvml_index), (GpuVendor::Nvidia, 0, Some(0)));
    assert_eq!((g[1].vendor, g[1].index), (GpuVendor::Amd, 1));
    let s = c.sample();
    assert_eq!(val(&s, "gpu.0.util"), Reading::Value(88.0));
    assert_eq!(val(&s, "gpu.1.util"), Reading::Value(37.0));
}

#[test]
fn nvml_is_asked_once_per_sample_and_for_processes_only_when_somebody_wants_them() {
    let f = Fixture::from_fixture("nvidia_no_nvml");
    let state = Arc::new(Mutex::new(FakeState::default()));
    let mut c = GpuCollector::with_nvml(&f.root(), Box::new(FakeNvml { state: Arc::clone(&state) }));
    let asked = || std::mem::take(&mut state.lock().asked).into_iter().collect::<Vec<_>>();
    let s = c.sample();
    assert_eq!(asked(), [("memory", 1), ("throttle", 1), ("utilization", 1)]);
    // every metric made from a shared answer is there
    for id in ["util", "mem_util", "vram.used", "vram.total", "throttle.reasons", "throttle.hw_slowdown"] {
        assert!(val(&s, &format!("gpu.0.{id}")).is_value(), "{id}");
    }
    let usage = c.usage_share();
    let _ = c.sample();
    assert_eq!(asked(), [("memory", 1), ("processes", 1), ("throttle", 1), ("utilization", 1)]);
    assert_eq!(usage.lock().len(), 2);
    // nothing is remembered from one sample to the next
    state.lock().lost = true;
    let s = c.sample();
    assert_eq!(kind(&val(&s, "gpu.0.vram.total")), Some(Unavailable::NotPresent));
}
