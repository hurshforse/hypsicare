//! Adapter enumeration, headless device creation and fault indicators.
//!
//! Nothing here ever creates a surface or a window. The instance is Vulkan-only
//! (`Backends::VULKAN`), so a headless run can never be pulled onto the desktop session through
//! the GL/EGL backend.

use crate::error::GpuError;
use hypsicare_core::{Missing, Reading, Unavailable};
use parking_lot::{Condvar, Mutex, MutexGuard};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// Everything wgpu tells us about one adapter (plus decoded vendor name).
///
/// The Vulkan API version is not exposed by wgpu's safe API, so it is a [`Reading`] that is
/// `Unsupported` unless the driver string carries one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuAdapterInfo {
    /// Adapter name as reported by the driver.
    pub name: String,
    /// PCI vendor id (Vulkan `vendorID`).
    pub vendor_id: u32,
    /// Decoded vendor name for the well-known PCI ids, `"unknown"` otherwise.
    pub vendor_name: String,
    /// PCI device id.
    pub device_id: u32,
    /// `DiscreteGpu`, `IntegratedGpu`, `VirtualGpu`, `Cpu` or `Other`.
    pub device_type: String,
    /// `Vulkan`, `Gl`, ...
    pub backend: String,
    /// Driver name (for example `NVIDIA`, `llvmpipe`, `radv`).
    pub driver: String,
    /// Driver info / version string (for example `615.78.08`).
    pub driver_info: String,
    /// PCI bus id (`0000:01:00.0`) when the driver exposes it, empty otherwise.
    pub pci_bus_id: String,
    /// Vulkan API version, when it can be determined.
    pub vulkan_api_version: Reading<String>,
    /// Smallest subgroup size.
    pub subgroup_min_size: u32,
    /// Largest subgroup size.
    pub subgroup_max_size: u32,
    /// Largest single buffer in bytes.
    pub max_buffer_size: u64,
    /// Largest storage-buffer binding in bytes.
    pub max_storage_buffer_binding_size: u64,
    /// Largest 2D texture dimension.
    pub max_texture_dimension_2d: u32,
    /// `true` for software rasterizers (lavapipe/llvmpipe, SwiftShader, WARP).
    pub is_software: bool,
}

impl GpuAdapterInfo {
    /// Builds the info record from a live adapter.
    #[must_use]
    pub fn from_adapter(adapter: &wgpu::Adapter) -> Self {
        let info = adapter.get_info();
        let limits = adapter.limits();
        Self::from_parts(&info, &limits)
    }

    fn from_parts(info: &wgpu::AdapterInfo, limits: &wgpu::Limits) -> Self {
        let device_type = match info.device_type {
            wgpu::DeviceType::Other => "Other",
            wgpu::DeviceType::IntegratedGpu => "IntegratedGpu",
            wgpu::DeviceType::DiscreteGpu => "DiscreteGpu",
            wgpu::DeviceType::VirtualGpu => "VirtualGpu",
            wgpu::DeviceType::Cpu => "Cpu",
        };
        Self {
            name: info.name.clone(),
            vendor_id: info.vendor,
            vendor_name: vendor_name(info.vendor).to_string(),
            device_id: info.device,
            device_type: device_type.to_string(),
            backend: format!("{:?}", info.backend),
            driver: info.driver.clone(),
            driver_info: info.driver_info.clone(),
            pci_bus_id: info.device_pci_bus_id.clone(),
            vulkan_api_version: Reading::Unavailable(Missing {
                kind: Unavailable::Unsupported,
                detail: "wgpu's safe API does not expose VkPhysicalDeviceProperties::apiVersion; \
                         read it from vulkaninfo or the inventory crate"
                    .to_string(),
            }),
            subgroup_min_size: info.subgroup_min_size,
            subgroup_max_size: info.subgroup_max_size,
            max_buffer_size: limits.max_buffer_size,
            max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
            max_texture_dimension_2d: limits.max_texture_dimension_2d,
            is_software: info.device_type == wgpu::DeviceType::Cpu,
        }
    }

