//! Small wgpu helpers shared by the engines: error scopes, completion waits and readback.

use crate::device::FaultIndicators;
use crate::error::GpuError;
use hypsicare_core::CancelToken;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// `1 frame`, `3 frames`: a number with the words that fit it.
pub(crate) fn counted<N: std::fmt::Display + PartialEq + From<u8>>(n: N, one: &str, many: &str) -> String {
    format!("{n} {}", if n == N::from(1) { one } else { many })
}

/// Runs `f` inside validation and out-of-memory error scopes on the calling thread and returns its
/// value together with the first error either scope caught.
///
/// Error scopes are thread-local, so `f` must do its wgpu calls on this thread.
pub fn with_error_scope<T>(device: &wgpu::Device, f: impl FnOnce() -> T) -> (T, Option<GpuError>) {
    let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let val = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let value = f();
    let verr = pollster::block_on(val.pop());
    let oerr = pollster::block_on(oom.pop());
    (value, oerr.or(verr).map(GpuError::from))
}

/// Polls until the given submission (or all submitted work when `None`) completed. Wakes every
/// 50 ms to honour `cancel` and to notice a lost device.
///
/// # Errors
/// [`GpuError::Cancelled`] when the token fires, [`GpuError::DeviceLost`] when the device is lost.
pub fn wait_submission(
    device: &wgpu::Device,
    index: Option<wgpu::SubmissionIndex>,
    cancel: Option<&CancelToken>,
    faults: Option<&FaultIndicators>,
) -> Result<(), GpuError> {
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GpuError::Cancelled);
        }
        let status = device
            .poll(wgpu::PollType::Wait { submission_index: index.clone(), timeout: Some(Duration::from_millis(50)) });
        if let Some(f) = faults
            && f.is_device_lost()
        {
            return Err(GpuError::DeviceLost(f.snapshot().messages.join("; ")));
        }
        match status {
            Ok(_) => return Ok(()),
            Err(wgpu::PollError::Timeout) => {}
            Err(e) => return Err(GpuError::Readback(e.to_string())),
        }
    }
}

/// Copies `size` bytes of `src` starting at `offset` into host memory (via a staging buffer).
///
/// `src` needs `COPY_SRC`. Offsets and size must be multiples of 4.
///
/// # Errors
/// Allocation, mapping, cancellation and device-loss errors.
pub fn read_buffer(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    src: &wgpu::Buffer,
    offset: u64,
    size: u64,
    cancel: Option<&CancelToken>,
    faults: Option<&FaultIndicators>,
) -> Result<Vec<u8>, GpuError> {
    let (staging, err) = with_error_scope(device, || {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback staging"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    });
    if let Some(e) = err {
        return Err(e);
    }
    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("readback") });
    enc.copy_buffer_to_buffer(src, offset, &staging, 0, size);
    let idx = queue.submit([enc.finish()]);
    wait_submission(device, Some(idx), cancel, faults)?;
    map_read(device, &staging, size, cancel, faults)
}

/// Maps a `MAP_READ` buffer, copies out `size` bytes and unmaps it.
///
/// # Errors
/// Mapping failure, cancellation or device loss.
pub fn map_read(
    device: &wgpu::Device,
    buffer: &wgpu::Buffer,
    size: u64,
    cancel: Option<&CancelToken>,
    faults: Option<&FaultIndicators>,
) -> Result<Vec<u8>, GpuError> {
    let done = Arc::new(AtomicBool::new(false));
    let result: Arc<parking_lot::Mutex<Option<Result<(), String>>>> = Arc::new(parking_lot::Mutex::new(None));
    {
        let done = Arc::clone(&done);
        let result = Arc::clone(&result);
        buffer.slice(..size).map_async(wgpu::MapMode::Read, move |r| {
            *result.lock() = Some(r.map_err(|e| e.to_string()));
            done.store(true, Ordering::SeqCst);
        });
    }
    let start = Instant::now();
    while !done.load(Ordering::SeqCst) {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GpuError::Cancelled);
        }
        if let Some(f) = faults
            && f.is_device_lost()
        {
            return Err(GpuError::DeviceLost(f.snapshot().messages.join("; ")));
        }
        let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(Duration::from_millis(50)) });
        if start.elapsed() > Duration::from_secs(120) {
            return Err(GpuError::Readback("buffer map timed out after 120 s".into()));
        }
    }
    let r = result.lock().take();
    match r {
        Some(Ok(())) => {}
        Some(Err(e)) => return Err(GpuError::Readback(e)),
        None => return Err(GpuError::Readback("map callback did not run".into())),
    }
    let data = {
        let view = buffer.slice(..size).get_mapped_range().map_err(|e| GpuError::Readback(e.to_string()))?;
        view.to_vec()
    };
    buffer.unmap();
    Ok(data)
}

/// Decodes little-endian `u32` words from raw bytes (a trailing partial word is ignored).
#[must_use]
pub fn bytes_to_words(bytes: &[u8]) -> Vec<u32> {
    bytes.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect()
}

/// Rounds `n` up to a multiple of `align` (a power of two).
#[must_use]
pub fn align_up(n: u64, align: u64) -> u64 {
    n.div_ceil(align) * align
}

/// A compute shader module compiled from WGSL under an error scope.
///
/// # Errors
/// Returns the validation error (for example a WGSL compile error) instead of panicking.
pub fn shader_module(device: &wgpu::Device, label: &str, wgsl: &str) -> Result<wgpu::ShaderModule, GpuError> {
    let (m, err) = with_error_scope(device, || {
        device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(wgsl.into()),
        })
    });
    match err {
        Some(e) => Err(e),
        None => Ok(m),
    }
}

/// Parses engine parameters strictly: unknown keys are an error (a misspelt key must not silently fall back to
/// a default). `inject_fault` is accepted everywhere; it is read and gated separately by
/// [`hypsicare_core::FaultInjection::from_params`].
///
/// # Errors
/// The serde error when the parameters are malformed or carry an unknown key.
pub(crate) fn parse_params_strict<T: serde::de::DeserializeOwned>(
    params: &serde_json::Value,
) -> Result<T, serde_json::Error> {
    let mut p = params.clone();
    if let Some(o) = p.as_object_mut() {
        o.remove(hypsicare_core::testing::FAULT_INJECTION_PARAM);
    }
    serde_json::from_value(p)
}
