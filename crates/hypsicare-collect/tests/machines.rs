//! Every collector against the fixture machines in `tests/fixtures/`: an AMD desktop, an Intel laptop, an NVIDIA
//! box without NVML, a minimal VM without any sensors; plus permission, sensor-loss and counter-reset scenarios.
//! Fixture trees are copied to temp dirs before use and never modified in place.

mod common;

use common::{Tree, kind, val};
use hypsicare_collect::sampler::{Sampler, SamplerConfig};
use hypsicare_collect::{
    Collector, CpuCollector, DiskCollector, GpuCollector, HwmonCollector, MemoryCollector, NetCollector,
    ProcessCollector,
};
use hypsicare_core::{CancelToken, Reading, Sample, SysRoot, Unavailable};
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

const MACHINES: [&str; 4] = ["amd_desktop", "intel_laptop", "nvidia_no_nvml", "minimal_vm"];

fn all_collectors(root: &SysRoot) -> Vec<Box<dyn Collector>> {
    vec![
        Box::new(CpuCollector::new(root)),
        Box::new(MemoryCollector::new(root)),
        Box::new(HwmonCollector::new(root)),
        Box::new(NetCollector::new(root)),
        Box::new(DiskCollector::new(root)),
        Box::new(GpuCollector::new(root)),
        Box::new(ProcessCollector::new(root)),
    ]
}

fn sample_twice(c: &mut dyn Collector) -> Vec<Sample> {
    let _ = c.sample();
    std::thread::sleep(Duration::from_millis(15));
    c.sample()
}

/// Running as root makes permission-denied scenarios meaningless.
fn can_read(p: &std::path::Path) -> bool {
    std::fs::File::open(p).is_ok()
}

#[test]
fn every_machine_has_unique_well_formed_ids_and_complete_samples() {
    for m in MACHINES {
        let t = Tree::fixture(m);
        let mut seen: HashSet<String> = HashSet::new();
        for mut c in all_collectors(&t.root()) {
            let descs = c.describe();
            for d in &descs {
                assert!(d.id.is_well_formed(), "{m}: {}", d.id);
                assert!(seen.insert(d.id.0.clone()), "{m}: duplicate id {}", d.id);
                assert!(!d.label.is_empty() && !d.source.is_empty(), "{m}: {}", d.id);
            }
            let ids: HashSet<&str> = descs.iter().map(|d| d.id.0.as_str()).collect();
            let s = sample_twice(c.as_mut());
            for x in &s {
                assert!(ids.contains(x.metric.0.as_str()), "{m}/{}: sample {} not described", c.name(), x.metric);
                if let Reading::Value(v) = &x.value {
                    assert!(v.is_finite(), "{m}: {} = {v}", x.metric);
                }
            }
            let sampled: HashSet<&str> = s.iter().map(|x| x.metric.0.as_str()).collect();
            for id in &ids {
                assert!(sampled.contains(id), "{m}/{}: described metric {id} has no sample", c.name());
            }
        }
    }
}

#[test]
fn amd_desktop() {
    let t = Tree::fixture("amd_desktop");
    let root = t.root();
    let mut cpu = CpuCollector::new(&root);
    let s = sample_twice(&mut cpu);
    // k10temp: Tdie is the verified package sensor, Tctl is kept separately, Tccd1 is a CCD
    assert_eq!(val(&s, "cpu.package.0.temp"), Reading::Value(50.0));
    assert_eq!(val(&s, "cpu.package.0.tctl"), Reading::Value(52.25));
    assert_eq!(val(&s, "cpu.ccd.1.temp"), Reading::Value(49.0));
    assert_eq!(val(&s, "cpu.core.3.freq"), Reading::Value(3_403_000_000.0));
    assert_eq!(val(&s, "cpu.core.0.freq_max"), Reading::Value(4_700_000_000.0));
    assert_eq!(kind(&s, "thermal.throttle.core.count"), Some(Unavailable::Unsupported));
    assert_eq!(val(&s, "cpu.rapl.package_0.power"), Reading::Value(0.0)); // counter readable and unchanged: a real 0 W
    let info = cpu.freq_info();
    assert_eq!(info.len(), 4);
    assert_eq!(info[0].governor, Reading::Value("powersave".into()));
    assert_eq!(info[0].driver, Reading::Value("amd-pstate-epp".into()));

    let mut mem = MemoryCollector::new(&root);
    let s = mem.sample();
    assert_eq!(val(&s, "mem.total"), Reading::Value(32_768_000.0 * 1024.0));
    assert_eq!(val(&s, "psi.io.full.avg10"), Reading::Value(0.5));
    assert_eq!(val(&s, "mem.zram.disksize"), Reading::Value(8_589_934_592.0));

    let mut hw = HwmonCollector::new(&root);
    let d = hw.describe();
    assert!(d.iter().any(|d| d.id.0 == "hwmon.k10temp.tdie"));
    assert!(d.iter().any(|d| d.id.0 == "hwmon.nvme.composite"));
    assert!(d.iter().any(|d| d.id.0 == "hwmon.amdgpu.vddgfx"));
    assert_eq!(val(&hw.sample(), "hwmon.amdgpu.junction"), Reading::Value(72.0));

    let mut net = NetCollector::new(&root);
    let s = net.sample();
    assert_eq!(val(&s, "net.enp5s0.speed"), Reading::Value(2.5e9));
    let info = net.interfaces();
    assert_eq!(info.iter().find(|i| i.name == "enp5s0").map(|i| i.duplex.clone()), Some(Reading::Value("full".into())));

    let mut disk = DiskCollector::new(&root);
    let names: Vec<_> = disk.devices().into_iter().map(|d| d.name).collect();
    assert_eq!(names, ["nvme0n1", "sda", "zram0"]);
    let s = disk.sample();
    assert!(val(&s, "fs.root.total").is_value());
    // the mount point directory exists in the (writable copy of the) fixture, so statvfs answers
    std::fs::create_dir_all(t.path("/boot/efi")).expect("mount point dir");
    let s = disk.sample();
    let efi = format!("fs.{}.total", hypsicare_core::MetricId::fs_segment("/boot/efi"));
    assert!(val(&s, &efi).is_value(), "{:?}", val(&s, &efi));
    // when the directory disappears the filesystem is reported as gone, not as an empty one
    std::fs::remove_dir_all(t.path("/boot/efi")).expect("rm mount point");
    let s = disk.sample();
    assert_eq!(kind(&s, &efi), Some(Unavailable::NotPresent));
    assert_eq!(val(&s, "disk.sda.inflight"), Reading::Value(0.0));
}

