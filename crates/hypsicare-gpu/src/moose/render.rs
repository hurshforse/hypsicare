//! The Hypsi Bench renderer: GPU resources, pipelines and the per-frame command stream.
//!
//! One [`MooseRenderer`] owns everything needed to draw the scene at one [`QualitySettings`] into an
//! offscreen `Rgba8UnormSrgb` texture ([`MooseRenderer::output_texture`]): the meshes, the strand
//! roots (in bounded chunks), the simulated guide hairs, the shadow maps, the reflection target and the
//! HDR targets. It needs only a `&wgpu::Device`/`&wgpu::Queue` (through [`GpuHandle`]) and never creates
//! a surface.
//!
//! Frame order (see `docs/SHADERS.md`): simulation, shadow layers, planar reflection, main HDR pass
//! (backdrop, body, antlers, hooves, eyes, strands, floor), tonemap.

use super::coat::{
    BARB_ANGLE, BARB_SPACING, BARB_WOBBLE, CLUMP_PHASE, CLUMP_WOBBLE, CoatGenerator, CoatSpec, FRAY, FRAY_LIMIT,
    MERGE_CREASE, MERGE_EDGE, MERGE_ROOT, MERGE_SHADE, MERGE_TIP, PLUME_REF_WIDTH, PLUME_SCALE_MIN, PLUME_WIDTH_UNIT,
    Root, WEB_SLOPE,
};
use super::mascot::{FLOOR_OCCLUDERS, SPINE_CAPSULES};
use super::mesh::{MeshQuality, MooseMeshes, Vertex};
use super::profile::{FrameProfile, PassStatistics, ProfiledPass, Profiler, StatisticsRecorder};
use super::scene::{
    EDGE_FACING, EDGE_ROOT, FLOOR_Y, FRAMES_PER_REVOLUTION, FrameInputs, GlobalsU, MERGED_FACING, MERGED_FROM,
    PassKind, REFLECTION_SQUASH, ReviewCamera, SIM_DT, build_globals, drawn_segments, frame_time, turntable_angle,
};

use super::settings::{QualitySettings, ReflectionMode, SimMode};
use super::view::ViewOffset;
use crate::device::GpuHandle;
use crate::error::GpuError;
use crate::util::{align_up, map_read, shader_module, wait_submission, with_error_scope};
use hypsicare_core::CancelToken;
use std::sync::Arc;
use wgpu::util::DeviceExt;

const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
const OUTPUT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const MAX_ROOTS_PER_CHUNK: u64 = 1 << 20;
/// Strands drawn by one instance.
const STRAND_BATCH: u32 = 64;
/// Vertex indices set aside for each strand of a batch: more than the two per row of the longest ribbon.
const STRAND_STRIDE: u32 = 32;
/// Roots generated between two cancellation polls.
const ROOT_SLICE: u64 = 1 << 16;

/// Deterministic logo sculpture, shared across benchmark passes.
#[derive(Debug)]
pub struct MooseAssets {
    /// Feather surfaces and solid details.
    pub meshes: MooseMeshes,
    /// Quality the meshes were built at.
    pub quality: MeshQuality,
}

impl MooseAssets {
    /// Higher detail adds rings and cross sections to each flight feather.
    #[must_use]
    pub fn build(quality: MeshQuality, _threads: usize) -> Arc<Self> {
        Arc::new(Self { meshes: super::mascot::meshes(quality), quality })
    }

    /// Check cancellation on either side of the single mesh build.
    /// # Errors
    /// [`GpuError::Cancelled`] when `cancel` fires.
    pub fn build_cancellable(
        quality: MeshQuality,
        threads: usize,
        cancel: &CancelToken,
    ) -> Result<Arc<Self>, GpuError> {
        if cancel.is_cancelled() {
            return Err(GpuError::Cancelled);
        }
        let assets = Self::build(quality, threads);
        if cancel.is_cancelled() {
            return Err(GpuError::Cancelled);
        }
        Ok(assets)
    }
}

/// Knobs that do not change the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RendererOptions {
    /// Threads used to generate strand roots.
    pub gen_threads: usize,
}

impl Default for RendererOptions {
    fn default() -> Self {
        Self { gen_threads: std::thread::available_parallelism().map_or(2, |n| n.get().min(8)) }
    }
}

/// What a renderer allocated, for display and for the memory-budget check.
#[derive(Debug, Clone, PartialEq)]
pub struct RendererInfo {
    /// Strands actually generated (guard + underfur).
    pub strands: u64,
    /// Guard strands.
    pub guard_strands: u64,
    /// Underfur strands.
    pub underfur_strands: u64,
    /// Simulated guide hairs.
    pub guides: u32,
    /// Segments per strand.
    pub segments: u32,
    /// Mesh triangles.
    pub triangles: u64,
    /// MSAA sample count actually used (may be lower than requested).
    pub msaa: u32,
    /// Number of root buffers.
    pub root_chunks: usize,
    /// Bytes of GPU memory this renderer allocated.
    pub gpu_bytes: u64,
    /// Seconds spent generating and uploading the coat.
    pub setup_seconds: f64,
    /// Human-readable adjustments (clamped MSAA, ...).
    pub notes: Vec<String>,
}

/// A frame read back from the GPU as tightly packed sRGB RGBA8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes, row 0 at the top.
    pub rgba: Vec<u8>,
}

impl RgbaFrame {
    /// FNV-1a hash of the pixel data.
    #[must_use]
    pub fn hash(&self) -> u64 {
        super::rng::fnv1a(&self.rgba)
    }

