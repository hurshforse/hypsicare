//! The application-facing surface: a caller-owned device, previews into caller textures, the dedicated
//! test thread, and adapter info. Software adapter only.

use hypsicare_core::{CancelToken, CollectingSink, Reading, Verdict};
use hypsicare_gpu::bench::{BenchConfig, MooseBench};
use hypsicare_gpu::device::{FaultIndicators, GpuHandle};
use hypsicare_gpu::moose::preview::MoosePreview;
use hypsicare_gpu::moose::render::{MooseRenderer, RendererOptions};
use hypsicare_gpu::moose::settings::QualitySettings;
use hypsicare_gpu::runner::spawn_test;
use hypsicare_gpu::testutil::{shared_assets, software_gpu};
use hypsicare_gpu::util::read_buffer;
use std::sync::Arc;
use std::time::{Duration, Instant};

const OPTS: RendererOptions = RendererOptions { gen_threads: 2 };

fn small(width: u32, height: u32) -> QualitySettings {
    QualitySettings { width, height, strand_scale: 0.02, msaa: 1, ..QualitySettings::tiny_test() }
}

/// A handle as the GUI would build it: someone else's device and queue plus the application's own faults.
fn foreign_handle(g: &hypsicare_gpu::testutil::SoftwareGpu) -> GpuHandle {
    GpuHandle::from_device(
        g.ctx.device.clone(),
        g.ctx.queue.clone(),
        Some(g.ctx.adapter.clone()),
        FaultIndicators::new(),
    )
}

fn read_texture(gpu: &GpuHandle, tex: &wgpu::Texture, w: u32, h: u32) -> Vec<u8> {
    assert_eq!(w * 4 % 256, 0, "test sizes keep rows 256-byte aligned");
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test readback"),
        size: u64::from(w * 4 * h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let mut enc = gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(w * 4), rows_per_image: Some(h) },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    gpu.queue.submit([enc.finish()]);
    read_buffer(&gpu.device, &gpu.queue, &buf, 0, u64::from(w * 4 * h), None, Some(&gpu.faults)).expect("read")
}

