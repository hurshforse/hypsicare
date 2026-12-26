//! NVML, loaded with `dlopen` at run time.
//!
//! This is the **only** module of the crate that contains `unsafe` code. NVML is never linked: the library is
//! opened with [`libloading`] when a [`GpuCollector`](crate::GpuCollector) is created on a real root, and every
//! failure (library missing, no driver, no permission) becomes a [`Missing`] with the right
//! [`Unavailable`] kind, never a panic. Only `Get`/read entry points are resolved;
//! nothing here can change GPU state.
//!
//! The safe surface is the [`Nvml`] trait so tests (and other crates) can substitute a fake.
//!
//! Struct layouts and error codes were taken from the system `nvml.h` (NVML API 13); symbols that may be missing
//! on older or newer drivers are resolved optionally and then report `Unsupported`.
//!
//! Most queries take microseconds. The ones that ask the GPU's own processor (fan speed, violation times, process
//! lists) busy-wait for milliseconds, so where the driver offers the same number or list in a cheaper way that is
//! used, after checking that it really is the same.
#![allow(unsafe_code)]

use hypsicare_core::{Missing, Reading, Unavailable};
use libloading::Library;
use std::cell::Cell;
use std::ffi::{c_char, c_int, c_longlong, c_uint, c_ulonglong, c_void};

/// Library names tried, in order, by [`NvmlLib::load_default`].
pub const DEFAULT_LIBRARY_NAMES: [&str; 2] = ["libnvidia-ml.so.1", "libnvidia-ml.so"];

/// GPU and memory-controller utilisation in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmlUtilization {
    /// Percent of time a kernel was running.
    pub gpu: u32,
    /// Percent of time device memory was being read or written.
    pub memory: u32,
}

/// Device memory in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmlMemory {
    /// Installed memory.
    pub total: u64,
    /// Reserved plus allocated memory.
    pub used: u64,
}

/// Which clock domain to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmlClock {
    /// Graphics (core) clock.
    Graphics,
    /// Streaming multiprocessor clock.
    Sm,
    /// Memory clock.
    Memory,
}

/// A performance-policy violation counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmlPolicy {
    /// Held below application clocks by the power limit.
    Power,
    /// Held below application clocks by temperature.
    Thermal,
}

/// Kind of GPU context a process holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmlProcessKind {
    /// CUDA/compute context.
    Compute,
    /// Graphics context.
    Graphics,
    /// Any kind: the driver listed all processes together.
    Unspecified,
}

/// A process with a context on a GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmlProcess {
    /// Process id in the host PID namespace.
    pub pid: u32,
    /// Device memory in bytes, `None` when the driver reports "not available".
    pub vram_bytes: Option<u64>,
    /// Context type.
    pub kind: NvmlProcessKind,
}

/// Bit flags of `nvmlClocksEventReason*`.
pub mod throttle {
    /// GPU idle (clocks lowered on purpose).
    pub const IDLE: u64 = 0x1;
    /// Clocks pinned by an application setting.
    pub const APPLICATION_CLOCKS: u64 = 0x2;
    /// Software power cap.
    pub const SW_POWER_CAP: u64 = 0x4;
    /// Hardware slowdown (any reason, power or thermal).
    pub const HW_SLOWDOWN: u64 = 0x8;
    /// Sync boost.
    pub const SYNC_BOOST: u64 = 0x10;
    /// Software thermal slowdown.
    pub const SW_THERMAL: u64 = 0x20;
    /// Hardware thermal slowdown.
    pub const HW_THERMAL: u64 = 0x40;
    /// Hardware power brake.
    pub const HW_POWER_BRAKE: u64 = 0x80;
    /// Display clock limited.
    pub const DISPLAY_CLOCK: u64 = 0x100;
}

/// Read-only NVML queries, addressed by device index (the NVML enumeration order).
pub trait Nvml: Send {
    /// Installed driver version string.
    fn driver_version(&self) -> Reading<String>;
    /// NVML library version string.
    fn nvml_version(&self) -> Reading<String>;
    /// Number of devices NVML enumerated.
    fn device_count(&self) -> usize;
    /// PCI bus id as `domain:bus:device.function` (lower-case, 4-digit domain, like sysfs).
    fn pci_bus_id(&self, index: usize) -> Reading<String>;
    /// Marketing name.
    fn name(&self, index: usize) -> Reading<String>;
    /// Utilisation rates.
    fn utilization(&self, index: usize) -> Reading<NvmlUtilization>;
    /// Device memory.
    fn memory(&self, index: usize) -> Reading<NvmlMemory>;
    /// GPU die temperature in degrees Celsius.
    fn temperature_c(&self, index: usize) -> Reading<u32>;
    /// Board power draw in milliwatts.
    fn power_mw(&self, index: usize) -> Reading<u32>;
    /// Enforced power limit in milliwatts.
    fn power_limit_mw(&self, index: usize) -> Reading<u32>;
    /// Fan speed as a percentage of maximum.
    fn fan_percent(&self, index: usize) -> Reading<u32>;
    /// Current clock in MHz.
    fn clock_mhz(&self, index: usize, clock: NvmlClock) -> Reading<u32>;
    /// Active clock-event (throttle) reason bit mask, see [`throttle`].
    fn throttle_reasons(&self, index: usize) -> Reading<u64>;
    /// Cumulative time held back by a policy, in nanoseconds.
    fn violation_ns(&self, index: usize, policy: NvmlPolicy) -> Reading<u64>;
    /// Processes holding compute or graphics contexts.
    fn processes(&self, index: usize) -> Reading<Vec<NvmlProcess>>;
    /// VBIOS version.
    fn vbios_version(&self, index: usize) -> Reading<String>;
    /// GSP firmware version.
    fn gsp_firmware_version(&self, index: usize) -> Reading<String>;
}