    /// One-line human summary: `name (driver driver_info, backend)`.
    #[must_use]
    pub fn summary(&self) -> String {
        format!("{} ({} {}, {})", self.name, self.driver, self.driver_info, self.backend)
    }
}

fn vendor_name(id: u32) -> &'static str {
    match id {
        0x10DE => "NVIDIA",
        0x1002 | 0x1022 => "AMD",
        0x8086 => "Intel",
        0x13B5 => "ARM",
        0x5143 => "Qualcomm",
        0x106B => "Apple",
        0x1AE0 => "Google (SwiftShader)",
        0x10005 => "Mesa (software)",
        0x1414 => "Microsoft",
        _ => "unknown",
    }
}

/// The Vulkan-only instance used by every headless helper.
///
/// It is built once and kept for the process: the driver can crash the process when one thread loads it while
/// another unloads it, which creating and dropping instances on several threads does.
#[must_use]
pub fn headless_instance() -> wgpu::Instance {
    static INSTANCE: LazyLock<wgpu::Instance> = LazyLock::new(|| {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::VULKAN;
        wgpu::Instance::new(desc)
    });
    INSTANCE.clone()
}

/// Lists every Vulkan adapter on the machine with full info. Never opens a window or surface.
#[must_use]
pub fn enumerate_adapters() -> Vec<GpuAdapterInfo> {
    let instance = headless_instance();
    pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN))
        .iter()
        .map(GpuAdapterInfo::from_adapter)
        .collect()
}

/// Which adapter a headless device should use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterSelect {
    /// A CPU rasterizer (lavapipe/llvmpipe). The default for tests and examples.
    Software,
    /// The best real GPU: discrete first, then integrated, then virtual.
    Hardware,
    /// First adapter whose name contains this text (case-insensitive).
    ByName(String),
}

/// Holds back a renderer's submissions while the owner of a shared queue configures its surface.
///
/// wgpu configures a surface only if the queue is still empty after it has waited for it, so a thread that keeps
/// submitting makes that fail. Once [`SubmitGate::hold`] has returned, no submission through [`SubmitGate::pass`]
/// is under way, and none starts before [`SubmitGate::release`] or the hold's time limit. A caller that is told to
/// stop (see [`SubmitGate::pass_unless`]) is the exception: it goes on, and the configure it spoils is retried.
#[derive(Debug, Default)]
pub struct SubmitGate {
    held_until: Mutex<Option<Instant>>,
    /// Whether `held_until` is set, so that releasing an open gate takes no lock. Written under that lock.
    held: AtomicBool,
    released: Condvar,
    waits: AtomicU64,
    waited_ns: AtomicU64,
}

/// How often a held submitter looks whether it was told to stop.
const GATE_SLICE: Duration = Duration::from_millis(50);

impl SubmitGate {
    /// Holds submissions back for at most `limit` from now.
    pub fn hold(&self, limit: Duration) {
        let mut until = self.held_until.lock();
        *until = Some(Instant::now() + limit);
        self.held.store(true, Ordering::Release);
    }

    /// Lets submissions go on. Cheap when nothing holds them: the window calls this in every frame.
    pub fn release(&self) {
        if !self.held.load(Ordering::Acquire) {
            return;
        }
        let mut until = self.held_until.lock();
        *until = None;
        self.held.store(false, Ordering::Release);
        self.released.notify_all();
    }

    /// Runs `submit` as soon as nothing holds the gate. `submit` must not use the gate itself.
    pub fn pass<T>(&self, submit: impl FnOnce() -> T) -> T {
        self.pass_unless(|| false, submit)
    }

    /// [`SubmitGate::pass`] for a caller that can be told to stop: once `stop` answers `true`, `submit` runs
    /// although the gate is still held. `stop` is asked at least every 50 ms while it waits.
    pub fn pass_unless<T>(&self, stop: impl Fn() -> bool, submit: impl FnOnce() -> T) -> T {
        let mut until = self.held_until.lock();
        self.wait_locked(&mut until, stop);
        submit()
    }

