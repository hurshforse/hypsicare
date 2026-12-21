//! Error type shared by the GPU engines.

use thiserror::Error;

/// Everything that can go wrong while setting up or driving the GPU.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GpuError {
    /// No adapter matched the selection.
    #[error("no suitable GPU adapter: {0}")]
    NoAdapter(String),
    /// The adapter refused to create a device.
    #[error("device request failed: {0}")]
    DeviceRequest(String),
    /// The device was lost (driver reset, device removed, destroyed).
    #[error("GPU device lost: {0}")]
    DeviceLost(String),
    /// A GPU allocation failed.
    #[error("GPU out of memory: {0}")]
    OutOfMemory(String),
    /// wgpu reported a validation error.
    #[error("GPU validation error: {0}")]
    Validation(String),
    /// Mapping or reading a buffer back failed.
    #[error("GPU readback failed: {0}")]
    Readback(String),
    /// A feature or limit needed by the workload is missing on this device.
    #[error("unsupported on this device: {0}")]
    Unsupported(String),
    /// The operation was cancelled by the caller.
    #[error("cancelled")]
    Cancelled,
    /// Writing an image or other file failed.
    #[error("I/O error: {0}")]
    Io(String),
}

impl From<wgpu::Error> for GpuError {
    fn from(e: wgpu::Error) -> Self {
        match e {
            wgpu::Error::OutOfMemory { .. } => Self::OutOfMemory(e.to_string()),
            wgpu::Error::Validation { .. } => Self::Validation(e.to_string()),
            wgpu::Error::Internal { .. } => Self::Validation(format!("internal: {e}")),
        }
    }
}