type NvmlReturn = c_int;
type RawDevice = *mut c_void;

#[repr(C)]
struct RawUtilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
struct RawMemory {
    total: c_ulonglong,
    free: c_ulonglong,
    used: c_ulonglong,
}

/// `nvmlProcessInfo_t` (v2 layout, used by the `_v2` and `_v3` entry points).
#[repr(C)]
#[derive(Clone, Copy)]
struct RawProcessInfo {
    pid: c_uint,
    used_gpu_memory: c_ulonglong,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

#[repr(C)]
struct RawViolationTime {
    reference_time: c_ulonglong,
    violation_time: c_ulonglong,
}

#[repr(C)]
struct RawPciInfo {
    bus_id_legacy: [c_char; 16],
    domain: c_uint,
    bus: c_uint,
    device: c_uint,
    pci_device_id: c_uint,
    pci_sub_system_id: c_uint,
    bus_id: [c_char; 32],
}

/// `nvmlFieldValue_t`; the value is a union of 8 bytes, read here only as an `unsigned long long`.
#[repr(C)]
struct RawFieldValue {
    field_id: c_uint,
    scope_id: c_uint,
    timestamp: c_longlong,
    latency_usec: c_longlong,
    value_type: c_uint,
    nvml_return: NvmlReturn,
    value: c_ulonglong,
}

/// `nvmlProcessDetail_v1_t`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RawProcessDetail {
    pid: c_uint,
    used_gpu_memory: c_ulonglong,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
    protected_memory: c_ulonglong,
}

/// `nvmlProcessDetailList_v1_t`.
#[repr(C)]
struct RawProcessDetailList {
    version: c_uint,
    mode: c_uint,
    count: c_uint,
    entries: *mut RawProcessDetail,
}

/// `NVML_FI_DEV_PERF_POLICY_POWER`.
const FIELD_POWER_VIOLATION: c_uint = 74;
/// `NVML_VALUE_TYPE_UNSIGNED_LONG_LONG`.
const VALUE_TYPE_U64: c_uint = 3;
/// `NVML_PROCESS_MODE_ALL`.
const PROCESS_MODE_ALL: c_uint = 3;
/// `nvmlProcessDetailList_v1`: size of the structure and its version.
const PROCESS_DETAIL_LIST_V1: c_uint = std::mem::size_of::<RawProcessDetailList>() as c_uint | (1 << 24);

const NVML_VALUE_NOT_AVAILABLE: c_ulonglong = c_ulonglong::MAX;
/// Entries the first process query has room for. Too few would make every query run twice.
const TYPICAL_PROCESSES: usize = 128;
const MAX_PROCESSES: usize = 4096;

type FnInit = unsafe extern "C" fn() -> NvmlReturn;
type FnCount = unsafe extern "C" fn(*mut c_uint) -> NvmlReturn;
type FnHandle = unsafe extern "C" fn(c_uint, *mut RawDevice) -> NvmlReturn;
type FnStr = unsafe extern "C" fn(*mut c_char, c_uint) -> NvmlReturn;
type FnDevStr = unsafe extern "C" fn(RawDevice, *mut c_char, c_uint) -> NvmlReturn;
type FnDevU32 = unsafe extern "C" fn(RawDevice, *mut c_uint) -> NvmlReturn;
type FnDevU64 = unsafe extern "C" fn(RawDevice, *mut c_ulonglong) -> NvmlReturn;
type FnClock = unsafe extern "C" fn(RawDevice, c_uint, *mut c_uint) -> NvmlReturn;
type FnTemp = unsafe extern "C" fn(RawDevice, c_uint, *mut c_uint) -> NvmlReturn;
type FnUtil = unsafe extern "C" fn(RawDevice, *mut RawUtilization) -> NvmlReturn;
type FnMem = unsafe extern "C" fn(RawDevice, *mut RawMemory) -> NvmlReturn;
type FnViol = unsafe extern "C" fn(RawDevice, c_uint, *mut RawViolationTime) -> NvmlReturn;
type FnProcs = unsafe extern "C" fn(RawDevice, *mut c_uint, *mut RawProcessInfo) -> NvmlReturn;
type FnProcDetail = unsafe extern "C" fn(RawDevice, *mut RawProcessDetailList) -> NvmlReturn;
type FnFields = unsafe extern "C" fn(RawDevice, c_int, *mut RawFieldValue) -> NvmlReturn;
type FnPci = unsafe extern "C" fn(RawDevice, *mut RawPciInfo) -> NvmlReturn;