    /// Waits while the gate is held, or until `stop` answers `true`, without submitting anything.
    pub fn wait_unless(&self, stop: impl Fn() -> bool) {
        let mut until = self.held_until.lock();
        self.wait_locked(&mut until, stop);
    }

    fn wait_locked(&self, until: &mut MutexGuard<'_, Option<Instant>>, stop: impl Fn() -> bool) {
        let start = Instant::now();
        let mut waited = false;
        while let Some(deadline) = **until {
            let now = Instant::now();
            if now >= deadline {
                **until = None;
                self.held.store(false, Ordering::Release);
                break;
            }
            if stop() {
                break;
            }
            waited = true;
            self.released.wait_until(until, deadline.min(now + GATE_SLICE));
        }
        if waited {
            self.waits.fetch_add(1, Ordering::Relaxed);
            self.waited_ns.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }

    /// How often a submission had to wait so far, and for how long in total.
    #[must_use]
    pub fn waited(&self) -> (u64, Duration) {
        (self.waits.load(Ordering::Relaxed), Duration::from_nanos(self.waited_ns.load(Ordering::Relaxed)))
    }
}

/// Fault indicators raised by device callbacks: device loss, uncaptured errors, validation
/// errors, out-of-memory. Share one `Arc` between the device callbacks and the UI/recorder.
#[derive(Debug, Default)]
pub struct FaultIndicators {
    gate: Arc<SubmitGate>,
    device_lost: AtomicBool,
    uncaptured: AtomicU64,
    validation: AtomicU64,
    out_of_memory: AtomicU64,
    messages: Mutex<Vec<String>>,
}

/// A plain-data copy of [`FaultIndicators`] for display and recording.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FaultSnapshot {
    /// The device was lost or destroyed.
    pub device_lost: bool,
    /// Errors that no error scope caught.
    pub uncaptured_errors: u64,
    /// Validation errors among them.
    pub validation_errors: u64,
    /// Out-of-memory errors among them.
    pub out_of_memory_errors: u64,
    /// The first (up to 16) messages since the start or the last [`FaultIndicators::start_run`], oldest first.
    pub messages: Vec<String>,
}

impl FaultSnapshot {
    /// `true` if any indicator is raised.
    #[must_use]
    pub fn any(&self) -> bool {
        self.device_lost || self.uncaptured_errors > 0
    }
}

const MAX_FAULT_MESSAGES: usize = 16;