    /// Pixel `(x, y)` as `[r, g, b, a]`.
    #[must_use]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]]
    }

    /// Number of pixels that differ between two frames of equal size.
    #[must_use]
    pub fn differing_pixels(&self, other: &Self) -> u64 {
        if self.width != other.width || self.height != other.height {
            return u64::from(self.width.max(other.width)) * u64::from(self.height.max(other.height));
        }
        self.rgba.as_chunks::<4>().0.iter().zip(other.rgba.as_chunks::<4>().0.iter()).filter(|(a, b)| a != b).count()
            as u64
    }

    /// Writes the frame as a PNG file.
    ///
    /// # Errors
    /// [`GpuError::Io`] when encoding or writing fails.
    pub fn save_png(&self, path: &std::path::Path) -> Result<(), GpuError> {
        let rgb: Vec<u8> = self.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
        let img = image::RgbImage::from_raw(self.width, self.height, rgb)
            .ok_or_else(|| GpuError::Io("frame buffer has the wrong size".into()))?;
        img.save_with_format(path, image::ImageFormat::Png)
            .map_err(|e| GpuError::Io(format!("{}: {e}", path.display())))
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct SimParams {
    time: f32,
    dt: f32,
    angle: f32,
    omega: f32,
    guide_count: u32,
    segs: u32,
    reset: u32,
    iterations: u32,
    global_stiff: f32,
    local_stiff: f32,
    damping: f32,
    drag: f32,
    gravity_scale: f32,
    ncolliders: u32,
    stride: u32,
    pad: u32,
    wind: [f32; 4],
    colliders: [[f32; 4]; 64],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MaterialU {
    kind: u32,
    rough: f32,
    f0: f32,
    pad: f32,
    base: [f32; 4],
}

struct MeshGpu {
    vertices: wgpu::Buffer,
    indices: wgpu::Buffer,
    index_count: u32,
}

struct StrandChunk {
    bind: wgpu::BindGroup,
    count: u32,
}

/// The triangle lists of a batch of strands, one for every drawn segment count from 2 up, in one buffer.
struct StrandIndices {
    buffer: wgpu::Buffer,
    /// Index ranges, the first for 2 segments.
    ranges: Vec<std::ops::Range<u32>>,
}

impl StrandIndices {
    fn range(&self, segments: u32) -> std::ops::Range<u32> {
        self.ranges[(segments.max(2) - 2).min(self.ranges.len() as u32 - 1) as usize].clone()
    }
}

/// The indices of [`STRAND_BATCH`] ribbons of each segment count up to `max`: two triangles per segment, in the
/// order of the strands.
fn strand_indices(max: u32) -> (Vec<u16>, Vec<std::ops::Range<u32>>) {
    let mut indices = Vec::new();
    let mut ranges = Vec::new();
    for segments in 2..=max.max(2) {
        let start = indices.len() as u32;
        for strand in 0..STRAND_BATCH {
            for k in 0..segments {
                let v = strand * STRAND_STRIDE + 2 * k;
                indices.extend([0, 1, 2, 2, 1, 3].map(|c| (v + c) as u16));
            }
        }
        ranges.push(start..indices.len() as u32);
    }
    (indices, ranges)
}

struct Layouts {
    globals: wgpu::BindGroupLayout,
    tonemap: wgpu::BindGroupLayout,
    scene: wgpu::BindGroupLayout,
    strands: wgpu::BindGroupLayout,
    material: wgpu::BindGroupLayout,
    sim: wgpu::BindGroupLayout,
}

struct Pipelines {
    mesh_main: wgpu::RenderPipeline,
    mesh_solid: wgpu::RenderPipeline,
    mesh_refl: wgpu::RenderPipeline,
    mesh_shadow: wgpu::RenderPipeline,
    backdrop: wgpu::RenderPipeline,
    floor: wgpu::RenderPipeline,
    strand_main: wgpu::RenderPipeline,
    strand_refl: wgpu::RenderPipeline,
    strand_shadow: wgpu::RenderPipeline,
    tonemap: wgpu::RenderPipeline,
    sim: wgpu::ComputePipeline,
}

struct Targets {
    hdr_view: wgpu::TextureView,
    msaa_color_view: Option<wgpu::TextureView>,
    depth_view: wgpu::TextureView,
    output: wgpu::Texture,
    output_view: wgpu::TextureView,
    refl_view: wgpu::TextureView,
    refl_depth_view: wgpu::TextureView,
    shadow_array_view: wgpu::TextureView,
    shadow_layer_views: Vec<wgpu::TextureView>,
}

fn concat(parts: &[&str]) -> String {
    parts.join("\n")
}

const STRAND_REST: &str = include_str!("../../shaders/strand_rest.wgsl");
const COMMON: &str = include_str!("../../shaders/common.wgsl");
const STRANDS: &str = include_str!("../../shaders/strands.wgsl");
const SURFACE: &str = include_str!("../../shaders/surface.wgsl");
const SIM: &str = include_str!("../../shaders/sim.wgsl");

/// Constants of the scene and the plumage that both render shader modules need.
fn scene_constants_wgsl() -> String {
    let [root, tip] = BARB_ANGLE;
    format!(
        "const FLOOR_Y: f32 = {FLOOR_Y:?};\nconst REFLECTION_SQUASH: f32 = {REFLECTION_SQUASH:?};\nconst EDGE_FACING: f32 = {EDGE_FACING:?};\nconst EDGE_ROOT: f32 = {EDGE_ROOT:?};\nconst MERGED_FACING: f32 = {MERGED_FACING:?};\nconst MERGED_FROM: f32 = {MERGED_FROM:?};\nconst STRAND_BATCH: u32 = {STRAND_BATCH}u;\nconst STRAND_STRIDE: u32 = {STRAND_STRIDE}u;\nconst BARB_ANGLE_ROOT: f32 = {root:?};\nconst BARB_ANGLE_TIP: f32 = {tip:?};\n{}",
        plume_scale_wgsl()
    )
}

/// The sizes of a feather's fringe, and `coat::plume_scale`.
fn plume_scale_wgsl() -> String {
    format!(
        "const PLUME_WIDTH_UNIT: f32 = {PLUME_WIDTH_UNIT:?};\nconst BARB_SPACING: f32 = {BARB_SPACING:?};\nconst CLUMP_PHASE: f32 = {CLUMP_PHASE:?};\nconst FRAY: f32 = {FRAY:?};\nconst FRAY_LIMIT: f32 = {FRAY_LIMIT:?};\nconst BARB_WOBBLE: f32 = {BARB_WOBBLE:?};\nconst CLUMP_WOBBLE: f32 = {CLUMP_WOBBLE:?};\nfn plume_scale(half_width: f32) -> f32 {{ return clamp(half_width / {PLUME_REF_WIDTH:?}, {PLUME_SCALE_MIN:?}, 1.0); }}\n{}",
        merge_wgsl()
    )
}

/// The shading of a feather by its `merge` value.
fn merge_wgsl() -> String {
    let v = |[a, b]: [f32; 2]| format!("vec2<f32>({a:?}, {b:?})");
    format!(
        "const MERGE_ROOT = {};\nconst MERGE_TIP = {};\nconst MERGE_EDGE = {};\nconst MERGE_SHADE = {};\nconst MERGE_CREASE = {};\nconst WEB_SLOPE: f32 = {WEB_SLOPE:?};",
        v(MERGE_ROOT),
        v(MERGE_TIP),
        v(MERGE_EDGE),
        v(MERGE_SHADE),
        v(MERGE_CREASE)
    )
}

/// [`FLOOR_OCCLUDERS`] as a WGSL constant array, for `contact` in `surface.wgsl`.
fn floor_occluders_wgsl() -> String {
    let n = FLOOR_OCCLUDERS.len();
    let v = |[x, y, z, w]: [f32; 4]| format!("vec4<f32>({x:?}, {y:?}, {z:?}, {w:?})");
    let list: Vec<String> = FLOOR_OCCLUDERS.iter().flat_map(|&(a, b)| [v(a), v(b)]).collect();
    format!(
        "const FLOOR_OCCLUDER_COUNT: i32 = {n};\nconst FLOOR_OCCLUDERS = array<vec4<f32>, {}>({});",
        2 * n,
        list.join(", ")
    )
}

/// The renderer. See the module documentation.
pub struct MooseRenderer {
    gpu: GpuHandle,
    settings: QualitySettings,
    segments: u32,
    /// Drawn `(guard, underfur)` segments of each pass of the frame being encoded, in `globals` order.
    drawn: [(u32, u32); 5],
    msaa: u32,
    layers: u32,
    sim_active: bool,
    sim_mask: u32,
    pipelines: Pipelines,
    targets: Targets,
    globals: Vec<wgpu::Buffer>,
    globals_bg: Vec<wgpu::BindGroup>,
    tonemap_bg: wgpu::BindGroup,
    scene_bg_main: wgpu::BindGroup,
    scene_bg_refl: wgpu::BindGroup,
    materials: Vec<wgpu::BindGroup>,
    meshes: [Option<MeshGpu>; 5],
    guard_chunks: Vec<StrandChunk>,
    under_chunks: Vec<StrandChunk>,
    strand_indices: StrandIndices,
    sim_uniform_step: wgpu::Buffer,
    sim_bg_step: wgpu::BindGroup,
    sim_bg_reset: wgpu::BindGroup,
    sim_params: SimParams,
    guide_count: u32,
    needs_reset: bool,
    review_camera: Option<ReviewCamera>,
    /// Set only for comparisons; `None` keeps what [`build_globals`] chose.
    facing_threshold: Option<f32>,
    view: Option<ViewOffset>,
    info: RendererInfo,
    gpu_bytes: u64,
    /// The token the renderer was built with: once cancelled, its submissions no longer wait at the gate.
    cancel: Option<CancelToken>,
    /// Measurement only (`examples/frame_profile.rs`); the application never enables either.
    profiler: Option<Profiler>,
    statistics: Option<StatisticsRecorder>,
}

impl std::fmt::Debug for MooseRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MooseRenderer")
            .field("settings", &self.settings)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

#[allow(clippy::too_many_arguments)] // a flat texture descriptor, called in a dozen places
fn tex(
    device: &wgpu::Device,
    label: &str,
    w: u32,
    h: u32,
    layers: u32,
    samples: u32,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: w.max(1), height: h.max(1), depth_or_array_layers: layers.max(1) },
        mip_level_count: 1,
        sample_count: samples,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        // egui samples gamma-encoded bytes. Allow a linear-format view of the
        // same storage so the UI can present the output without a GPU copy.
        view_formats: if format == OUTPUT_FORMAT { &[wgpu::TextureFormat::Rgba8Unorm] } else { &[] },
    })
}