/// Resolved entry points. Required ones are plain function pointers, the rest are optional.
struct Fns {
    shutdown: FnInit,
    count: FnCount,
    handle: FnHandle,
    driver_version: Option<FnStr>,
    nvml_version: Option<FnStr>,
    name: Option<FnDevStr>,
    pci: Option<FnPci>,
    util: Option<FnUtil>,
    mem: Option<FnMem>,
    temp: Option<FnTemp>,
    power: Option<FnDevU32>,
    power_limit: Option<FnDevU32>,
    fan: Option<FnDevU32>,
    clock: Option<FnClock>,
    throttle: Option<FnDevU64>,
    violation: Option<FnViol>,
    fields: Option<FnFields>,
    all_procs: Option<FnProcDetail>,
    compute_procs: Option<FnProcs>,
    graphics_procs: Option<FnProcs>,
    vbios: Option<FnDevStr>,
    gsp: Option<FnDevStr>,
}

/// A loaded and initialised NVML.
pub struct NvmlLib {
    f: Fns,
    handles: Vec<usize>,
    /// Per device: whether field 74 was found to be the power violation time (`None`: not compared yet).
    power_field: Vec<Cell<Option<bool>>>,
    /// The driver can list all processes in one query.
    one_process_list: Cell<bool>,
    // Declared last: dropped after `Drop::drop` has called `nvmlShutdown`, so no function pointer outlives it.
    _lib: Library,
}

impl std::fmt::Debug for NvmlLib {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvmlLib").field("devices", &self.handles.len()).finish_non_exhaustive()
    }
}

/// Marker contained in the detail of every error caused by a GPU that fell off the bus (or needs a reset).
pub const GPU_LOST: &str = "GPU lost (fell off the bus or needs a reset)";

/// Maps an `nvmlReturn_t` error code to a [`Missing`].
fn map_error(code: NvmlReturn, what: &str) -> Missing {
    let (kind, text) = match code {
        3 | 24 | 26 => (Unavailable::Unsupported, "not supported by this GPU or driver"),
        4 => (Unavailable::PermissionDenied, "no permission"),
        6 | 28 => (Unavailable::NotPresent, "GPU not found"),
        // A GPU that fell off the bus is a hardware fault, not an absent device.
        15 | 16 => (Unavailable::Error, GPU_LOST),
        9 | 12 => (Unavailable::ServiceAbsent, "NVIDIA driver not loaded"),
        13 => (Unavailable::Unsupported, "function not in this NVML version"),
        _ => (Unavailable::Error, "NVML call failed"),
    };
    Missing::with_detail(kind, format!("nvml {what}: {text} (code {code})"))
}

fn check(code: NvmlReturn, what: &str) -> Result<(), Missing> {
    if code == 0 { Ok(()) } else { Err(map_error(code, what)) }
}

fn unsupported(what: &str) -> Missing {
    Missing::unsupported(format!("nvml {what}: symbol not exported by this libnvidia-ml"))
}

fn cstr_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Looks up an optional symbol.
///
/// # Safety
/// `T` must be the exact function-pointer type of the exported symbol `name` (NUL terminated).
unsafe fn sym<T: Copy>(lib: &Library, name: &[u8]) -> Option<T> {
    // SAFETY: the caller guarantees `T` matches the symbol's signature; the returned pointer is copied out and
    // is only used while `lib` is alive (it is stored next to the `Library` in `NvmlLib`).
    unsafe { lib.get::<T>(name).ok().map(|s| *s) }
}

impl NvmlLib {
    /// Tries [`DEFAULT_LIBRARY_NAMES`].
    ///
    /// # Errors
    /// `ServiceAbsent` when no library can be opened or the driver is not loaded.
    pub fn load_default() -> Result<Self, Missing> {
        Self::load(&DEFAULT_LIBRARY_NAMES)
    }

    /// Opens the first library of `names` that loads, resolves the entry points and runs `nvmlInit_v2`.
    ///
    /// # Errors
    /// `ServiceAbsent` if no name can be opened, a required symbol is missing or the driver is not loaded;
    /// `PermissionDenied` if NVML refuses initialisation for lack of permission.
    pub fn load(names: &[&str]) -> Result<Self, Missing> {
        let mut last = String::from("no library name given");
        for name in names {
            // SAFETY: opening a shared library runs its initialisers. We only open NVML (or whatever the caller
            // names) in order to call read-only queries, and the driver vendor's library is trusted to be
            // loadable in-process like any other dependency of a graphical application.
            match unsafe { Library::new(name) } {
                Ok(lib) => return Self::init(lib, name),
                Err(e) => last = format!("{name}: {e}"),
            }
        }
        Err(Missing::service_absent(format!("NVML library not loadable ({last})")))
    }

