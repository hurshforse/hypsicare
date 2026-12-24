//! The renderer's measurement hooks on the software adapter: they must not change the picture.

use hypsicare_gpu::device::GpuHandle;
use hypsicare_gpu::moose::profile::ProfiledPass;
use hypsicare_gpu::moose::render::{MooseRenderer, RendererOptions};
use hypsicare_gpu::moose::settings::{QualitySettings, ReflectionMode, SimMode};
use hypsicare_gpu::testutil::{shared_assets, software_gpu};

const OPTS: RendererOptions = RendererOptions { gen_threads: 2 };

fn check(gpu: &GpuHandle, s: &QualitySettings, expected: &[ProfiledPass]) {
    let render = |profile: bool| {
        let mut r = MooseRenderer::new(gpu, s, &shared_assets(), &OPTS, None).expect("renderer");
        let timed = profile && r.enable_profiler(2);
        let counted = profile && r.enable_statistics();
        r.simulate(0..3);
        r.render_frame_blocking(3, None).expect("render");
        let hash = r.read_output(None).expect("readback").hash();
        // A second and third frame: recording stops at the limit, statistics at one frame.
        r.render_frame_blocking(4, None).expect("render");
        r.render_frame_blocking(5, None).expect("render");
        let frames = r.read_profile().expect("profile");
        let counts = r.read_statistics().expect("statistics");
        (hash, timed, counted, frames, counts)
    };
    let (plain, .., frames, counts) = render(false);
    assert!(frames.is_empty() && counts.is_empty());
    let (profiled, timed, counted, frames, counts) = render(true);
    assert_eq!(plain, profiled, "profiling changed the picture");
    if timed {
        assert_eq!(frames.len(), 2);
        for f in &frames {
            for p in ProfiledPass::ALL {
                assert_eq!(f.pass_ns[p as usize].is_some(), expected.contains(&p), "{}", p.name());
            }
            assert!(f.whole_ns() > 0.0);
        }
    }
    if counted {
        let passes: Vec<ProfiledPass> = counts.iter().map(|c| c.0).collect();
        let rendered: Vec<ProfiledPass> = expected.iter().copied().filter(|p| *p != ProfiledPass::Sim).collect();
        assert_eq!(passes, rendered);
        for (p, c) in counts {
            assert!(c.vertex_invocations > 0 && c.clipper_invocations > 0, "{}: {c:?}", p.name());
        }
    }
    assert!(!gpu.faults.snapshot().any(), "{:?}", gpu.faults.snapshot().messages);
}

#[test]
fn profiling_every_pass_leaves_the_picture_unchanged() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    check(&gpu, &QualitySettings::tiny_test(), &ProfiledPass::ALL);
}

#[test]
fn profiling_skips_the_passes_a_configuration_does_not_run() {
    let Some(g) = software_gpu() else { return };
    let gpu = GpuHandle::from_context(g.ctx);
    let mut s = QualitySettings::tiny_test();
    s.shadows.key_and_rims = false;
    s.reflection = ReflectionMode::Off;
    s.sim = SimMode::Off;
    s.msaa = 1;
    check(&gpu, &s, &[ProfiledPass::Shadow0, ProfiledPass::Main, ProfiledPass::Tonemap]);
}