#[test]
fn intel_laptop() {
    let t = Tree::fixture("intel_laptop");
    let mut cpu = CpuCollector::new(&t.root());
    let s = sample_twice(&mut cpu);
    assert_eq!(val(&s, "cpu.package.0.temp"), Reading::Value(61.0));
    assert_eq!(val(&s, "cpu.phys_core.1.temp"), Reading::Value(60.0));
    // 4 logical CPUs = 2 physical cores, 3 events each => 6; the package counter is shared => 7
    assert_eq!(val(&s, "thermal.throttle.core.count"), Reading::Value(6.0));
    assert_eq!(val(&s, "thermal.throttle.package.0.count"), Reading::Value(7.0));
    assert!(s.iter().any(|x| x.metric.0 == "cpu.rapl.core_0.power"));
    let mut net = NetCollector::new(&t.root());
    assert!(net.interfaces().iter().any(|i| i.name == "wlp2s0" && i.wireless));
    let _ = net.sample();
}

#[test]
fn minimal_vm_has_no_sensors_and_says_so() {
    let t = Tree::fixture("minimal_vm");
    let root = t.root();
    assert!(HwmonCollector::new(&root).describe().is_empty());
    let mut cpu = CpuCollector::new(&root);
    let s = sample_twice(&mut cpu);
    assert!(!s.iter().any(|x| x.metric.0.contains("temp")));
    // the fixture's /proc/stat does not advance: no CPU time elapsed, so the percentage is undefined, not 0
    assert_eq!(kind(&s, "cpu.total.util"), Some(Unavailable::NotSampled));
    assert_eq!(kind(&s, "cpu.core.0.freq"), Some(Unavailable::Unsupported));
    let mut mem = MemoryCollector::new(&root);
    let s = mem.sample();
    assert_eq!(kind(&s, "mem.available"), Some(Unavailable::Unsupported));
    assert_eq!(kind(&s, "mem.used"), Some(Unavailable::Unsupported));
    assert_eq!(kind(&s, "psi.memory.some.avg10"), Some(Unavailable::Unsupported));
    assert_eq!(kind(&s, "mem.zram.mem_used"), Some(Unavailable::NotPresent));
    let mut gpu = GpuCollector::new(&root);
    assert!(gpu.sample().iter().all(|x| x.value.is_unavailable()));
}

#[test]
fn permission_denied_is_reported_as_such() {
    let t = Tree::fixture("amd_desktop");
    let files = [
        "/proc/meminfo",
        "/sys/class/powercap/intel-rapl:0/energy_uj",
        "/sys/class/hwmon/hwmon1/temp2_input",
        "/sys/class/drm/card0/device/gpu_busy_percent",
        "/sys/class/net/enp5s0/statistics/rx_bytes",
    ];
    for f in files {
        std::fs::set_permissions(t.path(f), std::fs::Permissions::from_mode(0o000)).expect("chmod");
    }
    if can_read(&t.path(files[0])) {
        eprintln!("running as root: permission assertions skipped");
        return;
    }
    let root = t.root();
    let s = MemoryCollector::new(&root).sample();
    assert_eq!(kind(&s, "mem.total"), Some(Unavailable::PermissionDenied));
    assert_eq!(kind(&s, "mem.used"), Some(Unavailable::PermissionDenied));
    let mut cpu = CpuCollector::new(&root);
    let s = sample_twice(&mut cpu);
    assert_eq!(kind(&s, "cpu.rapl.package_0.power"), Some(Unavailable::PermissionDenied));
    assert_eq!(kind(&s, "cpu.package.0.temp"), Some(Unavailable::PermissionDenied)); // Tdie file
    assert!(val(&s, "cpu.ccd.1.temp").is_value(), "neighbouring sensors keep working");
    let s = GpuCollector::new(&root).sample();
    assert_eq!(kind(&s, "gpu.0.util"), Some(Unavailable::PermissionDenied));
    assert!(val(&s, "gpu.0.temp").is_value());
    let mut net = NetCollector::new(&root);
    let s = sample_twice(&mut net);
    assert_eq!(kind(&s, "net.enp5s0.rx_bps"), Some(Unavailable::PermissionDenied));
    assert!(val(&s, "net.enp5s0.carrier").is_value());
}

