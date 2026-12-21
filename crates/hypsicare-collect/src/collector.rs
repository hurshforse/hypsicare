//! The [`Collector`] trait every live metric source implements.

use hypsicare_core::{MetricDesc, Sample};

/// A live metric source.
///
/// Contract:
///
/// * [`describe`](Collector::describe) lists every metric the collector has produced or can produce for the
///   devices it knows about. The list may grow over time (a hot-plugged network interface, a new mount) but
///   an id is never removed: a device that vanishes keeps its ids and reports `Unavailable(NotPresent)`.
/// * [`sample`](Collector::sample) reads once and returns one [`Sample`] per described metric (plus samples
///   for any newly discovered ones). Rate metrics return `Unavailable(NotSampled)` on the first call and
///   after a counter reset.
/// * Neither method may wait on anything but local, kernel-answered reads: `/proc` and `/sys` files, `statvfs`
///   of local filesystems and (GPU collector) calls into the vendor's NVML library. Such a read can still stall
///   in a pathological system (a process stuck in the kernel, a GPU in reset, a wedged mount), which is why the
///   [`Sampler`](crate::Sampler) gives every collector its own thread and never makes shutdown wait for one.
pub trait Collector: Send {
    /// Short stable name of the collector (`"cpu"`, `"memory"`, ...), used for thread names and overhead
    /// accounting.
    fn name(&self) -> &'static str;

    /// Descriptors of all metrics currently known to this collector.
    fn describe(&self) -> Vec<MetricDesc>;

    /// Reads the sources once and returns the samples, all stamped with the time the read started.
    fn sample(&mut self) -> Vec<Sample>;
}