    fn init(lib: Library, name: &str) -> Result<Self, Missing> {
        // SAFETY (all `sym` calls below): each type alias above is the C signature of the named function in
        // `nvml.h`; required symbols that are absent abort loading, optional ones become `None`.
        // SAFETY: see the comment above; the four core symbols are looked up with their documented signatures.
        let (init, shutdown, count, handle) = unsafe {
            (
                sym::<FnInit>(&lib, b"nvmlInit_v2\0"),
                sym::<FnInit>(&lib, b"nvmlShutdown\0"),
                sym::<FnCount>(&lib, b"nvmlDeviceGetCount_v2\0"),
                sym::<FnHandle>(&lib, b"nvmlDeviceGetHandleByIndex_v2\0"),
            )
        };
        let (Some(init), Some(shutdown), Some(count), Some(handle)) = (init, shutdown, count, handle) else {
            return Err(Missing::service_absent(format!("{name} lacks the core NVML entry points")));
        };
        // SAFETY: as above; the optional symbols are looked up with their documented signatures.
        let f = unsafe {
            Fns {
                shutdown,
                count,
                handle,
                driver_version: sym(&lib, b"nvmlSystemGetDriverVersion\0"),
                nvml_version: sym(&lib, b"nvmlSystemGetNVMLVersion\0"),
                name: sym(&lib, b"nvmlDeviceGetName\0"),
                pci: sym(&lib, b"nvmlDeviceGetPciInfo_v3\0"),
                util: sym(&lib, b"nvmlDeviceGetUtilizationRates\0"),
                mem: sym(&lib, b"nvmlDeviceGetMemoryInfo\0"),
                temp: sym(&lib, b"nvmlDeviceGetTemperature\0"),
                power: sym(&lib, b"nvmlDeviceGetPowerUsage\0"),
                power_limit: sym(&lib, b"nvmlDeviceGetEnforcedPowerLimit\0"),
                fan: sym(&lib, b"nvmlDeviceGetFanSpeed\0"),
                clock: sym(&lib, b"nvmlDeviceGetClockInfo\0"),
                throttle: sym::<FnDevU64>(&lib, b"nvmlDeviceGetCurrentClocksEventReasons\0")
                    .or_else(|| sym::<FnDevU64>(&lib, b"nvmlDeviceGetCurrentClocksThrottleReasons\0")),
                violation: sym(&lib, b"nvmlDeviceGetViolationStatus\0"),
                fields: sym(&lib, b"nvmlDeviceGetFieldValues\0"),
                all_procs: sym(&lib, b"nvmlDeviceGetRunningProcessDetailList\0"),
                compute_procs: sym::<FnProcs>(&lib, b"nvmlDeviceGetComputeRunningProcesses_v3\0")
                    .or_else(|| sym::<FnProcs>(&lib, b"nvmlDeviceGetComputeRunningProcesses_v2\0")),
                graphics_procs: sym::<FnProcs>(&lib, b"nvmlDeviceGetGraphicsRunningProcesses_v3\0")
                    .or_else(|| sym::<FnProcs>(&lib, b"nvmlDeviceGetGraphicsRunningProcesses_v2\0")),
                vbios: sym(&lib, b"nvmlDeviceGetVbiosVersion\0"),
                gsp: sym(&lib, b"nvmlDeviceGetGspFirmwareVersion\0"),
            }
        };
        // SAFETY: `init` is `nvmlInit_v2`, which takes no arguments.
        check(unsafe { init() }, "init")?;
        let one_process_list = Cell::new(f.all_procs.is_some());
        let mut me = Self { f, handles: Vec::new(), power_field: Vec::new(), one_process_list, _lib: lib };
        let mut n: c_uint = 0;
        // SAFETY: `n` is a valid out-pointer for the duration of the call.
        check(unsafe { (me.f.count)(&mut n) }, "device count")?; // Drop shuts NVML down on error
        for i in 0..n {
            let mut h: RawDevice = std::ptr::null_mut();
            // SAFETY: `h` is a valid out-pointer; `i < n` as NVML just reported.
            if unsafe { (me.f.handle)(i, &mut h) } == 0 {
                me.handles.push(h as usize);
                me.power_field.push(Cell::new(None));
            }
        }
        Ok(me)
    }

    fn dev(&self, index: usize, what: &str) -> Result<RawDevice, Missing> {
        self.handles
            .get(index)
            .map(|&h| h as RawDevice)
            .ok_or_else(|| Missing::not_present(format!("nvml {what}: no device {index}")))
    }