impl FaultIndicators {
    /// A fresh, all-clear set of indicators.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Installs the uncaptured-error and device-lost callbacks on `device`.
    ///
    /// Only use this on a device you created yourself; a device owned by the GUI toolkit already
    /// has its own handlers. Callbacks fire from inside `Device::poll`.
    pub fn attach(self: &Arc<Self>, device: &wgpu::Device) {
        let me = Arc::clone(self);
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| me.record_error(&e)));
        let me = Arc::clone(self);
        device.set_device_lost_callback(move |reason, message| {
            me.record_device_lost(&format!("{reason:?}: {message}"));
        });
    }

    /// A fresh set whose renderers submit through `gate` (held by whoever configures the window's surface).
    #[must_use]
    pub fn sharing(gate: Arc<SubmitGate>) -> Arc<Self> {
        Arc::new(Self { gate, ..Self::default() })
    }

    /// What a renderer submits through.
    #[must_use]
    pub fn gate(&self) -> &SubmitGate {
        &self.gate
    }

    /// The counts before a run, for [`FaultIndicators::since`]. Drops the earlier messages, so that the run
    /// collects its own; a device loss and its message stay.
    pub fn start_run(&self) -> FaultSnapshot {
        self.messages.lock().retain(|m| m.starts_with("device lost"));
        self.snapshot()
    }

    /// [`FaultIndicators::snapshot`] with the error counts from `start` taken off. A lost device stays lost.
    #[must_use]
    pub fn since(&self, start: &FaultSnapshot) -> FaultSnapshot {
        let mut s = self.snapshot();
        s.uncaptured_errors = s.uncaptured_errors.saturating_sub(start.uncaptured_errors);
        s.validation_errors = s.validation_errors.saturating_sub(start.validation_errors);
        s.out_of_memory_errors = s.out_of_memory_errors.saturating_sub(start.out_of_memory_errors);
        s
    }

    /// Records a wgpu error (also usable for errors popped from an error scope).
    pub fn record_error(&self, e: &wgpu::Error) {
        self.uncaptured.fetch_add(1, Ordering::Relaxed);
        let kind = match e {
            wgpu::Error::OutOfMemory { .. } => {
                self.out_of_memory.fetch_add(1, Ordering::Relaxed);
                "out-of-memory"
            }
            wgpu::Error::Validation { .. } => {
                self.validation.fetch_add(1, Ordering::Relaxed);
                "validation"
            }
            wgpu::Error::Internal { .. } => "internal",
        };
        self.push_message(format!("{kind}: {e}"));
    }

    /// Records that the device was lost.
    pub fn record_device_lost(&self, message: &str) {
        self.device_lost.store(true, Ordering::SeqCst);
        self.push_message(format!("device lost: {message}"));
    }

    fn push_message(&self, m: String) {
        let mut g = self.messages.lock();
        if g.len() < MAX_FAULT_MESSAGES {
            g.push(m);
        }
    }

    /// `true` once the device is lost.
    #[must_use]
    pub fn is_device_lost(&self) -> bool {
        self.device_lost.load(Ordering::SeqCst)
    }

    /// Number of uncaptured errors so far.
    #[must_use]
    pub fn uncaptured_errors(&self) -> u64 {
        self.uncaptured.load(Ordering::Relaxed)
    }

    /// A consistent plain-data copy.
    #[must_use]
    pub fn snapshot(&self) -> FaultSnapshot {
        FaultSnapshot {
            device_lost: self.is_device_lost(),
            uncaptured_errors: self.uncaptured.load(Ordering::Relaxed),
            validation_errors: self.validation.load(Ordering::Relaxed),
            out_of_memory_errors: self.out_of_memory.load(Ordering::Relaxed),
            messages: self.messages.lock().clone(),
        }
    }
}

/// A headless wgpu context: instance, adapter, device and queue, plus fault indicators.
///
/// `Device` and `Queue` are cheap handles; clone them into whichever test/bench object needs them.
#[derive(Debug, Clone)]
pub struct GpuContext {
    /// The Vulkan instance.
    pub instance: wgpu::Instance,
    /// The selected adapter.
    pub adapter: wgpu::Adapter,
    /// The logical device.
    pub device: wgpu::Device,
    /// The queue.
    pub queue: wgpu::Queue,
    /// Adapter details for display and recording.
    pub info: GpuAdapterInfo,
    /// Fault indicators already attached to `device`.
    pub faults: Arc<FaultIndicators>,
}

/// Creates a device without any surface or window.
///
/// The device requests the adapter's own limits (so large buffers work) and, when available,
/// `TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES` (needed to query MSAA sample counts) and the timestamp and
/// pipeline-statistics query features (used only by the measurement tools).
///
/// # Errors
/// [`GpuError::NoAdapter`] when nothing matches, [`GpuError::DeviceRequest`] when the driver
/// refuses the device.
pub fn create_headless_device(select: &AdapterSelect) -> Result<GpuContext, GpuError> {
    let instance = headless_instance();
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    let adapter = pick_adapter(adapters, select)?;
    let info = GpuAdapterInfo::from_adapter(&adapter);
    // The query features serve the measurement tools (`moose::profile`); masked by what the adapter has.
    let wanted = wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES
        | wgpu::Features::TIMESTAMP_QUERY
        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS
        | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES
        | wgpu::Features::PIPELINE_STATISTICS_QUERY;
    let desc = wgpu::DeviceDescriptor {
        label: Some("hypsicare-gpu headless device"),
        required_features: adapter.features() & wanted,
        required_limits: adapter.limits(),
        ..Default::default()
    };
    let (device, queue) =
        pollster::block_on(adapter.request_device(&desc)).map_err(|e| GpuError::DeviceRequest(e.to_string()))?;
    let faults = FaultIndicators::new();
    faults.attach(&device);
    Ok(GpuContext { instance, adapter, device, queue, info, faults })
}