fn target(gpu: &GpuHandle, format: wgpu::TextureFormat, w: u32, h: u32) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("caller target"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

#[test]
fn preview_presents_into_caller_textures_of_either_encoding_at_an_arbitrary_size() {
    let Some(g) = software_gpu() else { return };
    let gpu = foreign_handle(&g);
    let (w, h) = (64, 36);
    let settings = small(w, h);
    let mut reference = MooseRenderer::new(&gpu, &settings, &shared_assets(), &OPTS, None).expect("renderer");
    reference.render_frame_blocking(7, None).expect("frame");
    let want = reference.read_output(None).expect("read");
    assert!(want.rgba.chunks(4).any(|p| p[0] > 8 || p[1] > 8 || p[2] > 8), "the reference frame is not black");

    for format in [wgpu::TextureFormat::Rgba8UnormSrgb, wgpu::TextureFormat::Rgba8Unorm] {
        let mut preview = MoosePreview::new(&gpu, &settings, &shared_assets(), &OPTS, format, None).expect("preview");
        assert_eq!(preview.size(), (w, h));
        let tex = target(&gpu, format, w, h);
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        preview.render_into_blocking(7, &view, None).expect("present");
        assert_eq!(preview.frames_presented(), 1);
        let got = read_texture(&gpu, &tex, w, h);
        assert_eq!(got.len(), want.rgba.len());
        let worst = got.iter().zip(&want.rgba).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(worst <= 3, "{format:?}: presented pixels differ from the renderer output by {worst}");
    }
    assert!(!gpu.faults.snapshot().any(), "{:?}", gpu.faults.snapshot());
}

#[test]
fn preview_resizes_and_stretches_into_a_differently_sized_target() {
    let Some(g) = software_gpu() else { return };
    let gpu = foreign_handle(&g);
    let mut preview =
        MoosePreview::new(&gpu, &small(64, 36), &shared_assets(), &OPTS, wgpu::TextureFormat::Rgba8UnormSrgb, None)
            .expect("preview");
    preview.resize(128, 72, None).expect("resize");
    assert_eq!(preview.size(), (128, 72));
    preview.resize(128, 72, None).expect("same size is a no-op");
    assert!(preview.resize(0, 10, None).is_err());
    assert_eq!(preview.size(), (128, 72), "a refused resize keeps the old size");
    let tex = target(&gpu, wgpu::TextureFormat::Rgba8UnormSrgb, 64, 36);
    preview.render_into_blocking(3, &tex.create_view(&wgpu::TextureViewDescriptor::default()), None).expect("present");
    let got = read_texture(&gpu, &tex, 64, 36);
    assert!(got.chunks(4).any(|p| p[0] > 8 || p[1] > 8 || p[2] > 8));
}

#[test]
fn preview_refuses_hostile_parameters_without_panicking() {
    let Some(g) = software_gpu() else { return };
    let gpu = foreign_handle(&g);
    let a = shared_assets();
    assert!(MoosePreview::new(&gpu, &small(0, 36), &a, &OPTS, wgpu::TextureFormat::Rgba8Unorm, None).is_err());
    assert!(MoosePreview::new(&gpu, &small(64, 36), &a, &OPTS, wgpu::TextureFormat::Depth32Float, None).is_err());
}

#[test]
fn adapter_info_comes_from_the_provided_adapter_or_is_unavailable() {
    let Some(g) = software_gpu() else { return };
    let gpu = foreign_handle(&g);
    match gpu.adapter_info() {
        Reading::Value(i) => {
            assert!(i.is_software, "{i:?}");
            assert!(!i.name.is_empty() && !i.backend.is_empty());
        }
        Reading::Unavailable(m) => panic!("adapter was supplied: {m:?}"),
    }
    let mut no_adapter = gpu.clone();
    no_adapter.adapter = None;
    no_adapter.info = None;
    assert!(matches!(no_adapter.adapter_info(), Reading::Unavailable(_)));
}

#[test]
fn a_benchmark_runs_on_a_dedicated_thread_reports_progress_and_cancels() {
    let Some(g) = software_gpu() else { return };
    let gpu = foreign_handle(&g);
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 100_000;
    cfg.integrity_pass = false;
    let mut b = MooseBench::new(gpu, MooseBench::spec_for(&cfg, "threaded".into()), true);
    b.set_assets(shared_assets());
    b.set_progress_interval(Duration::from_millis(20));
    let sink = Arc::new(CollectingSink::new());
    let job = spawn_test(b, sink.clone()).expect("spawn");
    // Wait for real progress of the timed phase (work completion, not a fixed sleep), then cancel.
    let deadline = Instant::now() + Duration::from_secs(120);
    while !sink.progress_events().iter().any(|p| p.phase == "benchmark") {
        assert!(Instant::now() < deadline && !job.is_finished(), "no benchmark progress");
        std::thread::sleep(Duration::from_millis(10));
    }
    job.cancel();
    let r = job.join();
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
}

#[test]
fn a_precancelled_job_token_interrupts_the_run() {
    let Some(g) = software_gpu() else { return };
    let gpu = foreign_handle(&g);
    let mut cfg = BenchConfig::tiny_test();
    cfg.frames = 100_000;
    cfg.integrity_pass = false;
    let mut b = MooseBench::new(gpu, MooseBench::spec_for(&cfg, "dropped".into()), true);
    b.set_assets(shared_assets());
    let job = spawn_test(b, Arc::new(CollectingSink::new())).expect("spawn");
    let token: CancelToken = job.cancel_token();
    token.cancel();
    assert!(job.spec().name.contains("dropped"));
    let r = job.join();
    assert!(matches!(r.verdict, Verdict::Interrupted { .. }), "{:?}", r.verdict);
}