fn tex_bytes(w: u32, h: u32, layers: u32, samples: u32, bytes_per_px: u64) -> u64 {
    u64::from(w.max(1)) * u64::from(h.max(1)) * u64::from(layers.max(1)) * u64::from(samples) * bytes_per_px
}

fn bgl_entry(binding: u32, visibility: wgpu::ShaderStages, ty: wgpu::BindingType) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry { binding, visibility, ty, count: None }
}

fn buffer_ty(ty: wgpu::BufferBindingType) -> wgpu::BindingType {
    wgpu::BindingType::Buffer { ty, has_dynamic_offset: false, min_binding_size: None }
}

impl MooseRenderer {
    /// Builds a renderer for `settings` using meshes from `assets`.
    ///
    /// Strand roots are generated and uploaded chunk by chunk, so host memory stays bounded for any
    /// density. `cancel` is polled between chunks.
    ///
    /// # Errors
    /// [`GpuError::OutOfMemory`] when an allocation fails, [`GpuError::Validation`] for shader or
    /// pipeline errors, [`GpuError::Cancelled`] when `cancel` fires.
    pub fn new(
        gpu: &GpuHandle,
        settings: &QualitySettings,
        assets: &Arc<MooseAssets>,
        options: &RendererOptions,
        cancel: Option<&CancelToken>,
    ) -> Result<Self, GpuError> {
        let started = std::time::Instant::now();
        let device = &gpu.device;
        let caps = gpu.render_caps();
        let mut notes = Vec::new();
        let msaa = caps.clamp_msaa(settings.msaa);
        if msaa != settings.msaa {
            notes.push(format!("MSAA x{} is not supported by this device; using x{msaa}", settings.msaa));
        }
        let limits = device.limits();
        let max_dim = limits.max_texture_dimension_2d;
        if settings.width == 0 || settings.height == 0 || settings.shadows.resolution == 0 {
            return Err(GpuError::Unsupported(format!(
                "a render target must be at least 1x1 (requested {}x{}, shadow map {})",
                settings.width, settings.height, settings.shadows.resolution
            )));
        }
        if !matches!(settings.msaa, 1 | 2 | 4 | 8) {
            return Err(GpuError::Unsupported(format!("MSAA x{} is not one of 1, 2, 4, 8", settings.msaa)));
        }
        if settings.width > max_dim || settings.height > max_dim || settings.shadows.resolution > max_dim {
            return Err(GpuError::Unsupported(format!(
                "requested {}x{} (shadow map {}) exceeds the device's {max_dim} px texture limit",
                settings.width, settings.height, settings.shadows.resolution
            )));
        }
        let mut s = *settings;
        s.msaa = msaa;
        let spec = {
            let mut c = CoatSpec::preset(s.density);
            c.total_strands = s.total_strands();
            c
        };
        let segments = spec.segments;
        let layers: u32 = if s.shadows.key_and_rims { 3 } else { 1 };
        let sim_active = s.sim != SimMode::Off;
        let sim_mask = match s.sim {
            SimMode::Off => 0,
            SimMode::Guard => 1,
            SimMode::Full => 3,
        };

        let mut gpu_bytes = 0u64;
        let (built, err) = with_error_scope(device, || -> Result<_, GpuError> {
            let layouts = make_layouts(device);
            let pipelines = make_pipelines(device, &layouts, msaa)?;
            Ok((layouts, pipelines))
        });
        if let Some(e) = err {
            return Err(e);
        }
        let (layouts, pipelines) = built?;

        // --- targets -----------------------------------------------------------------------------
        let (w, h) = (s.width, s.height);
        let (rw, rh) = ((w / 2).max(1), (h / 2).max(1));
        let sh = s.shadows.resolution;
        let rt = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let bind = wgpu::TextureUsages::TEXTURE_BINDING;
        let (targets, err) = with_error_scope(device, || {
            let hdr = tex(device, "moose hdr", w, h, 1, 1, HDR_FORMAT, rt | bind);
            gpu_bytes += tex_bytes(w, h, 1, 1, 8);
            let msaa_color_view = (msaa > 1).then(|| {
                gpu_bytes += tex_bytes(w, h, 1, msaa, 8);
                tex(device, "moose hdr msaa", w, h, 1, msaa, HDR_FORMAT, rt)
                    .create_view(&wgpu::TextureViewDescriptor::default())
            });
            let depth = tex(device, "moose depth", w, h, 1, msaa, DEPTH_FORMAT, rt);
            gpu_bytes += tex_bytes(w, h, 1, msaa, 4);
            let output =
                tex(device, "moose output", w, h, 1, 1, OUTPUT_FORMAT, rt | bind | wgpu::TextureUsages::COPY_SRC);
            gpu_bytes += tex_bytes(w, h, 1, 1, 4);
            let refl_dim = if s.reflection == ReflectionMode::Off { (1, 1) } else { (rw, rh) };
            let refl = tex(device, "moose reflection", refl_dim.0, refl_dim.1, 1, 1, HDR_FORMAT, rt | bind);
            let refl_depth = tex(device, "moose reflection depth", refl_dim.0, refl_dim.1, 1, 1, DEPTH_FORMAT, rt);
            gpu_bytes += tex_bytes(refl_dim.0, refl_dim.1, 1, 1, 12);
            let shadow = tex(device, "moose shadow", sh, sh, layers, 1, DEPTH_FORMAT, rt | bind);
            gpu_bytes += tex_bytes(sh, sh, layers, 1, 4);
            let shadow_layer_views = (0..layers)
                .map(|l| {
                    shadow.create_view(&wgpu::TextureViewDescriptor {
                        label: Some("shadow layer"),
                        dimension: Some(wgpu::TextureViewDimension::D2),
                        base_array_layer: l,
                        array_layer_count: Some(1),
                        ..Default::default()
                    })
                })
                .collect();
            let shadow_array_view = shadow.create_view(&wgpu::TextureViewDescriptor {
                label: Some("shadow array"),
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            });
            Targets {
                hdr_view: hdr.create_view(&wgpu::TextureViewDescriptor::default()),
                msaa_color_view,
                depth_view: depth.create_view(&wgpu::TextureViewDescriptor::default()),
                output_view: output.create_view(&wgpu::TextureViewDescriptor::default()),
                output,
                refl_view: refl.create_view(&wgpu::TextureViewDescriptor::default()),
                refl_depth_view: refl_depth.create_view(&wgpu::TextureViewDescriptor::default()),
                shadow_array_view,
                shadow_layer_views,
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        // A 1x1 black reflection texture for passes that must not sample the real one.
        let dummy_refl =
            tex(device, "moose dummy reflection", 1, 1, 1, 1, HDR_FORMAT, bind | wgpu::TextureUsages::COPY_DST);
        let dummy_refl_view = dummy_refl.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("moose linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        // --- uniforms and bind groups ----------------------------------------------------------
        let frame0 =
            FrameInputs { frame: 0, segments, sim_mask, alpha_to_coverage: msaa > 1, camera: None, view: None };
        let kinds =
            [PassKind::Main, PassKind::Reflection, PassKind::Shadow(0), PassKind::Shadow(1), PassKind::Shadow(2)];
        let globals: Vec<wgpu::Buffer> = kinds
            .iter()
            .map(|k| {
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("moose globals"),
                    contents: bytemuck::bytes_of(&build_globals(&s, &frame0, *k)),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                })
            })
            .collect();
        gpu_bytes += kinds.len() as u64 * std::mem::size_of::<GlobalsU>() as u64;
        let globals_bg: Vec<wgpu::BindGroup> = globals
            .iter()
            .map(|b| {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("moose globals bg"),
                    layout: &layouts.globals,
                    entries: &[wgpu::BindGroupEntry { binding: 0, resource: b.as_entire_binding() }],
                })
            })
            .collect();
        let tonemap_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("moose tonemap bg"),
            layout: &layouts.tonemap,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: globals[0].as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&targets.hdr_view) },
            ],
        });
        let scene_bg = |refl: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("moose scene bg"),
                layout: &layouts.scene,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&targets.shadow_array_view),
                    },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(refl) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&sampler) },
                ],
            })
        };
        let scene_bg_main = scene_bg(&targets.refl_view);
        let scene_bg_refl = scene_bg(&dummy_refl_view);
        let material_defs: [MaterialU; 5] = [
            MaterialU { kind: 0, rough: 0.8, f0: 0.03, pad: 0.0, base: [0.0; 4] },
            MaterialU { kind: 1, rough: 0.55, f0: 0.045, pad: 0.0, base: [0.0; 4] },
            MaterialU { kind: 2, rough: 0.35, f0: 0.04, pad: 0.0, base: [0.0; 4] },
            MaterialU { kind: 3, rough: 0.5, f0: 0.0, pad: 0.0, base: [0.0; 4] },
            MaterialU { kind: 4, rough: 0.45, f0: 0.035, pad: 0.0, base: [0.0; 4] },
        ];
        let materials: Vec<wgpu::BindGroup> = material_defs
            .iter()
            .map(|m| {
                let b = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("moose material"),
                    contents: bytemuck::bytes_of(m),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("moose material bg"),
                    layout: &layouts.material,
                    entries: &[wgpu::BindGroupEntry { binding: 0, resource: b.as_entire_binding() }],
                })
            })
            .collect();

        // --- meshes --------------------------------------------------------------------------
        let mesh_list = [
            &assets.meshes.body,
            &assets.meshes.antlers,
            &assets.meshes.hooves,
            &assets.meshes.eyes,
            &assets.meshes.lids,
        ];
        let mut triangles = 0u64;
        let (meshes, err) = with_error_scope(device, || {
            let mut out: [Option<MeshGpu>; 5] = [None, None, None, None, None];
            for (slot, m) in out.iter_mut().zip(mesh_list) {
                if m.indices.is_empty() {
                    continue;
                }
                triangles += m.triangle_count() as u64;
                gpu_bytes += (m.vertices.len() * std::mem::size_of::<Vertex>() + m.indices.len() * 4) as u64;
                *slot = Some(MeshGpu {
                    vertices: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("moose vertices"),
                        contents: bytemuck::cast_slice(&m.vertices),
                        usage: wgpu::BufferUsages::VERTEX,
                    }),
                    indices: device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("moose indices"),
                        contents: bytemuck::cast_slice(&m.indices),
                        usage: wgpu::BufferUsages::INDEX,
                    }),
                    index_count: m.indices.len() as u32,
                });
            }
            out
        });
        if let Some(e) = err {
            return Err(e);
        }

        // --- coat ------------------------------------------------------------------------------
        let threads = options.gen_threads.max(1);
        let gen_ = CoatGenerator::plumage(&assets.meshes.body, spec, threads);
        let guide_count = spec.guide_count();
        let verts_per_guide = u64::from(segments) + 1;
        let guide_buf_bytes = if sim_active { u64::from(guide_count) * verts_per_guide * 16 } else { 16 };
        let storage = wgpu::BufferUsages::STORAGE;
        let (guides, err) = with_error_scope(device, || {
            let mk = |label: &str, size: u64, extra: wgpu::BufferUsages| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size,
                    usage: storage | extra,
                    mapped_at_creation: false,
                })
            };
            let gpos = mk("guide pos", guide_buf_bytes, wgpu::BufferUsages::empty());
            let gprev = mk("guide prev", guide_buf_bytes, wgpu::BufferUsages::empty());
            let gdisp = mk("guide disp", guide_buf_bytes, wgpu::BufferUsages::COPY_DST);
            let guide_roots = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("guide roots"),
                contents: bytemuck::cast_slice(gen_.guides()),
                usage: storage,
            });
            (gpos, gprev, gdisp, guide_roots)
        });
        if let Some(e) = err {
            return Err(e);
        }
        let (gpos, gprev, gdisp, guide_roots) = guides;
        gpu_bytes += guide_buf_bytes * 3 + u64::from(guide_count) * 64;

        let chunk_cap = (limits.max_storage_buffer_binding_size.min(limits.max_buffer_size)
            / std::mem::size_of::<Root>() as u64)
            .clamp(1, MAX_ROOTS_PER_CHUNK);
        let mut make_chunks = |guard: bool| -> Result<Vec<StrandChunk>, GpuError> {
            let total = if guard { spec.guard_count() } else { spec.under_count() };
            let mut chunks = Vec::new();
            let mut start = 0u64;
            while start < total {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(GpuError::Cancelled);
                }
                let end = (start + chunk_cap).min(total);
                // Generate in slices of 64 Ki roots so cancellation is noticed within a few milliseconds.
                let mut roots: Vec<Root> = Vec::with_capacity((end - start) as usize);
                let mut at = start;
                while at < end {
                    if cancel.is_some_and(CancelToken::is_cancelled) {
                        return Err(GpuError::Cancelled);
                    }
                    let to = (at + ROOT_SLICE).min(end);
                    roots.extend(if guard {
                        gen_.guard_roots(at..to, threads)
                    } else {
                        gen_.under_roots(at..to, threads)
                    });
                    at = to;
                }
                let (chunk, err) = with_error_scope(device, || {
                    let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("strand roots"),
                        contents: bytemuck::cast_slice(&roots),
                        usage: storage,
                    });
                    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("strand bg"),
                        layout: &layouts.strands,
                        entries: &[
                            wgpu::BindGroupEntry { binding: 0, resource: buf.as_entire_binding() },
                            wgpu::BindGroupEntry { binding: 1, resource: gdisp.as_entire_binding() },
                        ],
                    });
                    StrandChunk { bind: bg, count: roots.len() as u32 }
                });
                if let Some(e) = err {
                    return Err(e);
                }
                gpu_bytes += roots.len() as u64 * std::mem::size_of::<Root>() as u64;
                chunks.push(chunk);
                start = end;
            }
            Ok(chunks)
        };
        let guard_chunks = make_chunks(true)?;
        let under_chunks = make_chunks(false)?;
        // Zoom changes the drawn segments live, up to the simulated ones of the density.
        let (indices, ranges) = strand_indices(segments);
        gpu_bytes += (indices.len() * 2) as u64;
        let (buffer, err) = with_error_scope(device, || {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("strand indices"),
                contents: bytemuck::cast_slice(&indices),
                usage: wgpu::BufferUsages::INDEX,
            })
        });
        if let Some(e) = err {
            return Err(e);
        }
        let strand_indices = StrandIndices { buffer, ranges };

        // --- simulation ----------------------------------------------------------------------
        let groups = guide_count.div_ceil(64).max(1);
        let groups_x = groups.min(65_535);
        let mut colliders = [[0.0f32; 4]; 64];
        let ncolliders = SPINE_CAPSULES.len();
        for (i, (a, b)) in SPINE_CAPSULES.into_iter().enumerate() {
            colliders[i * 2] = a;
            colliders[i * 2 + 1] = b;
        }
        let iterations = match s.density {
            super::coat::DensityPreset::Low | super::coat::DensityPreset::Medium => 2,
            super::coat::DensityPreset::High | super::coat::DensityPreset::Ultra => 3,
            super::coat::DensityPreset::Extreme => 4,
        };
        let sim_params = SimParams {
            time: 0.0,
            dt: SIM_DT,
            angle: 0.0,
            omega: std::f32::consts::TAU / 60.0,
            guide_count,
            segs: segments,
            reset: 0,
            iterations,
            global_stiff: 0.10,
            local_stiff: 0.12,
            damping: 0.965,
            drag: 9.0,
            gravity_scale: 0.05,
            ncolliders: ncolliders as u32,
            stride: groups_x * 64,
            pad: 0,
            wind: [0.15, 0.40, 11.0, 2.1],
            colliders,
        };
        let mk_sim_uniform = |p: &SimParams| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("sim params"),
                contents: bytemuck::bytes_of(p),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            })
        };
        let sim_uniform_step = mk_sim_uniform(&sim_params);
        let sim_uniform_reset = mk_sim_uniform(&SimParams { reset: 1, ..sim_params });
        gpu_bytes += 2 * std::mem::size_of::<SimParams>() as u64;
        let sim_bg = |u: &wgpu::Buffer| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("sim bg"),
                layout: &layouts.sim,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: u.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: guide_roots.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: gpos.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 3, resource: gprev.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 4, resource: gdisp.as_entire_binding() },
                ],
            })
        };
        let sim_bg_step = sim_bg(&sim_uniform_step);
        let sim_bg_reset = sim_bg(&sim_uniform_reset);

        let info = RendererInfo {
            strands: spec.total_strands,
            guard_strands: spec.guard_count(),
            underfur_strands: spec.under_count(),
            guides: guide_count,
            segments,
            triangles,
            msaa,
            root_chunks: guard_chunks.len() + under_chunks.len(),
            gpu_bytes,
            setup_seconds: started.elapsed().as_secs_f64(),
            notes,
        };
        let mut r = Self {
            gpu: gpu.clone(),
            settings: s,
            segments,
            drawn: [(2, 2); 5],
            msaa,
            layers,
            sim_active,
            sim_mask,
            pipelines,
            targets,
            globals,
            globals_bg,
            tonemap_bg,
            scene_bg_main,
            scene_bg_refl,
            materials,
            meshes,
            guard_chunks,
            under_chunks,
            strand_indices,
            sim_uniform_step,
            sim_bg_step,
            sim_bg_reset,
            sim_params,
            guide_count,
            needs_reset: true,
            review_camera: None,
            facing_threshold: None,
            view: None,
            info,
            gpu_bytes,
            cancel: cancel.cloned(),
            profiler: None,
            statistics: None,
        };
        r.gpu_bytes = r.info.gpu_bytes;
        // Seed the dummy reflection texture with black (textures start zeroed, but make it explicit).
        let _ = dummy_refl;
        Ok(r)
    }

    /// Settings in effect (MSAA clamped to the device).
    #[must_use]
    pub fn settings(&self) -> &QualitySettings {
        &self.settings
    }

    /// What was allocated.
    #[must_use]
    pub fn info(&self) -> &RendererInfo {
        &self.info
    }

    /// The device and queue this renderer draws with.
    #[must_use]
    pub fn gpu(&self) -> &GpuHandle {
        &self.gpu
    }

    /// The `Rgba8UnormSrgb` output texture (usable as a sampled texture by the application without
    /// any readback; it also has `COPY_SRC`).
    #[must_use]
    pub fn output_texture(&self) -> &wgpu::Texture {
        &self.targets.output
    }

    /// A view of the output texture.
    #[must_use]
    pub fn output_view(&self) -> &wgpu::TextureView {
        &self.targets.output_view
    }

    /// Installs (or, with `None`, removes) a review camera for subsequent frames.
    ///
    /// **Review only** (stills for art direction): a benchmark never calls this, the benchmark camera is
    /// fixed by the concept and not part of the settings, and `MooseBench` has no way to set one.
    pub fn set_review_camera(&mut self, camera: Option<ReviewCamera>) {
        self.review_camera = camera;
    }

    /// The review camera, if one is installed.
    #[must_use]
    pub fn review_camera(&self) -> Option<ReviewCamera> {
        self.review_camera
    }

    /// Replaces [`super::scene::FACING_THRESHOLD`] (and the zoomed view's -2) for subsequent frames; -2 draws every
    /// strand. For comparisons only (tests and measurement tools): a benchmark never calls this.
    #[doc(hidden)]
    pub fn set_facing_threshold(&mut self, threshold: f32) {
        self.facing_threshold = Some(threshold);
    }

    /// Draws subsequent frames from the user's view ([`super::view`]); `None` restores the fixed benchmark
    /// view. Only the picture changes: the simulation is the same either way.
    pub fn set_view(&mut self, view: Option<ViewOffset>) {
        self.view = view;
    }

    /// Starts GPU timestamp profiling of the next `max_frames` calls of [`MooseRenderer::render_frame`],
    /// replacing any earlier recording. Returns `false` (and profiles nothing) when the device has no
    /// `TIMESTAMP_QUERY`. For measurement tools only: the application never enables it.
    pub fn enable_profiler(&mut self, max_frames: u32) -> bool {
        self.profiler = Profiler::new(&self.gpu.device, &self.gpu.queue, max_frames);
        self.profiler.is_some()
    }

    /// Waits for the queue and reads back the timings of the profiled frames.
    ///
    /// # Errors
    /// Allocation, mapping or device-loss errors.
    pub fn read_profile(&self) -> Result<Vec<FrameProfile>, GpuError> {
        self.profiler.as_ref().map_or_else(|| Ok(Vec::new()), |p| p.read(&self.gpu))
    }

    /// Counts vertex, primitive and fragment work of each render pass of the next
    /// [`MooseRenderer::render_frame`] call. Returns `false` without `PIPELINE_STATISTICS_QUERY`.
    pub fn enable_statistics(&mut self) -> bool {
        self.statistics = StatisticsRecorder::new(&self.gpu.device);
        self.statistics.is_some()
    }

    /// Waits for the queue and reads back the counts of the frame after
    /// [`MooseRenderer::enable_statistics`]; empty when no such frame was rendered.
    ///
    /// # Errors
    /// Allocation, mapping or device-loss errors.
    pub fn read_statistics(&self) -> Result<Vec<(ProfiledPass, PassStatistics)>, GpuError> {
        self.statistics.as_ref().map_or_else(|| Ok(Vec::new()), |p| p.read(&self.gpu))
    }

    /// Restarts the fur simulation from the rest pose at the next frame.
    pub fn reset(&mut self) {
        self.needs_reset = true;
    }

    /// Number of simulated guide hairs.
    #[must_use]
    pub fn guide_count(&self) -> u32 {
        self.guide_count
    }

    fn sim_params_for(&self, frame: u32) -> SimParams {
        SimParams { time: frame_time(frame), angle: turntable_angle(frame), ..self.sim_params }
    }

    fn encode_sim(&mut self, enc: &mut wgpu::CommandEncoder, frame: u32, profiler: Option<&Profiler>) {
        if !self.sim_active {
            return;
        }
        let groups = self.guide_count.div_ceil(64).max(1);
        let gx = groups.min(65_535);
        let gy = groups.div_ceil(gx);
        if self.needs_reset {
            let mut pass = enc
                .begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("fur reset"), timestamp_writes: None });
            pass.set_pipeline(&self.pipelines.sim);
            pass.set_bind_group(0, &self.sim_bg_reset, &[]);
            pass.dispatch_workgroups(gx, gy, 1);
            self.needs_reset = false;
        }
        self.gpu.queue.write_buffer(&self.sim_uniform_step, 0, bytemuck::bytes_of(&self.sim_params_for(frame)));
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("fur step"),
            timestamp_writes: profiler.and_then(|p| p.compute_writes(ProfiledPass::Sim)),
        });
        pass.set_pipeline(&self.pipelines.sim);
        pass.set_bind_group(0, &self.sim_bg_step, &[]);
        pass.dispatch_workgroups(gx, gy, 1);
    }

    /// Advances the fur simulation by one fixed step for each frame in `frames` without rendering.
    /// Used to bring a still image's fur to the state it would have in a running benchmark.
    pub fn simulate(&mut self, frames: std::ops::Range<u32>) {
        if !self.sim_active {
            return;
        }
        for f in frames {
            let mut enc =
                self.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("fur warm-up") });
            self.encode_sim(&mut enc, f, None);
            self.submit(enc);
        }
    }

    /// Every submission of the renderer: it waits while the window's surface is being configured, unless the
    /// run is cancelled.
    fn submit(&self, enc: wgpu::CommandEncoder) -> wgpu::SubmissionIndex {
        let commands = enc.finish();
        let cancelled = || self.cancel.as_ref().is_some_and(CancelToken::is_cancelled);
        self.gpu.faults.gate().pass_unless(cancelled, || self.gpu.queue.submit([commands]))
    }

    fn write_globals(&mut self, frame: u32) {
        let inputs = FrameInputs {
            frame,
            segments: self.segments,
            sim_mask: self.sim_mask,
            alpha_to_coverage: self.msaa > 1,
            camera: self.review_camera,
            view: self.view,
        };
        let kinds =
            [PassKind::Main, PassKind::Reflection, PassKind::Shadow(0), PassKind::Shadow(1), PassKind::Shadow(2)];
        self.drawn = kinds.map(|kind| drawn_segments(&self.settings, &inputs, kind));
        for (buf, kind) in self.globals.iter().zip(kinds) {
            let mut g = build_globals(&self.settings, &inputs, kind);
            g.frame[2] = self.facing_threshold.unwrap_or(g.frame[2]);
            self.gpu.queue.write_buffer(buf, 0, bytemuck::bytes_of(&g));
        }
    }

    /// Renders frame number `frame` (the turntable angle and the air follow from it): one fixed
    /// simulation step, shadows, reflection, the main pass and the tonemap. Returns the submission index
    /// so the caller can wait for real GPU completion.
    pub fn render_frame(&mut self, frame: u32) -> wgpu::SubmissionIndex {
        self.write_globals(frame);
        let mut enc =
            self.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("moose frame") });
        // Taken out for the frame so that encoding can borrow them next to `&mut self`.
        let mut profiler = self.profiler.take();
        let mut statistics = self.statistics.take();
        let prof = profiler.as_ref().filter(|p| p.recording());
        let stats = statistics.as_ref().filter(|s| s.pending());
        self.encode_sim(&mut enc, frame, prof);
        self.encode_shadows(&mut enc, prof, stats);
        let reflection = self.settings.reflection != ReflectionMode::Off;
        if reflection {
            self.encode_reflection(&mut enc, prof, stats);
        }
        self.encode_main(&mut enc, prof, stats);
        self.encode_tonemap(&mut enc, prof, stats);
        let mut ran = vec![ProfiledPass::Main, ProfiledPass::Tonemap];
        ran.extend_from_slice(&ProfiledPass::SHADOWS[..self.layers as usize]);
        if reflection {
            ran.push(ProfiledPass::Reflection);
        }
        if let Some(s) = statistics.as_mut() {
            s.finish_frame(&mut enc, &ran);
        }
        if self.sim_active {
            ran.push(ProfiledPass::Sim);
        }
        if let Some(p) = profiler.as_mut() {
            p.finish_frame(&mut enc, &ran);
        }
        self.profiler = profiler;
        self.statistics = statistics;
        self.submit(enc)
    }

    fn draw_meshes(&self, pass: &mut wgpu::RenderPass<'_>, shadow: bool, with_materials: bool) {
        self.draw_mesh_range(pass, 0..if shadow { 3 } else { 5 }, with_materials);
    }

    fn draw_mesh_range(&self, pass: &mut wgpu::RenderPass<'_>, which: std::ops::Range<usize>, with_materials: bool) {
        for i in which {
            let Some(m) = &self.meshes[i] else { continue };
            if with_materials {
                pass.set_bind_group(3, &self.materials[i], &[]);
            }
            pass.set_vertex_buffer(0, m.vertices.slice(..));
            pass.set_index_buffer(m.indices.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..m.index_count, 0, 0..1);
        }
    }

    /// `pass_index` is the pass's place in `globals`, whose drawn segment counts size the draw calls.
    fn draw_strands(&self, pass: &mut wgpu::RenderPass<'_>, pass_index: usize, guard_only: bool) {
        let (guard, under) = self.drawn[pass_index];
        pass.set_index_buffer(self.strand_indices.buffer.slice(..), wgpu::IndexFormat::Uint16);
        for c in &self.guard_chunks {
            pass.set_bind_group(2, &c.bind, &[]);
            pass.draw_indexed(self.strand_indices.range(guard), 0, 0..c.count.div_ceil(STRAND_BATCH));
        }
        if !guard_only {
            for c in &self.under_chunks {
                pass.set_bind_group(2, &c.bind, &[]);
                pass.draw_indexed(self.strand_indices.range(under), 0, 0..c.count.div_ceil(STRAND_BATCH));
            }
        }
    }

    fn encode_shadows(
        &self,
        enc: &mut wgpu::CommandEncoder,
        profiler: Option<&Profiler>,
        statistics: Option<&StatisticsRecorder>,
    ) {
        for layer in 0..self.layers as usize {
            let id = ProfiledPass::SHADOWS[layer];
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("shadow layer"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.targets.shadow_layer_views[layer],
                    depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Store }),
                    stencil_ops: None,
                }),
                timestamp_writes: profiler.and_then(|p| p.render_writes(id)),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(s) = statistics {
                s.begin(&mut pass, id);
            }
            pass.set_bind_group(0, &self.globals_bg[2 + layer], &[]);
            pass.set_pipeline(&self.pipelines.mesh_shadow);
            self.draw_meshes(&mut pass, true, false);
            // The rim layers hold the meshes only: barbs add next to nothing to a silhouette's own shadow.
            if layer == 0 {
                pass.set_pipeline(&self.pipelines.strand_shadow);
                self.draw_strands(&mut pass, 2, true);
            }
            if statistics.is_some() {
                pass.end_pipeline_statistics_query();
            }
        }
    }

    fn encode_reflection(
        &self,
        enc: &mut wgpu::CommandEncoder,
        profiler: Option<&Profiler>,
        statistics: Option<&StatisticsRecorder>,
    ) {
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("reflection"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.targets.refl_view,
                depth_slice: None,
                resolve_target: None,
                // Alpha 0: nothing is mirrored there, and the floor keeps its own colour.
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.targets.refl_depth_view,
                depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Discard }),
                stencil_ops: None,
            }),
            timestamp_writes: profiler.and_then(|p| p.render_writes(ProfiledPass::Reflection)),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some(s) = statistics {
            s.begin(&mut pass, ProfiledPass::Reflection);
        }
        pass.set_bind_group(0, &self.globals_bg[1], &[]);
        pass.set_bind_group(1, &self.scene_bg_refl, &[]);
        pass.set_pipeline(&self.pipelines.mesh_refl);
        self.draw_meshes(&mut pass, false, true);
        if self.settings.reflection == ReflectionMode::BodyAndFur {
            pass.set_pipeline(&self.pipelines.strand_refl);
            self.draw_strands(&mut pass, 1, true);
        }
        if statistics.is_some() {
            pass.end_pipeline_statistics_query();
        }
    }

    fn encode_main(
        &self,
        enc: &mut wgpu::CommandEncoder,
        profiler: Option<&Profiler>,
        statistics: Option<&StatisticsRecorder>,
    ) {
        let (view, resolve) = match &self.targets.msaa_color_view {
            Some(m) => (m, Some(&self.targets.hdr_view)),
            None => (&self.targets.hdr_view, None),
        };
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("main"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                depth_slice: None,
                resolve_target: resolve,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    // The multisampled image itself is never read again.
                    store: if resolve.is_some() { wgpu::StoreOp::Discard } else { wgpu::StoreOp::Store },
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: &self.targets.depth_view,
                depth_ops: Some(wgpu::Operations { load: wgpu::LoadOp::Clear(1.0), store: wgpu::StoreOp::Discard }),
                stencil_ops: None,
            }),
            timestamp_writes: profiler.and_then(|p| p.render_writes(ProfiledPass::Main)),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some(s) = statistics {
            s.begin(&mut pass, ProfiledPass::Main);
        }
        pass.set_bind_group(0, &self.globals_bg[0], &[]);
        pass.set_bind_group(1, &self.scene_bg_main, &[]);
        pass.set_pipeline(&self.pipelines.backdrop);
        pass.draw(0..3, 0..1);
        // The plumage (mesh 0, material kind 0) alone frays its edges. The solid meshes go first, without
        // alpha-to-coverage.
        pass.set_pipeline(&self.pipelines.mesh_solid);
        self.draw_mesh_range(&mut pass, 1..5, true);
        pass.set_pipeline(&self.pipelines.mesh_main);
        self.draw_mesh_range(&mut pass, 0..1, true);
        if let Some(p) = profiler {
            p.mark(&mut pass, 0);
        }
        pass.set_pipeline(&self.pipelines.strand_main);
        self.draw_strands(&mut pass, 0, false);
        if let Some(p) = profiler {
            p.mark(&mut pass, 1);
        }
        // Last, so that its shader runs only where the animal does not cover it.
        pass.set_pipeline(&self.pipelines.floor);
        pass.draw(0..6, 0..1);
        if let Some(p) = profiler {
            p.mark(&mut pass, 2);
        }
        if statistics.is_some() {
            pass.end_pipeline_statistics_query();
        }
    }

    fn encode_tonemap(
        &self,
        enc: &mut wgpu::CommandEncoder,
        profiler: Option<&Profiler>,
        statistics: Option<&StatisticsRecorder>,
    ) {
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("tonemap"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.targets.output_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: profiler.and_then(|p| p.render_writes(ProfiledPass::Tonemap)),
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if let Some(s) = statistics {
            s.begin(&mut pass, ProfiledPass::Tonemap);
        }
        pass.set_pipeline(&self.pipelines.tonemap);
        pass.set_bind_group(0, &self.tonemap_bg, &[]);
        pass.draw(0..3, 0..1);
        if statistics.is_some() {
            pass.end_pipeline_statistics_query();
        }
    }

    /// Renders `frame` and waits for the GPU to finish it.
    ///
    /// # Errors
    /// Cancellation or device loss while waiting.
    pub fn render_frame_blocking(&mut self, frame: u32, cancel: Option<&CancelToken>) -> Result<(), GpuError> {
        let idx = self.render_frame(frame);
        wait_submission(&self.gpu.device, Some(idx), cancel, Some(&self.gpu.faults))
    }

    /// Reads the most recently completed output back to host memory (tests and screenshots only; the
    /// application previews through [`MooseRenderer::output_texture`] without readback).
    ///
    /// # Errors
    /// Allocation, mapping, cancellation or device-loss errors.
    pub fn read_output(&self, cancel: Option<&CancelToken>) -> Result<RgbaFrame, GpuError> {
        let device = &self.gpu.device;
        let (w, h) = (self.settings.width, self.settings.height);
        let row = align_up(u64::from(w) * 4, 256);
        let size = row * u64::from(h);
        let (staging, err) = with_error_scope(device, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("output readback"),
                size,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        if let Some(e) = err {
            return Err(e);
        }
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("output readback") });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.targets.output,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row as u32),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        let idx = self.submit(enc);
        wait_submission(device, Some(idx), cancel, Some(&self.gpu.faults))?;
        let raw = map_read(device, &staging, size, cancel, Some(&self.gpu.faults))?;
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as usize {
            let s = y * row as usize;
            rgba.extend_from_slice(&raw[s..s + w as usize * 4]);
        }
        Ok(RgbaFrame { width: w, height: h, rgba })
    }

    /// Bytes of GPU memory allocated by this renderer.
    #[must_use]
    pub fn gpu_bytes(&self) -> u64 {
        self.gpu_bytes
    }

    /// Frames per turntable revolution (3600).
    #[must_use]
    pub const fn frames_per_revolution() -> u32 {
        FRAMES_PER_REVOLUTION
    }
}

