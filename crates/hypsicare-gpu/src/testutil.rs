//! Test support: a shared software device behind a process-wide lock.
//!
//! GPU tests run on the software adapter (lavapipe/llvmpipe) only, never on a window. Cargo runs
//! tests in parallel, so every GPU test takes [`software_gpu`], which serialises them behind one
//! mutex and hands out the shared [`GpuContext`].
//!
//! If the software adapter is missing the helper **panics** with a clear message, unless
//! `HYPSICARE_ALLOW_NO_GPU_TESTS=1`, in which case it returns `None` and the test should return early.
//!
//! Lavapipe defaults to one thread per core. Routine tests must stay within two workers, which can only be
//! requested through the environment: run `LP_NUM_THREADS=2 cargo test -p hypsicare-gpu`. A loud
//! warning is printed once when the variable is missing or larger than 2.

use crate::device::{AdapterSelect, GpuContext, create_headless_device};
use crate::moose::mesh::MeshQuality;
use crate::moose::render::MooseAssets;
use parking_lot::{Mutex, MutexGuard};
use std::sync::{Arc, OnceLock};

/// Environment variable that turns "no software adapter" from a failure into a skip.
pub const ALLOW_NO_GPU_ENV: &str = "HYPSICARE_ALLOW_NO_GPU_TESTS";

static LOCK: Mutex<()> = Mutex::new(());
static CONTEXT: OnceLock<Result<GpuContext, String>> = OnceLock::new();

/// Holds the global GPU-test lock and the shared software context.
pub struct SoftwareGpu {
    _guard: MutexGuard<'static, ()>,
    /// The shared software context.
    pub ctx: &'static GpuContext,
}

fn warn_thread_count() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let n = std::env::var("LP_NUM_THREADS").ok().and_then(|v| v.parse::<u32>().ok());
        if n.is_none_or(|n| n > 2) {
            eprintln!(
                "WARNING hypsicare-gpu tests: LP_NUM_THREADS is {} - lavapipe will use every core. \
                 Run with LP_NUM_THREADS=2 to respect the 2-worker test budget.",
                n.map_or_else(|| "unset".to_string(), |n| n.to_string())
            );
        }
    });
}

/// Takes the GPU-test lock and returns the shared software context.
///
/// Returns `None` only when `HYPSICARE_ALLOW_NO_GPU_TESTS=1` and no software adapter exists.
///
/// # Panics
/// With a clear message when the software adapter is unavailable and the escape hatch is not set.
#[must_use]
pub fn software_gpu() -> Option<SoftwareGpu> {
    warn_thread_count();
    let guard = LOCK.lock();
    let ctx = CONTEXT.get_or_init(|| create_headless_device(&AdapterSelect::Software).map_err(|e| e.to_string()));
    match ctx {
        Ok(ctx) => Some(SoftwareGpu { _guard: guard, ctx }),
        Err(e) => {
            if std::env::var(ALLOW_NO_GPU_ENV).as_deref() == Ok("1") {
                eprintln!("SKIPPING GPU test: no software Vulkan adapter ({e}); {ALLOW_NO_GPU_ENV}=1");
                None
            } else {
                panic!(
                    "GPU tests need a software Vulkan adapter (lavapipe/llvmpipe) but none could be created: {e}. \
                     Install mesa-vulkan-drivers / vulkan-lvp, or set {ALLOW_NO_GPU_ENV}=1 to skip these tests."
                );
            }
        }
    }
}

static ASSETS: OnceLock<Arc<MooseAssets>> = OnceLock::new();

/// The low-quality moose meshes, built once per test process (meshing takes seconds in a debug build).
#[must_use]
pub fn shared_assets() -> Arc<MooseAssets> {
    Arc::clone(ASSETS.get_or_init(|| MooseAssets::build(MeshQuality::Low, 2)))
}