fn pick_adapter(mut adapters: Vec<wgpu::Adapter>, select: &AdapterSelect) -> Result<wgpu::Adapter, GpuError> {
    let rank = |t: wgpu::DeviceType| match t {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Other => 3,
        wgpu::DeviceType::Cpu => 4,
    };
    adapters.sort_by_key(|a| rank(a.get_info().device_type));
    let found = match select {
        AdapterSelect::Software => adapters.into_iter().find(|a| a.get_info().device_type == wgpu::DeviceType::Cpu),
        AdapterSelect::Hardware => adapters.into_iter().find(|a| a.get_info().device_type != wgpu::DeviceType::Cpu),
        AdapterSelect::ByName(n) => {
            let needle = n.to_lowercase();
            adapters.into_iter().find(|a| a.get_info().name.to_lowercase().contains(&needle))
        }
    };
    found.ok_or_else(|| GpuError::NoAdapter(format!("no Vulkan adapter matches {select:?}")))
}

/// Which MSAA sample counts a device can use for the formats Hypsi Bench renders to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderCaps {
    /// Sample counts supported for both `Rgba16Float` colour and `Depth32Float` depth.
    pub msaa: Vec<u32>,
    /// Largest 2D texture dimension.
    pub max_texture_dimension_2d: u32,
    /// Largest storage binding in bytes.
    pub max_storage_binding: u64,
    /// Largest buffer in bytes.
    pub max_buffer_size: u64,
}

impl RenderCaps {
    /// Capabilities from a device, with an optional adapter to query exact MSAA support.
    ///
    /// Without the adapter (or without `TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES` on the device) only
    /// the WebGPU-guaranteed counts 1 and 4 are claimed.
    #[must_use]
    pub fn query(device: &wgpu::Device, adapter: Option<&wgpu::Adapter>) -> Self {
        let limits = device.limits();
        let mut msaa = vec![1, 4];
        if let Some(adapter) = adapter
            && device.features().contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
        {
            let c = adapter.get_texture_format_features(wgpu::TextureFormat::Rgba16Float);
            let d = adapter.get_texture_format_features(wgpu::TextureFormat::Depth32Float);
            msaa = [1u32, 2, 4, 8]
                .into_iter()
                .filter(|&n| {
                    c.flags.sample_count_supported(n)
                        && d.flags.sample_count_supported(n)
                        && c.allowed_usages.contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
                })
                .collect();
            if !msaa.contains(&1) {
                msaa.insert(0, 1);
            }
        }
        Self {
            msaa,
            max_texture_dimension_2d: limits.max_texture_dimension_2d,
            max_storage_binding: limits.max_storage_buffer_binding_size,
            max_buffer_size: limits.max_buffer_size,
        }
    }

    /// The largest supported sample count not above `wanted`.
    #[must_use]
    pub fn clamp_msaa(&self, wanted: u32) -> u32 {
        self.msaa.iter().copied().filter(|&n| n <= wanted.max(1)).max().unwrap_or(1)
    }
}

