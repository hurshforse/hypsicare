//! Device error handling: uncaptured errors and device loss reach the fault indicators.

use hypsicare_gpu::device::{AdapterSelect, create_headless_device, enumerate_adapters};
use hypsicare_gpu::testutil::software_gpu;
use std::time::{Duration, Instant};

#[test]
fn enumeration_reports_full_adapter_info() {
    let list = enumerate_adapters();
    if std::env::var("HYPSICARE_ALLOW_NO_GPU_TESTS").as_deref() != Ok("1") {
        assert!(list.iter().any(|a| a.is_software), "no software adapter among {list:?}");
    }
    for a in &list {
        assert!(!a.name.is_empty());
        assert_eq!(a.backend, "Vulkan");
        assert!(a.max_buffer_size > 0 && a.max_texture_dimension_2d >= 2048);
    }
}

#[test]
fn an_uncaptured_validation_error_raises_the_indicator() {
    // The shared device is not used: this test makes its own so a deliberate error cannot leak.
    let Some(_guard) = software_gpu() else { return };
    let ctx = create_headless_device(&AdapterSelect::Software).expect("device");
    assert!(!ctx.faults.snapshot().any());
    // Deliberately invalid: a zero-size buffer with usage flags nobody can combine, outside any scope.
    let _bad = ctx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("deliberately invalid"),
        size: 16,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::UNIFORM,
        mapped_at_creation: false,
    });
    let _ = ctx.device.poll(wgpu::PollType::Wait { submission_index: None, timeout: Some(Duration::from_secs(2)) });
    let snap = ctx.faults.snapshot();
    assert!(snap.uncaptured_errors >= 1, "{snap:?}");
    assert!(snap.validation_errors >= 1, "{snap:?}");
    assert!(snap.any());
    assert!(snap.messages.iter().any(|m| m.contains("validation")));
}

#[test]
fn device_loss_sets_the_indicator() {
    let Some(_guard) = software_gpu() else { return };
    let ctx = create_headless_device(&AdapterSelect::Software).expect("device");
    assert!(!ctx.faults.is_device_lost());
    ctx.device.destroy();
    let t0 = Instant::now();
    while !ctx.faults.is_device_lost() && t0.elapsed() < Duration::from_secs(3) {
        let _ = ctx.device.poll(wgpu::PollType::Poll);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ctx.faults.is_device_lost(), "{:?}", ctx.faults.snapshot());
    assert!(ctx.faults.snapshot().any());
}

#[test]
fn wait_after_device_loss_reports_device_lost_not_a_hang() {
    use hypsicare_gpu::util::wait_submission;
    let Some(_guard) = software_gpu() else { return };
    let ctx = create_headless_device(&AdapterSelect::Software).expect("device");
    ctx.device.destroy();
    let t0 = Instant::now();
    let mut res = Ok(());
    while t0.elapsed() < Duration::from_secs(3) {
        res = wait_submission(&ctx.device, None, None, Some(&ctx.faults));
        if res.is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(res, Err(hypsicare_gpu::error::GpuError::DeviceLost(_))), "{res:?}");
}
