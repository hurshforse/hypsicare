//! Building the collector set, and the adapter that lets the network monitor run in the sampler.

use crate::config::CollectorKind;
use crate::live::Emitter;
use hypsicare_collect::{
    Collector, CpuCollector, DiskCollector, GpuCollector, HwmonCollector, MemoryCollector, NetCollector,
    ProcessCollector, ProcessOptions,
};
use hypsicare_core::{MetricDesc, Reading, Record, Sample, SysRoot};
use hypsicare_net::{MonitorConfig, NetMonitor};
use std::sync::Arc;

/// Builds the collector for `kind`, or `None` when it cannot work on this machine.
pub type CollectorFactory = Arc<dyn Fn(CollectorKind, &SysRoot) -> Option<Box<dyn Collector>> + Send + Sync>;

/// The factory used in production: the real collectors of `hypsicare-collect`.
#[must_use]
pub fn default_factory() -> CollectorFactory {
    Arc::new(|kind, root| -> Option<Box<dyn Collector>> {
        Some(match kind {
            CollectorKind::Cpu => Box::new(CpuCollector::new(root)),
            CollectorKind::Memory => Box::new(MemoryCollector::new(root)),
            CollectorKind::Hwmon => Box::new(HwmonCollector::new(root)),
            CollectorKind::Disk => Box::new(DiskCollector::new(root)),
            CollectorKind::Net => Box::new(NetCollector::new(root)),
            CollectorKind::Gpu => Box::new(GpuCollector::new(root)),
            CollectorKind::Process => Box::new(ProcessCollector::with_options(
                root,
                // Only the counts are recorded; reading every command line and cgroup would cost far more.
                ProcessOptions { read_cmdline: false, read_io: false, read_cgroup: false, ..ProcessOptions::default() },
            )),
        })
    })
}

/// Runs a [`NetMonitor`] as a collector; its events are forwarded to the writer.
pub(crate) struct NetMonitorCollector {
    monitor: NetMonitor,
    root: SysRoot,
    emitter: Emitter,
}

impl NetMonitorCollector {
    pub(crate) fn new(root: &SysRoot, probes: bool, emitter: Emitter) -> Self {
        let cfg = MonitorConfig { probe_gateway: probes, probe_dns: probes, ..MonitorConfig::default() };
        Self { monitor: NetMonitor::with_config(root, cfg), root: root.clone(), emitter }
    }

    fn interfaces(&self) -> Vec<String> {
        match self.root.list_dir("/sys/class/net") {
            Reading::Value(mut v) => {
                v.sort();
                v
            }
            Reading::Unavailable(_) => Vec::new(),
        }
    }
}

impl Collector for NetMonitorCollector {
    fn name(&self) -> &'static str {
        "netmonitor"
    }

    fn describe(&self) -> Vec<MetricDesc> {
        self.monitor.metric_descs(&self.interfaces())
    }

    fn sample(&mut self) -> Vec<Sample> {
        let samples = self.monitor.sample_with_cancel(self.emitter.cancel());
        for e in self.monitor.drain_events() {
            self.emitter.record(Record::Event(e));
        }
        samples
    }
}