    fn u32_call(&self, index: usize, f: Option<FnDevU32>, what: &str) -> Reading<u32> {
        let Some(f) = f else { return Reading::Unavailable(unsupported(what)) };
        let dev = match self.dev(index, what) {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut v: c_uint = 0;
        // SAFETY: `dev` is a handle NVML gave us, `v` a valid out-pointer.
        check(unsafe { f(dev, &mut v) }, what).map(|()| v).into()
    }

    fn str_call(&self, index: usize, f: Option<FnDevStr>, size: usize, what: &str) -> Reading<String> {
        let Some(f) = f else { return Reading::Unavailable(unsupported(what)) };
        let dev = match self.dev(index, what) {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut buf = vec![0 as c_char; size];
        // SAFETY: `buf` has `size` writable bytes and `size` is passed as the length.
        check(unsafe { f(dev, buf.as_mut_ptr(), size as c_uint) }, what).map(|()| cstr_to_string(&buf)).into()
    }

    fn sys_str(&self, f: Option<FnStr>, what: &str) -> Reading<String> {
        let Some(f) = f else { return Reading::Unavailable(unsupported(what)) };
        let mut buf = vec![0 as c_char; 96];
        // SAFETY: `buf` has 96 writable bytes; the length passed matches (NVML buffers are at most 80).
        check(unsafe { f(buf.as_mut_ptr(), 96) }, what).map(|()| cstr_to_string(&buf)).into()
    }

    fn procs(&self, index: usize, f: Option<FnProcs>, kind: NvmlProcessKind, what: &str) -> Reading<Vec<NvmlProcess>> {
        let Some(f) = f else { return Reading::Unavailable(unsupported(what)) };
        let dev = match self.dev(index, what) {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut cap = TYPICAL_PROCESSES;
        for _ in 0..4 {
            let mut buf =
                vec![RawProcessInfo { pid: 0, used_gpu_memory: 0, gpu_instance_id: 0, compute_instance_id: 0 }; cap];
            let mut n = cap as c_uint;
            // SAFETY: `buf` holds `cap` initialised entries and `n` tells NVML so; both outlive the call.
            let rc = unsafe { f(dev, &mut n, buf.as_mut_ptr()) };
            if rc == 7 {
                // INSUFFICIENT_SIZE: `n` now holds the needed count; add slack for processes that appear meanwhile.
                cap = (n as usize + 8).min(MAX_PROCESSES);
                continue;
            }
            return match check(rc, what) {
                Ok(()) => Reading::Value(
                    buf.iter()
                        .take((n as usize).min(cap))
                        .map(|p| NvmlProcess {
                            pid: p.pid,
                            vram_bytes: (p.used_gpu_memory != NVML_VALUE_NOT_AVAILABLE).then_some(p.used_gpu_memory),
                            kind,
                        })
                        .collect(),
                ),
                Err(m) => Reading::Unavailable(m),
            };
        }
        Reading::Unavailable(Missing::error(format!("nvml {what}: process list kept changing size")))
    }

    /// All processes in one query (half the time of the two lists). `None`: this driver has no such query.
    fn all_procs(&self, index: usize) -> Option<Reading<Vec<NvmlProcess>>> {
        const WHAT: &str = "process list";
        let f = self.f.all_procs.filter(|_| self.one_process_list.get())?;
        let dev = match self.dev(index, WHAT) {
            Ok(d) => d,
            Err(m) => return Some(Reading::Unavailable(m)),
        };
        let none = RawProcessDetail {
            pid: 0,
            used_gpu_memory: 0,
            gpu_instance_id: 0,
            compute_instance_id: 0,
            protected_memory: 0,
        };
        let mut cap = TYPICAL_PROCESSES;
        for _ in 0..4 {
            let mut buf = vec![none; cap];
            let mut list = RawProcessDetailList {
                version: PROCESS_DETAIL_LIST_V1,
                mode: PROCESS_MODE_ALL,
                count: cap as c_uint,
                entries: buf.as_mut_ptr(),
            };
            // SAFETY: `list` matches `nvmlProcessDetailList_v1_t` and says so in `version`; `entries` points to
            // `count` initialised entries; both outlive the call.
            let rc = unsafe { f(dev, &mut list) };
            let count = list.count as usize;
            match rc {
                0 => return Some(Reading::Value(processes_of(&buf[..count.min(cap)]))),
                // INSUFFICIENT_SIZE, see `procs`
                7 => cap = (count + 8).min(MAX_PROCESSES),
                // a lost GPU is a fault whichever way it is asked
                15 | 16 => return Some(Reading::Unavailable(map_error(rc, WHAT))),
                _ => {
                    self.one_process_list.set(false);
                    return None;
                }
            }
        }
        None
    }

    /// `nvmlDeviceGetFieldValues` for one field that holds an `unsigned long long`.
    fn field_u64(&self, dev: RawDevice, field_id: c_uint) -> Option<u64> {
        let f = self.f.fields?;
        let mut v = RawFieldValue {
            field_id,
            scope_id: 0,
            timestamp: 0,
            latency_usec: 0,
            value_type: 0,
            nvml_return: 0,
            value: 0,
        };
        // SAFETY: `v` matches `nvmlFieldValue_t` and is one valid entry, as the count says.
        let rc = unsafe { f(dev, 1, &mut v) };
        (rc == 0 && v.nvml_return == 0 && v.value_type == VALUE_TYPE_U64).then_some(v.value)
    }

    fn violation_call(&self, index: usize, policy: NvmlPolicy) -> Reading<u64> {
        let Some(f) = self.f.violation else { return Reading::Unavailable(unsupported("violation status")) };
        let dev = match self.dev(index, "violation status") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let p: c_uint = match policy {
            NvmlPolicy::Power => 0,
            NvmlPolicy::Thermal => 1,
        };
        let mut t = RawViolationTime { reference_time: 0, violation_time: 0 };
        // SAFETY: `p` is a valid `nvmlPerfPolicyType_t`; `t` matches `nvmlViolationTime_t`.
        check(unsafe { f(dev, p, &mut t) }, "violation status").map(|()| t.violation_time).into()
    }
}

/// The processes that use the GPU. One that holds no memory has no context on it: programs that only watch the GPU
/// (this one, for example) are listed like that.
fn processes_of(list: &[RawProcessDetail]) -> Vec<NvmlProcess> {
    list.iter()
        .filter(|p| p.used_gpu_memory != 0)
        .map(|p| NvmlProcess {
            pid: p.pid,
            vram_bytes: (p.used_gpu_memory != NVML_VALUE_NOT_AVAILABLE).then_some(p.used_gpu_memory),
            kind: NvmlProcessKind::Unspecified,
        })
        .collect()
}

/// The power violation time: `field` once it is known to be the counter that `call` reads, else what `call` says (a
/// zero proves nothing, so a GPU that was never held back keeps using the call).
fn power_violation(
    known: &Cell<Option<bool>>,
    field: Option<u64>,
    call: impl FnOnce() -> Reading<u64>,
) -> Reading<u64> {
    if let (Some(ns), Some(true)) = (field, known.get()) {
        return Reading::Value(ns);
    }
    let call = call();
    if let (Some(field), Reading::Value(call)) = (field, &call) {
        known.set(same_counter(field, *call));
    }
    call
}

/// Compares the power violation time read as a field with the one the older call gave right after it. `None` when it
/// is too short to tell a different unit from the time between the two reads.
fn same_counter(field_ns: u64, call_ns: u64) -> Option<bool> {
    const ENOUGH_NS: u64 = 10_000_000_000;
    const BETWEEN_READS_NS: u64 = 100_000_000;
    (call_ns >= ENOUGH_NS).then(|| call_ns.abs_diff(field_ns) <= BETWEEN_READS_NS)
}

impl Drop for NvmlLib {
    fn drop(&mut self) {
        // SAFETY: `shutdown` is `nvmlShutdown`, resolved from the library that `_lib` still keeps loaded
        // (fields are dropped after this function returns).
        let _ = unsafe { (self.f.shutdown)() };
    }
}

impl Nvml for NvmlLib {
    fn driver_version(&self) -> Reading<String> {
        self.sys_str(self.f.driver_version, "driver version")
    }

    fn nvml_version(&self) -> Reading<String> {
        self.sys_str(self.f.nvml_version, "library version")
    }

    fn device_count(&self) -> usize {
        self.handles.len()
    }

    fn pci_bus_id(&self, index: usize) -> Reading<String> {
        let Some(f) = self.f.pci else { return Reading::Unavailable(unsupported("pci info")) };
        let dev = match self.dev(index, "pci info") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut info = RawPciInfo {
            bus_id_legacy: [0; 16],
            domain: 0,
            bus: 0,
            device: 0,
            pci_device_id: 0,
            pci_sub_system_id: 0,
            bus_id: [0; 32],
        };
        // SAFETY: `info` matches `nvmlPciInfo_t` and is a valid out-pointer.
        let rc = unsafe { f(dev, &mut info) };
        check(rc, "pci info")
            .map(|()| {
                // NVML prints `00000000:01:00.0`; sysfs uses a 4-digit domain in lower case.
                let s = cstr_to_string(&info.bus_id).to_lowercase();
                match s.split_once(':') {
                    Some((dom, rest)) if dom.len() > 4 => format!("{}:{rest}", &dom[dom.len() - 4..]),
                    _ => s,
                }
            })
            .into()
    }

    fn name(&self, index: usize) -> Reading<String> {
        self.str_call(index, self.f.name, 96, "name")
    }

    fn utilization(&self, index: usize) -> Reading<NvmlUtilization> {
        let Some(f) = self.f.util else { return Reading::Unavailable(unsupported("utilization")) };
        let dev = match self.dev(index, "utilization") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut u = RawUtilization { gpu: 0, memory: 0 };
        // SAFETY: `u` matches `nvmlUtilization_t` and is a valid out-pointer.
        check(unsafe { f(dev, &mut u) }, "utilization")
            .map(|()| NvmlUtilization { gpu: u.gpu, memory: u.memory })
            .into()
    }

    fn memory(&self, index: usize) -> Reading<NvmlMemory> {
        let Some(f) = self.f.mem else { return Reading::Unavailable(unsupported("memory info")) };
        let dev = match self.dev(index, "memory info") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut m = RawMemory { total: 0, free: 0, used: 0 };
        // SAFETY: `m` matches `nvmlMemory_t` and is a valid out-pointer.
        check(unsafe { f(dev, &mut m) }, "memory info").map(|()| NvmlMemory { total: m.total, used: m.used }).into()
    }

    fn temperature_c(&self, index: usize) -> Reading<u32> {
        let Some(f) = self.f.temp else { return Reading::Unavailable(unsupported("temperature")) };
        let dev = match self.dev(index, "temperature") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut v: c_uint = 0;
        // SAFETY: sensor type 0 is NVML_TEMPERATURE_GPU; `v` is a valid out-pointer.
        check(unsafe { f(dev, 0, &mut v) }, "temperature").map(|()| v).into()
    }

    fn power_mw(&self, index: usize) -> Reading<u32> {
        self.u32_call(index, self.f.power, "power usage")
    }

    fn power_limit_mw(&self, index: usize) -> Reading<u32> {
        self.u32_call(index, self.f.power_limit, "power limit")
    }

    fn fan_percent(&self, index: usize) -> Reading<u32> {
        self.u32_call(index, self.f.fan, "fan speed")
    }

    fn clock_mhz(&self, index: usize, clock: NvmlClock) -> Reading<u32> {
        let Some(f) = self.f.clock else { return Reading::Unavailable(unsupported("clock info")) };
        let dev = match self.dev(index, "clock info") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let kind: c_uint = match clock {
            NvmlClock::Graphics => 0,
            NvmlClock::Sm => 1,
            NvmlClock::Memory => 2,
        };
        let mut v: c_uint = 0;
        // SAFETY: `kind` is a valid `nvmlClockType_t` value; `v` is a valid out-pointer.
        check(unsafe { f(dev, kind, &mut v) }, "clock info").map(|()| v).into()
    }

    fn throttle_reasons(&self, index: usize) -> Reading<u64> {
        let Some(f) = self.f.throttle else { return Reading::Unavailable(unsupported("clock event reasons")) };
        let dev = match self.dev(index, "clock event reasons") {
            Ok(d) => d,
            Err(m) => return Reading::Unavailable(m),
        };
        let mut v: c_ulonglong = 0;
        // SAFETY: `v` is a valid out-pointer for an `unsigned long long`.
        check(unsafe { f(dev, &mut v) }, "clock event reasons").map(|()| v).into()
    }

    fn violation_ns(&self, index: usize, policy: NvmlPolicy) -> Reading<u64> {
        // The driver keeps the power counter itself and answers in microseconds when it is read as a field; the call
        // for it takes milliseconds. (There is no such shortcut for the thermal one: its field asks the GPU too, and
        // the one `nvml.h` suggests instead counts something else.)
        let known = self.power_field.get(index).filter(|_| policy == NvmlPolicy::Power);
        let Some(known) = known.filter(|k| k.get() != Some(false)) else { return self.violation_call(index, policy) };
        let field = self.dev(index, "violation status").ok().and_then(|d| self.field_u64(d, FIELD_POWER_VIOLATION));
        power_violation(known, field, || self.violation_call(index, policy))
    }

    fn processes(&self, index: usize) -> Reading<Vec<NvmlProcess>> {
        if let Some(all) = self.all_procs(index) {
            return all;
        }
        let compute = self.procs(index, self.f.compute_procs, NvmlProcessKind::Compute, "compute processes");
        let graphics = self.procs(index, self.f.graphics_procs, NvmlProcessKind::Graphics, "graphics processes");
        match (compute, graphics) {
            (Reading::Value(mut a), Reading::Value(b)) => {
                a.extend(b);
                Reading::Value(a)
            }
            (Reading::Value(a), Reading::Unavailable(_)) => Reading::Value(a),
            (Reading::Unavailable(_), Reading::Value(b)) => Reading::Value(b),
            (Reading::Unavailable(m), Reading::Unavailable(_)) => Reading::Unavailable(m),
        }
    }

    fn vbios_version(&self, index: usize) -> Reading<String> {
        self.str_call(index, self.f.vbios, 32, "vbios version")
    }

    fn gsp_firmware_version(&self, index: usize) -> Reading<String> {
        self.str_call(index, self.f.gsp, 96, "gsp firmware version")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_library_is_service_absent() {
        let e =
            NvmlLib::load(&["/nonexistent/libnvidia-ml.so.1", "libdefinitely-not-nvml.so.9"]).expect_err("must fail");
        assert_eq!(e.kind, Unavailable::ServiceAbsent);
        assert!(e.detail.contains("not loadable"), "{e}");
    }

    #[test]
    fn library_without_nvml_symbols_is_service_absent() {
        // libc is always loadable but exports no NVML symbols.
        let e = NvmlLib::load(&["libc.so.6"]).expect_err("must fail");
        assert_eq!(e.kind, Unavailable::ServiceAbsent);
    }

    #[test]
    fn error_mapping() {
        assert_eq!(map_error(3, "x").kind, Unavailable::Unsupported);
        assert_eq!(map_error(4, "x").kind, Unavailable::PermissionDenied);
        assert_eq!(map_error(6, "x").kind, Unavailable::NotPresent);
        // a GPU that fell off the bus is a fault, not an absent device
        for code in [15, 16] {
            let m = map_error(code, "x");
            assert_eq!(m.kind, Unavailable::Error);
            assert!(m.detail.contains(GPU_LOST), "{}", m.detail);
        }
        assert_eq!(map_error(9, "x").kind, Unavailable::ServiceAbsent);
        assert_eq!(map_error(999, "x").kind, Unavailable::Error);
    }

    #[test]
    fn string_buffer_decoding() {
        let mut b = [0 as c_char; 8];
        for (i, c) in b"RTX\0junk".iter().enumerate() {
            b[i] = *c as c_char;
        }
        assert_eq!(cstr_to_string(&b), "RTX");
    }

    #[test]
    fn struct_layouts_match_nvml_h() {
        assert_eq!(std::mem::size_of::<RawProcessInfo>(), 24);
        assert_eq!(std::mem::size_of::<RawMemory>(), 24);
        assert_eq!(std::mem::size_of::<RawUtilization>(), 8);
        assert_eq!(std::mem::size_of::<RawViolationTime>(), 16);
        assert_eq!(std::mem::size_of::<RawPciInfo>(), 16 + 20 + 32);
        assert_eq!(std::mem::size_of::<RawFieldValue>(), 40);
        assert_eq!(std::mem::offset_of!(RawFieldValue, value), 32);
        assert_eq!(std::mem::size_of::<RawProcessDetail>(), 32);
        assert_eq!(std::mem::offset_of!(RawProcessDetail, protected_memory), 24);
        assert_eq!(std::mem::size_of::<RawProcessDetailList>(), 24);
        assert_eq!(PROCESS_DETAIL_LIST_V1, 0x0100_0018);
    }

    #[test]
    fn a_process_without_memory_only_watches_the_gpu() {
        let p = |pid, used_gpu_memory| RawProcessDetail {
            pid,
            used_gpu_memory,
            gpu_instance_id: u32::MAX,
            compute_instance_id: u32::MAX,
            protected_memory: 0,
        };
        let v = processes_of(&[p(1, 4096), p(2, 0), p(3, NVML_VALUE_NOT_AVAILABLE)]);
        assert_eq!(v.iter().map(|p| (p.pid, p.vram_bytes)).collect::<Vec<_>>(), [(1, Some(4096)), (3, None)]);
    }

    #[test]
    fn the_power_field_is_used_only_when_it_is_the_same_counter() {
        const MIN: u64 = 60_000_000_000;
        assert_eq!(same_counter(MIN, MIN), Some(true));
        assert_eq!(same_counter(MIN, MIN + 5_000_000), Some(true), "it ran on between the two reads");
        assert_eq!(same_counter(MIN / 1000, MIN), Some(false), "microseconds");
        assert_eq!(same_counter(0, MIN), Some(false));
        assert_eq!(same_counter(50_000, 50_000_000), None, "too early to tell");
    }

    #[test]
    fn the_power_field_is_never_believed_unchecked() {
        const MIN: u64 = 60_000_000_000;
        let not_asked = || -> Reading<u64> { panic!("the slow call is not needed any more") };
        // a zero from the field hides neither a value nor a reason
        let known = Cell::new(None);
        let refused = Reading::Unavailable(unsupported("violation status"));
        assert_eq!(power_violation(&known, Some(0), || refused.clone()), refused);
        assert_eq!(power_violation(&known, Some(0), || Reading::Value(0)), Reading::Value(0));
        assert_eq!(known.get(), None);
        assert_eq!(power_violation(&known, Some(0), || Reading::Value(MIN)), Reading::Value(MIN));
        assert_eq!(known.get(), Some(false));
        // the same counter replaces the call from the second read on, and the call is back when the field fails
        let known = Cell::new(None);
        assert_eq!(power_violation(&known, Some(MIN), || Reading::Value(MIN + 7)), Reading::Value(MIN + 7));
        assert_eq!(power_violation(&known, Some(MIN + 9), not_asked), Reading::Value(MIN + 9));
        assert_eq!(power_violation(&known, None, || Reading::Value(MIN + 11)), Reading::Value(MIN + 11));
    }
}