fn make_layouts(device: &wgpu::Device) -> Layouts {
    use wgpu::ShaderStages as S;
    let vf = S::VERTEX | S::FRAGMENT;
    let globals = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("globals bgl"),
        entries: &[bgl_entry(0, vf, buffer_ty(wgpu::BufferBindingType::Uniform))],
    });
    let tonemap = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("tonemap bgl"),
        entries: &[
            bgl_entry(0, vf, buffer_ty(wgpu::BufferBindingType::Uniform)),
            bgl_entry(
                1,
                S::FRAGMENT,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            ),
        ],
    });
    let scene = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("scene bgl"),
        entries: &[
            // The strands are lit per vertex, which reads the shadow maps there.
            bgl_entry(
                0,
                vf,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Depth,
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
            ),
            bgl_entry(
                1,
                S::FRAGMENT,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            ),
            bgl_entry(2, S::FRAGMENT, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
        ],
    });
    let ro = wgpu::BufferBindingType::Storage { read_only: true };
    let rw = wgpu::BufferBindingType::Storage { read_only: false };
    let strands = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("strands bgl"),
        entries: &[bgl_entry(0, S::VERTEX, buffer_ty(ro)), bgl_entry(1, S::VERTEX, buffer_ty(ro))],
    });
    let material = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("material bgl"),
        entries: &[bgl_entry(0, S::FRAGMENT, buffer_ty(wgpu::BufferBindingType::Uniform))],
    });
    let sim = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("sim bgl"),
        entries: &[
            bgl_entry(0, S::COMPUTE, buffer_ty(wgpu::BufferBindingType::Uniform)),
            bgl_entry(1, S::COMPUTE, buffer_ty(ro)),
            bgl_entry(2, S::COMPUTE, buffer_ty(rw)),
            bgl_entry(3, S::COMPUTE, buffer_ty(rw)),
            bgl_entry(4, S::COMPUTE, buffer_ty(rw)),
        ],
    });
    Layouts { globals, tonemap, scene, strands, material, sim }
}

