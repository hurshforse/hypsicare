//! Adapter enumeration, headless device creation and fault indicators.
//!
//! Nothing here ever creates a surface or a window. The instance is Vulkan-only
//! (`Backends::VULKAN`), so a headless run can never be pulled onto the desktop session through
//! the GL/EGL backend.

use crate::error::GpuError;
use hypsicare_core::{Missing, Reading, Unavailable};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

/// Builds the Vulkan-only instance used by every headless helper.
#[must_use]
pub fn headless_instance() -> wgpu::Instance {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN;
    wgpu::Instance::new(desc)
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

/// Fault indicators raised by device callbacks: device loss, uncaptured errors, validation
/// errors, out-of-memory. Share one `Arc` between the device callbacks and the UI/recorder.
#[derive(Debug, Default)]
pub struct FaultIndicators {
    surface_retry: AtomicBool,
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
    /// The first (up to 16) messages, oldest first.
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

    /// Ask the worker sharing the window device to yield before its next submission.
    /// Surface reconfiguration races are transient and do not imply a hardware fault.
    pub fn request_surface_retry(&self) {
        self.surface_retry.store(true, Ordering::Release);
    }

    pub(crate) fn take_surface_retry(&self) -> bool {
        self.surface_retry.swap(false, Ordering::AcqRel)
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
/// `TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES` (needed to query MSAA sample counts).
///
/// # Errors
/// [`GpuError::NoAdapter`] when nothing matches, [`GpuError::DeviceRequest`] when the driver
/// refuses the device.
pub fn create_headless_device(select: &AdapterSelect) -> Result<GpuContext, GpuError> {
    let instance = headless_instance();
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    let adapter = pick_adapter(adapters, select)?;
    let info = GpuAdapterInfo::from_adapter(&adapter);
    let wanted = wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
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