/// What the engines need to run: device, queue, fault indicators, and optionally the adapter.
///
/// Build it from a [`GpuContext`] (tests, examples) or from the GUI toolkit's device and queue
/// ([`GpuHandle::from_device`]). Cloning is cheap.
#[derive(Debug, Clone)]
pub struct GpuHandle {
    /// The device.
    pub device: wgpu::Device,
    /// The queue.
    pub queue: wgpu::Queue,
    /// Fault indicators; callbacks are attached only when this crate created the device.
    pub faults: Arc<FaultIndicators>,
    /// The adapter, when known (enables exact MSAA queries and adapter info).
    pub adapter: Option<wgpu::Adapter>,
    /// Adapter description, when known.
    pub info: Option<GpuAdapterInfo>,
}

impl GpuHandle {
    /// Wraps a headless context created by [`create_headless_device`].
    #[must_use]
    pub fn from_context(ctx: &GpuContext) -> Self {
        Self {
            device: ctx.device.clone(),
            queue: ctx.queue.clone(),
            faults: Arc::clone(&ctx.faults),
            adapter: Some(ctx.adapter.clone()),
            info: Some(ctx.info.clone()),
        }
    }

    /// Wraps a device and queue owned by someone else (for example eframe's). `faults` should be the
    /// application's own indicator set; this crate additionally pops error scopes around its work.
    #[must_use]
    pub fn from_device(
        device: wgpu::Device,
        queue: wgpu::Queue,
        adapter: Option<wgpu::Adapter>,
        faults: Arc<FaultIndicators>,
    ) -> Self {
        let info = adapter.as_ref().map(GpuAdapterInfo::from_adapter);
        Self { device, queue, faults, adapter, info }
    }

    /// Adapter and driver description (name, vendor, driver, driver version, backend, limits).
    ///
    /// `Unavailable(NotSampled)` when the handle was built from a device without its adapter, in which
    /// case the application should query the adapter it created the device from.
    #[must_use]
    pub fn adapter_info(&self) -> Reading<GpuAdapterInfo> {
        match &self.info {
            Some(i) => Reading::Value(i.clone()),
            None => Reading::Unavailable(Missing {
                kind: Unavailable::NotSampled,
                detail: "this GpuHandle was created without its wgpu adapter".into(),
            }),
        }
    }

    /// Render capabilities (MSAA counts, limits) of this device.
    #[must_use]
    pub fn render_caps(&self) -> RenderCaps {
        RenderCaps::query(&self.device, self.adapter.as_ref())
    }
}

#[cfg(test)]
mod gate_tests {
    use super::SubmitGate;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn a_held_gate_lets_nothing_pass_until_it_is_released() {
        let gate = SubmitGate::default();
        gate.hold(Duration::from_secs(30));
        let passed = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| gate.pass(|| passed.store(true, Ordering::SeqCst)));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!passed.load(Ordering::SeqCst));
            gate.release();
        });
        assert!(passed.load(Ordering::SeqCst));
        assert_eq!(gate.waited().0, 1);
    }

    #[test]
    fn a_hold_nobody_releases_ends_at_its_time_limit() {
        let gate = SubmitGate::default();
        gate.hold(Duration::from_millis(30));
        let start = Instant::now();
        gate.pass(|| ());
        assert!(start.elapsed() >= Duration::from_millis(25));
        gate.pass(|| ());
        assert_eq!(gate.waited().0, 1, "the old hold is gone");
    }

    #[test]
    fn a_caller_told_to_stop_leaves_a_held_gate_that_nobody_releases() {
        let gate = SubmitGate::default();
        gate.hold(Duration::from_secs(30));
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(120));
                stop.store(true, Ordering::SeqCst);
            });
            gate.wait_unless(|| stop.load(Ordering::SeqCst));
            assert_eq!(gate.pass_unless(|| stop.load(Ordering::SeqCst), || 7), 7);
        });
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        assert_eq!(gate.waited().0, 1, "one wait, however many times it looked");
        // the hold itself stands: only the caller that stops goes past it
        let other = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| gate.pass(|| other.store(true, Ordering::SeqCst)));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!other.load(Ordering::SeqCst));
            gate.release();
        });
    }
}