fn make_pipelines(device: &wgpu::Device, l: &Layouts, msaa: u32) -> Result<Pipelines, GpuError> {
    let strand_src = concat(&[STRAND_REST, &scene_constants_wgsl(), COMMON, STRANDS]);
    let surface_src = concat(&[COMMON, &scene_constants_wgsl(), &floor_occluders_wgsl(), SURFACE]);
    let sim_src = concat(&[STRAND_REST, SIM]);
    let strand_mod = shader_module(device, "moose strands", &strand_src)?;
    let surface_mod = shader_module(device, "moose surfaces", &surface_src)?;
    let sim_mod = shader_module(device, "moose sim", &sim_src)?;

    let layout = |label: &str, groups: &[Option<&wgpu::BindGroupLayout>]| {
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: groups,
            immediate_size: 0,
        })
    };
    let mesh_layout = layout("mesh pl", &[Some(&l.globals), Some(&l.scene), None, Some(&l.material)]);
    let mesh_shadow_layout = layout("mesh shadow pl", &[Some(&l.globals)]);
    let strand_layout = layout("strand pl", &[Some(&l.globals), Some(&l.scene), Some(&l.strands)]);
    let strand_shadow_layout = layout("strand shadow pl", &[Some(&l.globals), None, Some(&l.strands)]);
    let floor_layout = layout("floor pl", &[Some(&l.globals), Some(&l.scene)]);
    let tonemap_layout = layout("tonemap pl", &[Some(&l.tonemap)]);
    let sim_layout = layout("sim pl", &[Some(&l.sim)]);

    let vbuf = wgpu::VertexBufferLayout {
        array_stride: std::mem::size_of::<Vertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &Vertex::ATTRIBUTES,
    };
    let depth = |write: bool, bias: wgpu::DepthBiasState| wgpu::DepthStencilState {
        format: DEPTH_FORMAT,
        depth_write_enabled: Some(write),
        depth_compare: Some(wgpu::CompareFunction::Less),
        stencil: wgpu::StencilState::default(),
        bias,
    };
    let color = |format| [Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })];
    let hdr_target = color(HDR_FORMAT);
    // Mirrored barbs add their colour only: the alpha under them is the meshes' height fade.
    let mirrored_strands =
        [Some(wgpu::ColorTargetState { format: HDR_FORMAT, blend: None, write_mask: wgpu::ColorWrites::COLOR })];
    let out_target = color(OUTPUT_FORMAT);
    let ms = |count: u32, a2c: bool| wgpu::MultisampleState { count, mask: !0, alpha_to_coverage_enabled: a2c };
    let prim = |topology, front, cull| wgpu::PrimitiveState {
        topology,
        strip_index_format: None,
        front_face: front,
        cull_mode: cull,
        ..Default::default()
    };
    let no_bias = wgpu::DepthBiasState::default();
    let shadow_bias = wgpu::DepthBiasState { constant: 2, slope_scale: 2.0, clamp: 0.0 };
    let tri = wgpu::PrimitiveTopology::TriangleList;
    let ccw = wgpu::FrontFace::Ccw;
    let cw = wgpu::FrontFace::Cw;
    let opts = wgpu::PipelineCompilationOptions::default;

    let mesh_pipeline = |label: &str,
                         lay: &wgpu::PipelineLayout,
                         vs: &str,
                         fs: Option<&str>,
                         targets: &[Option<wgpu::ColorTargetState>],
                         front: wgpu::FrontFace,
                         cull: Option<wgpu::Face>,
                         samples: u32,
                         a2c: bool,
                         bias: wgpu::DepthBiasState| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(lay),
            vertex: wgpu::VertexState {
                module: &surface_mod,
                entry_point: Some(vs),
                compilation_options: opts(),
                buffers: &[Some(vbuf.clone())],
            },
            primitive: prim(tri, front, cull),
            depth_stencil: Some(depth(true, bias)),
            // Alpha-to-coverage frays the vanes' edges (see `fs_mesh`); single-sample passes stay opaque.
            multisample: ms(samples, a2c),
            fragment: fs.map(|f| wgpu::FragmentState {
                module: &surface_mod,
                entry_point: Some(f),
                compilation_options: opts(),
                targets,
            }),
            multiview_mask: None,
            cache: None,
        })
    };
    let strand_pipeline = |label: &str,
                           lay: &wgpu::PipelineLayout,
                           vs: &str,
                           fs: Option<&str>,
                           targets: &[Option<wgpu::ColorTargetState>],
                           samples: u32,
                           a2c: bool,
                           bias: wgpu::DepthBiasState| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(lay),
            vertex: wgpu::VertexState {
                module: &strand_mod,
                entry_point: Some(vs),
                compilation_options: opts(),
                buffers: &[],
            },
            primitive: prim(tri, ccw, None),
            depth_stencil: Some(depth(true, bias)),
            multisample: ms(samples, a2c),
            fragment: fs.map(|f| wgpu::FragmentState {
                module: &strand_mod,
                entry_point: Some(f),
                compilation_options: opts(),
                targets,
            }),
            multiview_mask: None,
            cache: None,
        })
    };

    let mesh_main = mesh_pipeline(
        "mesh main",
        &mesh_layout,
        "vs_mesh",
        Some("fs_mesh"),
        &hdr_target,
        ccw,
        Some(wgpu::Face::Back),
        msaa,
        msaa > 1,
        no_bias,
    );
    let mesh_solid = mesh_pipeline(
        "mesh solid",
        &mesh_layout,
        "vs_mesh",
        Some("fs_mesh"),
        &hdr_target,
        ccw,
        Some(wgpu::Face::Back),
        msaa,
        false,
        no_bias,
    );
    let mesh_refl = mesh_pipeline(
        "mesh reflection",
        &mesh_layout,
        "vs_mesh",
        Some("fs_mesh"),
        &hdr_target,
        cw,
        Some(wgpu::Face::Back),
        1,
        false,
        no_bias,
    );
    let mesh_shadow = mesh_pipeline(
        "mesh shadow",
        &mesh_shadow_layout,
        "vs_mesh_shadow",
        None,
        &[],
        ccw,
        None,
        1,
        false,
        shadow_bias,
    );
    let backdrop = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("backdrop"),
        layout: Some(&floor_layout),
        vertex: wgpu::VertexState {
            module: &surface_mod,
            entry_point: Some("vs_fullscreen"),
            compilation_options: opts(),
            buffers: &[],
        },
        primitive: prim(tri, ccw, None),
        depth_stencil: Some(wgpu::DepthStencilState {
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Always),
            ..depth(false, no_bias)
        }),
        multisample: ms(msaa, false),
        fragment: Some(wgpu::FragmentState {
            module: &surface_mod,
            entry_point: Some("fs_backdrop"),
            compilation_options: opts(),
            targets: &hdr_target,
        }),
        multiview_mask: None,
        cache: None,
    });
    let floor = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("floor"),
        layout: Some(&floor_layout),
        vertex: wgpu::VertexState {
            module: &surface_mod,
            entry_point: Some("vs_floor"),
            compilation_options: opts(),
            buffers: &[],
        },
        primitive: prim(tri, ccw, None),
        depth_stencil: Some(depth(true, no_bias)),
        multisample: ms(msaa, false),
        fragment: Some(wgpu::FragmentState {
            module: &surface_mod,
            entry_point: Some("fs_floor"),
            compilation_options: opts(),
            targets: &hdr_target,
        }),
        multiview_mask: None,
        cache: None,
    });
    let strand_fs = if msaa > 1 { "fs_strand_cov" } else { "fs_strand_dither" };
    let strand_main = strand_pipeline(
        "strand main",
        &strand_layout,
        "vs_strand",
        Some(strand_fs),
        &hdr_target,
        msaa,
        msaa > 1,
        no_bias,
    );
    let strand_refl = strand_pipeline(
        "strand reflection",
        &strand_layout,
        "vs_strand",
        Some("fs_strand_dither"),
        &mirrored_strands,
        1,
        false,
        no_bias,
    );
    let strand_shadow =
        strand_pipeline("strand shadow", &strand_shadow_layout, "vs_strand_shadow", None, &[], 1, false, shadow_bias);
    let tonemap = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("tonemap"),
        layout: Some(&tonemap_layout),
        vertex: wgpu::VertexState {
            module: &surface_mod,
            entry_point: Some("vs_fullscreen"),
            compilation_options: opts(),
            buffers: &[],
        },
        primitive: prim(tri, ccw, None),
        depth_stencil: None,
        multisample: ms(1, false),
        fragment: Some(wgpu::FragmentState {
            module: &surface_mod,
            entry_point: Some("fs_tonemap"),
            compilation_options: opts(),
            targets: &out_target,
        }),
        multiview_mask: None,
        cache: None,
    });
    let sim = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("fur sim"),
        layout: Some(&sim_layout),
        module: &sim_mod,
        entry_point: Some("sim_main"),
        compilation_options: opts(),
        cache: None,
    });
    Ok(Pipelines {
        mesh_main,
        mesh_solid,
        mesh_refl,
        mesh_shadow,
        backdrop,
        floor,
        strand_main,
        strand_refl,
        strand_shadow,
        tonemap,
        sim,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moose::coat::{DensityPreset, plume_scale};

    #[test]
    fn a_batch_of_strands_has_its_own_triangles_for_every_segment_count() {
        let max = DensityPreset::Extreme.segments();
        let (indices, ranges) = strand_indices(max);
        assert_eq!(ranges.len() as u32, max - 1);
        for (segments, range) in (2..).zip(&ranges) {
            let list = &indices[range.start as usize..range.end as usize];
            assert_eq!(list.len() as u32, STRAND_BATCH * segments * 6);
            // Each strand stays within its own vertices, and uses all of them: two per row.
            for (strand, own) in list.chunks(segments as usize * 6).enumerate() {
                let first = strand as u32 * STRAND_STRIDE;
                let mut used: Vec<u32> = own.iter().map(|&i| u32::from(i)).collect();
                used.sort_unstable();
                used.dedup();
                assert_eq!(used, (first..first + 2 * (segments + 1)).collect::<Vec<_>>());
            }
        }
        const { assert!(2 * (12 + 1) <= STRAND_STRIDE) };
        assert_eq!(max, 12);
    }

    /// The plumage's sizes reach the shaders from here: the generated `plume_scale` has to be the CPU's.
    #[test]
    fn the_shaders_scale_plumes_as_the_coat_generator_does() {
        let wgsl = scene_constants_wgsl();
        let body = wgsl.split("return clamp(half_width / ").nth(1).expect("plume_scale");
        let body = &body[..body.find(')').expect("end of the call")];
        let numbers: Vec<f32> = body.split(", ").map(|n| n.parse().expect("a number")).collect();
        for half_width in [0.0, 0.004, 0.016, 0.02, 0.032, 0.09] {
            let shader = (half_width / numbers[0]).clamp(numbers[1], numbers[2]);
            assert_eq!(shader, plume_scale(half_width), "{half_width}");
        }
        for name in
            ["PLUME_WIDTH_UNIT", "BARB_SPACING", "CLUMP_PHASE", "FRAY", "FRAY_LIMIT", "BARB_WOBBLE", "CLUMP_WOBBLE"]
        {
            assert!(wgsl.contains(&format!("const {name}: f32 = ")), "{name}");
        }
        let surface = include_str!("../../shaders/surface.wgsl");
        assert!(surface.contains("let scale = plume_scale(half_width);"));
        assert!(!surface.contains("fn plume_scale("), "one definition");
    }
}