#[test]
fn sensor_loss_mid_run() {
    let t = Tree::fixture("amd_desktop");
    let root = t.root();
    let mut cpu = CpuCollector::new(&root);
    let mut hw = HwmonCollector::new(&root);
    let mut gpu = GpuCollector::new(&root);
    assert!(val(&cpu.sample(), "cpu.ccd.1.temp").is_value());
    assert!(val(&hw.sample(), "hwmon.nvme.composite").is_value());
    assert!(val(&gpu.sample(), "gpu.0.fan_rpm").is_value());
    t.remove("/sys/class/hwmon/hwmon1/temp3_input");
    t.remove("/sys/class/hwmon/hwmon0/temp1_input");
    t.remove("/sys/class/hwmon/hwmon3/fan1_input");
    assert_eq!(kind(&cpu.sample(), "cpu.ccd.1.temp"), Some(Unavailable::NotPresent));
    assert_eq!(kind(&hw.sample(), "hwmon.nvme.composite"), Some(Unavailable::NotPresent));
    assert_eq!(kind(&gpu.sample(), "gpu.0.fan_rpm"), Some(Unavailable::NotPresent));
    // and they are still described, so the recorder keeps a column for them
    assert!(cpu.describe().iter().any(|d| d.id.0 == "cpu.ccd.1.temp"));
}

#[test]
fn counter_reset_in_every_rate_collector() {
    let t = Tree::fixture("amd_desktop");
    let root = t.root();
    let mut cpu = CpuCollector::new(&root);
    let mut disk = DiskCollector::new(&root);
    let mut net = NetCollector::new(&root);
    let _ = (cpu.sample(), disk.sample(), net.sample());
    std::thread::sleep(Duration::from_millis(15));
    t.put("/proc/stat", "cpu  1 0 1 1 0 0 0 0 0 0\ncpu0 1 0 1 1 0 0 0 0 0 0\nintr 1\nctxt 1\n");
    t.put("/proc/diskstats", "8 0 sda 1 0 1 1 1 0 1 1 0 1 1 0 0 0 0 0 0\n");
    t.put("/sys/class/net/enp5s0/statistics/rx_bytes", "5\n");
    let (c, d, n) = (cpu.sample(), disk.sample(), net.sample());
    assert_eq!(kind(&c, "cpu.total.util"), Some(Unavailable::NotSampled));
    assert_eq!(kind(&d, "disk.sda.read_iops"), Some(Unavailable::NotSampled));
    assert_eq!(kind(&d, "disk.nvme0n1.read_iops"), Some(Unavailable::NotPresent));
    assert_eq!(kind(&n, "net.enp5s0.rx_bps"), Some(Unavailable::NotSampled));
    // and the next interval is a normal value again
    std::thread::sleep(Duration::from_millis(15));
    t.put("/sys/class/net/enp5s0/statistics/rx_bytes", "100005\n");
    let n = net.sample();
    assert!(val(&n, "net.enp5s0.rx_bps").into_value().expect("rate") > 0.0);
}

#[test]
fn sampler_runs_every_collector_on_a_fixture() {
    let t = Tree::fixture("intel_laptop");
    let root = t.root();
    let mut s = Sampler::new(SamplerConfig { interval: Duration::from_millis(250), ..SamplerConfig::default() });
    for c in all_collectors(&root) {
        s = s.with_boxed(c);
    }
    let cancel = CancelToken::new();
    let h = s.start(&cancel).expect("start");
    let mut seen: HashSet<&'static str> = HashSet::new();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while seen.len() < 7 && std::time::Instant::now() < end {
        if let Ok(Some(b)) = h.live().recv_timeout(Duration::from_millis(100)) {
            assert!(!b.samples.is_empty());
            assert!(!b.new_metrics.is_empty());
            seen.insert(b.collector);
        }
    }
    assert_eq!(seen.len(), 7, "{seen:?}");
    let o = h.overhead();
    assert!(o.collectors.iter().all(|c| c.panics == 0 && c.cycles >= 1));
    let t0 = std::time::Instant::now();
    cancel.cancel();
    h.join();
    assert!(t0.elapsed() < Duration::from_secs(1));
}
