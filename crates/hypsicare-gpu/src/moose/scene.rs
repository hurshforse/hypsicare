//! Fixed studio scene of the concept (section 8): camera, the five area lights, shadow projections and
//! the uniform block shared by all Hypsi Bench shaders (`common.wgsl::Globals`).

use super::coat::plush_width;
use super::settings::{LightingQuality, QualitySettings, ReflectionMode};
use super::view::{BASE_PITCH, ViewOffset, wrap_pi};
use glam::{Mat4, Vec3};

/// Right-handed perspective projection with depth range 0..1 (wgpu clip space).
fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> Mat4 {
    glam::camera::rh::proj::directx::perspective(fov_y, aspect, near, far)
}

/// Right-handed look-at view matrix.
fn look_at(eye: Vec3, centre: Vec3, up: Vec3) -> Mat4 {
    glam::camera::rh::view::look_at_mat4(eye, centre, up)
}

/// Frames in one turntable revolution (1 rpm at 60 Hz).
pub const FRAMES_PER_REVOLUTION: u32 = 3600;
/// Revision of the Hypsi Bench scene, saved with every result so that results drawn with different scenes are
/// not compared. Raise it with any change that makes frame rates differ for a reason other than the machine:
/// the model, coat or feathers, camera, lights, shaders, simulation, render passes (optimisations included)
/// or what a preset selects.
pub const SCENE_REVISION: u32 = 4;
/// Fixed simulation step.
pub const SIM_DT: f32 = 1.0 / 60.0;
/// Camera position.
pub const CAMERA_EYE: Vec3 = Vec3::new(0.0, 1.45, 6.6);
/// Camera target.
pub const CAMERA_TARGET: Vec3 = Vec3::new(0.0, 1.28, 0.0);
/// Camera vertical field of view in degrees.
pub const CAMERA_FOV_DEG: f32 = 30.5;
/// A strand is not drawn when the cosine between its vane's normal and the direction to the pass's eye is below
/// this (about 127 degrees, which keeps the fringe around the silhouette). Guard barbs of free quills are exempt.
pub const FACING_THRESHOLD: f32 = -0.6;
/// The looser limit (about 154 degrees) for plush, and for barbs rooted near the edge of their vane (|x| above
/// [`EDGE_ROOT`]): both reach past their feather, so one seen from behind still shows them as its fringe.
/// Without it, 4K pictures lose a bright rim on the hanging feathers.
pub const EDGE_FACING: f32 = -0.9;
/// See [`EDGE_FACING`].
pub const EDGE_ROOT: f32 = 0.8;
/// The stricter limit (about 117 degrees) for the other barbs of contour feathers that melt into their neighbours
/// (a merge value above [`MERGED_FROM`]): their outline is the body's, so they need no fringe from behind.
pub const MERGED_FACING: f32 = -0.45;
/// See [`MERGED_FACING`].
pub const MERGED_FROM: f32 = 0.58;
/// Fixed exposure applied before the filmic curve. It belongs together with `film` and `studio` in
/// `common.wgsl`: the backdrop goes through the same curve as the animal.
pub const EXPOSURE: f32 = 0.88;
/// Height above the floor at which the reflection has faded to nothing.
pub const REFLECTION_FADE_HEIGHT: f32 = 1.6;
/// Radius of the sphere around the turntable the shadow maps must cover.
const SHADOW_RADIUS: f32 = 2.6;
/// Centre of that sphere.
const SHADOW_CENTRE: Vec3 = Vec3::new(0.0, 1.2, 0.0);
/// Near plane shared by all shadow projections.
pub const SHADOW_NEAR: f32 = 1.5;
/// Far plane shared by all shadow projections.
pub const SHADOW_FAR: f32 = 10.0;

/// One of the five fixed lights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StudioLight {
    /// Position in metres.
    pub pos: Vec3,
    /// Point the light aims at.
    pub target: Vec3,
    /// Linear RGB radiance scale (already multiplied by the role's intensity relative to the key).
    pub color: Vec3,
    /// Half width and half height of the emitting rectangle (m).
    pub half_size: (f32, f32),
    /// Outer cone half angle in degrees.
    pub outer_deg: f32,
    /// Inner cone half angle in degrees.
    pub inner_deg: f32,
}

/// Radiance of the key light; every other light is a fraction of it (concept table).
pub const KEY_INTENSITY: f32 = 2.2;

/// The five lights, in shader order: key, fill, rim L, rim R, top.
#[must_use]
pub fn studio_lights() -> [StudioLight; 5] {
    let k = KEY_INTENSITY;
    // 5200 K warm white, cool fill, neutral-cool and neutral-warm rims.
    let key_c = Vec3::new(1.0, 0.86, 0.69);
    let fill_c = Vec3::new(0.72, 0.82, 1.0);
    let rim_l_c = Vec3::new(0.88, 0.95, 1.0);
    let rim_r_c = Vec3::new(1.0, 0.94, 0.86);
    let top_c = Vec3::new(1.0, 0.95, 0.88);
    [
        StudioLight {
            pos: Vec3::new(3.2, 3.6, 3.4),
            target: Vec3::new(0.2, 1.3, 0.0),
            color: key_c * k,
            half_size: (0.7, 0.9),
            outer_deg: 52.0,
            inner_deg: 36.0,
        },
        StudioLight {
            pos: Vec3::new(-2.6, 1.6, 4.0),
            target: Vec3::new(0.0, 1.3, 0.0),
            color: fill_c * (k * 0.12),
            half_size: (0.6, 0.6),
            outer_deg: 38.0,
            inner_deg: 26.0,
        },
        StudioLight {
            pos: Vec3::new(-3.4, 3.0, -3.6),
            target: Vec3::new(0.0, 1.4, 0.0),
            color: rim_l_c * (k * 1.4),
            half_size: (0.12, 1.0),
            outer_deg: 25.0,
            inner_deg: 17.0,
        },
        StudioLight {
            pos: Vec3::new(3.6, 2.6, -3.2),
            target: Vec3::new(0.0, 1.4, 0.0),
            color: rim_r_c * (k * 1.1),
            half_size: (0.12, 1.0),
            outer_deg: 25.0,
            inner_deg: 17.0,
        },
        StudioLight {
            pos: Vec3::new(0.0, 5.2, -0.4),
            target: Vec3::new(0.0, 1.2, 0.0),
            color: top_c * (k * 0.6),
            half_size: (0.3, 0.3),
            outer_deg: 28.0,
            inner_deg: 18.0,
        },
    ]
}

/// A camera other than the fixed benchmark camera.
///
/// **Review only**: it exists so art review can take close-ups (see `examples/render_still.rs`). It is not
/// part of [`crate::moose::settings::QualitySettings`], so no benchmark preset, saved config or stress run can
/// carry one: the benchmark camera is always the constants above. Only
/// [`crate::moose::render::MooseRenderer::set_review_camera`] installs it, and shadow maps ignore it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReviewCamera {
    /// Eye position (m).
    pub eye: Vec3,
    /// Point looked at (m).
    pub target: Vec3,
    /// Vertical field of view in degrees (clamped to 3..=120 when used).
    pub fov_deg: f32,
}

impl ReviewCamera {
    fn fov_rad(&self) -> f32 {
        self.fov_deg.clamp(3.0, 120.0).to_radians()
    }
}

/// View-projection of an arbitrary camera at the given aspect ratio.
fn view_proj_of(eye: Vec3, target: Vec3, fov_rad: f32, near: f32, width: u32, height: u32) -> Mat4 {
    let aspect = width.max(1) as f32 / height.max(1) as f32;
    let proj = perspective(fov_rad, aspect, near, 20.0);
    // A camera looking straight up or down would make the look-at degenerate.
    let dir = (target - eye).normalize_or_zero();
    let up = if dir.dot(Vec3::Y).abs() > 0.999 { Vec3::Z } else { Vec3::Y };
    proj * look_at(eye, target, up)
}

/// View-projection of the fixed camera.
#[must_use]
pub fn camera_view_proj(width: u32, height: u32) -> Mat4 {
    view_proj_of(CAMERA_EYE, CAMERA_TARGET, CAMERA_FOV_DEG.to_radians(), 1.0, width, height)
}

/// `tan(fov_y / 2)` of the camera.
#[must_use]
pub fn camera_tan_half_fov() -> f32 {
    (CAMERA_FOV_DEG.to_radians() * 0.5).tan()
}

/// Eye, target and vertical field of view (rad) of the user's view: the fixed camera orbiting its target in
/// pitch, moved in its own picture plane, with the zoom narrowing the field of view. It never moves closer, so
/// nothing crosses the near plane.
#[must_use]
pub fn view_camera(v: &ViewOffset) -> (Vec3, Vec3, f32) {
    let v = v.limited();
    let distance = (CAMERA_EYE - CAMERA_TARGET).length();
    let p = BASE_PITCH + v.pitch;
    let (back, up) = (Vec3::new(0.0, p.sin(), p.cos()), Vec3::new(0.0, p.cos(), -p.sin()));
    let target = CAMERA_TARGET + Vec3::X * v.pan[0] + up * v.pan[1];
    (target + back * distance, target, 2.0 * (camera_tan_half_fov() * (-v.zoom).exp2()).atan())
}

/// Vertical scale of the floor's mirror image relative to a true mirror (1.0).
///
/// A true planar reflection never shows the belly: the fixed camera (eye at 1.45 m, 6.6 m back) sees the floor
/// only out to 1.54 m in front of the turntable centre, and a point `h` metres above the floor reflects to
/// `6.6 h / (1.45 + h)` metres in front of it, so only the lowest 0.43 m of the animal (the legs) could ever
/// appear. Foreshortening the mirror image to 40 % of its true height lets the belly's dim reflection land at
/// about 1.2 m, inside the frame, while hooves keep touching their reflections (the floor contact point is
/// unchanged). This is a deliberate stylisation (art direction note 6: the belly's dim reflection should be visible).
pub const REFLECTION_SQUASH: f32 = 0.4;

/// Height of the studio floor (m). The model's soles are 21 mm and its lowest claw tips 15 mm above the origin,
/// so the floor lies here: the soles stand on it and the claws dig in slightly.
pub const FLOOR_Y: f32 = 0.02;

/// Reflection about the floor plane `y = FLOOR_Y`, foreshortened by [`REFLECTION_SQUASH`].
#[must_use]
pub fn floor_mirror() -> Mat4 {
    Mat4::from_translation(Vec3::Y * (FLOOR_Y * (1.0 + REFLECTION_SQUASH)))
        * Mat4::from_scale(Vec3::new(1.0, -REFLECTION_SQUASH, 1.0))
}

/// Shadow-map view-projection of a light, covering the sphere around the turntable.
#[must_use]
pub fn light_view_proj(l: &StudioLight) -> (Mat4, f32) {
    let dir = (SHADOW_CENTRE - l.pos).normalize();
    let up = if dir.dot(Vec3::Y).abs() > 0.95 { Vec3::Z } else { Vec3::Y };
    let dist = (SHADOW_CENTRE - l.pos).length();
    let fov = 2.0 * (SHADOW_RADIUS / dist).atan();
    let view = look_at(l.pos, SHADOW_CENTRE, up);
    let proj = perspective(fov, 1.0, SHADOW_NEAR, SHADOW_FAR);
    (proj * view, (fov * 0.5).tan())
}

/// Index of the light each shadow layer belongs to: key, rim L, rim R.
pub const SHADOW_LIGHTS: [usize; 3] = [0, 2, 3];

/// WGSL `Light`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct LightU {
    /// Position, half width.
    pub pos: [f32; 4],
    /// Radiance, half height.
    pub color: [f32; 4],
    /// Axis, cos(outer).
    pub axis: [f32; 4],
    /// Rectangle right vector, cos(inner).
    pub right: [f32; 4],
}

/// WGSL `Globals` (688 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GlobalsU {
    /// View-projection of the pass.
    pub view_proj: [f32; 16],
    /// Eye position, `tan(fov / 2)`.
    pub cam_pos: [f32; 4],
    /// Shadow layer view-projections.
    pub light_vp: [[f32; 16]; 3],
    /// The five lights.
    pub lights: [LightU; 5],
    /// Shadow map size, depth bias (m), near, far.
    pub shadow_params: [f32; 4],
    /// Time (s), turntable angle (rad), facing threshold of the strands, lighting quality.
    pub frame: [f32; 4],
    /// Target width, height, 1/width, 1/height.
    pub screen: [f32; 4],
    /// Shadow layer mask (bit 31: reflection available), sim mask, alpha-to-coverage, guide segments.
    pub flags: [u32; 4],
    /// Drawn guard and underfur segments ([`drawn_segments`]), pixel footprint (px), alpha floor.
    pub strand: [f32; 4],
    /// Exposure, reflection fade height; z and w are unused (kept for the 688-byte layout).
    pub misc: [f32; 4],
}

/// Which pass a [`GlobalsU`] is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassKind {
    /// The camera pass into the HDR target.
    Main,
    /// The mirrored half-resolution reflection pass.
    Reflection,
    /// A shadow layer (0 key, 1 rim L, 2 rim R).
    Shadow(usize),
}

/// Per-frame inputs of [`build_globals`].
#[derive(Debug, Clone, Copy)]
pub struct FrameInputs {
    /// Frame number (drives the turntable and the air).
    pub frame: u32,
    /// Strand segments of the density preset.
    pub segments: u32,
    /// Bit 0: guard strands are simulated; bit 1: underfur follows.
    pub sim_mask: u32,
    /// Alpha-to-coverage is available in the main pass.
    pub alpha_to_coverage: bool,
    /// Review-only camera override; `None` (always, in a benchmark) uses the fixed camera.
    pub camera: Option<ReviewCamera>,
    /// The user's view; `None` (an untouched run) draws the fixed benchmark view. A review camera wins over it.
    pub view: Option<ViewOffset>,
}

/// Turntable angle in radians of a frame.
#[must_use]
pub fn turntable_angle(frame: u32) -> f32 {
    (f64::from(frame % FRAMES_PER_REVOLUTION) / f64::from(FRAMES_PER_REVOLUTION) * std::f64::consts::TAU) as f32
}

/// Simulation/air clock of a frame in seconds (wraps after an hour so f32 precision never degrades).
#[must_use]
pub fn frame_time(frame: u32) -> f32 {
    (frame % 216_000) as f32 * SIM_DT
}

/// Depth bias of the shadow lookups in metres: 12.7 mm at 1024 texels, 3.2 mm at 4096. Feather layers sit
/// 2 to 30 mm apart, so a larger bias would remove the shadows between them.
fn shadow_bias(map_size: f32) -> f32 {
    (0.0127 * 1024.0 / map_size).clamp(0.0032, 0.0127)
}

/// Drawn segments of a guard and of an underfur barb where a pixel covers `px_m` metres: about 7 and 5 pixels
/// to a segment of the longest strand, at least 2 and at most `max`, the simulated segments of the density.
#[must_use]
pub fn raster_segments(px_m: f32, max: u32) -> (u32, u32) {
    let max = max.max(2);
    let n = |len: f32, step: f32| ((len / px_m / step).ceil() as u32).clamp(2, max);
    (n(0.044, 7.0), n(0.0242, 5.0))
}

/// Eye, target, vertical field of view (rad) and near plane of a frame's camera.
fn frame_camera(f: &FrameInputs) -> (Vec3, Vec3, f32, f32) {
    match (&f.camera, &f.view) {
        (Some(c), _) => (c.eye, c.target, c.fov_rad(), 0.3),
        (None, Some(v)) => {
            let (eye, target, fov) = view_camera(v);
            (eye, target, fov, 1.0)
        }
        (None, None) => (CAMERA_EYE, CAMERA_TARGET, CAMERA_FOV_DEG.to_radians(), 1.0),
    }
}

/// The drawn segment counts `(guard, underfur)` of a pass. [`build_globals`] puts them in the uniforms and the
/// renderer sizes its draw calls by them. The shadow maps and the blurred reflection need only 2; the main pass
/// follows the live field of view, so that zoomed barbs stay smooth.
#[must_use]
pub fn drawn_segments(s: &QualitySettings, f: &FrameInputs, pass: PassKind) -> (u32, u32) {
    match pass {
        PassKind::Main => {
            let (eye, target, fov, _) = frame_camera(f);
            let px_m = (eye - target).length() * 2.0 * (fov * 0.5).tan() / s.height.max(1) as f32;
            raster_segments(px_m, f.segments)
        }
        PassKind::Reflection | PassKind::Shadow(_) => (2, 2),
    }
}

/// The drawn `(guard, underfur)` segments of the main pass in the fixed benchmark view.
#[must_use]
pub fn benchmark_segments(s: &QualitySettings) -> (u32, u32) {
    let inputs = FrameInputs {
        frame: 0,
        segments: s.density.segments(),
        sim_mask: 0,
        alpha_to_coverage: false,
        camera: None,
        view: None,
    };
    drawn_segments(s, &inputs, PassKind::Main)
}

/// Builds the uniform block of a pass.
#[must_use]
pub fn build_globals(s: &QualitySettings, f: &FrameInputs, pass: PassKind) -> GlobalsU {
    let lights = studio_lights();
    let mut lu = [LightU { pos: [0.0; 4], color: [0.0; 4], axis: [0.0; 4], right: [0.0; 4] }; 5];
    for (i, l) in lights.iter().enumerate() {
        let axis = (l.target - l.pos).normalize();
        let up_ref = if axis.dot(Vec3::Y).abs() > 0.95 { Vec3::X } else { Vec3::Y };
        let right = axis.cross(up_ref).normalize();
        lu[i] = LightU {
            pos: [l.pos.x, l.pos.y, l.pos.z, l.half_size.0],
            color: [l.color.x, l.color.y, l.color.z, l.half_size.1],
            axis: [axis.x, axis.y, axis.z, l.outer_deg.to_radians().cos()],
            right: [right.x, right.y, right.z, l.inner_deg.to_radians().cos()],
        };
    }
    let layers = if s.shadows.key_and_rims { 3 } else { 1 };
    let mut light_vp = [[0.0f32; 16]; 3];
    let mut light_tan = [1.0f32; 3];
    for (layer, vp) in light_vp.iter_mut().enumerate().take(layers) {
        let (m, t) = light_view_proj(&lights[SHADOW_LIGHTS[layer]]);
        *vp = m.to_cols_array();
        light_tan[layer] = t;
    }
    let shadow_size = s.shadows.resolution as f32;
    let (w, h) = (s.width as f32, s.height as f32);
    let (eye, target, fov, near) = frame_camera(f);
    // The user's turn of the model adds to the turntable in every pass, so picture, reflection and shadows
    // agree. The simulation works in the body frame and never sees it.
    let angle = match &f.view {
        Some(v) => turntable_angle(f.frame) + wrap_pi(v.yaw),
        None => turntable_angle(f.frame),
    };
    let cam_vp = view_proj_of(eye, target, fov, near, s.width, s.height);
    // Zoomed in, single fringe barbs are large enough to be missed, or to come and go while the model turns:
    // the main pass then draws every facing.
    let zoomed = pass == PassKind::Main && fov < CAMERA_FOV_DEG.to_radians() * 0.999;
    let facing = if zoomed { -2.0 } else { FACING_THRESHOLD };
    let tan_half = (fov * 0.5).tan();
    let quality = match s.lighting {
        LightingQuality::Basic => 0.0,
        LightingQuality::Standard => 1.0,
        LightingQuality::High => 2.0,
    };
    let mask = (1u32 << layers) - 1;
    let reflection_on = s.reflection != ReflectionMode::Off;
    let main_mask = mask | if reflection_on { 0x8000_0000 } else { 0 };
    let (guard_segments, under_segments) = drawn_segments(s, f, pass);
    let mut g = GlobalsU {
        view_proj: cam_vp.to_cols_array(),
        cam_pos: [eye.x, eye.y, eye.z, tan_half],
        light_vp,
        lights: lu,
        shadow_params: [shadow_size, shadow_bias(shadow_size), SHADOW_NEAR, SHADOW_FAR],
        frame: [frame_time(f.frame), angle, facing, quality],
        screen: [w, h, 1.0 / w, 1.0 / h],
        flags: [main_mask, f.sim_mask, u32::from(f.alpha_to_coverage), f.segments],
        strand: [0.0, 0.0, 1.0, 0.35],
        misc: [EXPOSURE, 0.0, plush_width(s.total_strands()), 0.0],
    };
    g.strand[0] = guard_segments as f32;
    g.strand[1] = under_segments as f32;
    match pass {
        PassKind::Main => {}
        PassKind::Reflection => {
            let m = floor_mirror();
            g.view_proj = (cam_vp * m).to_cols_array();
            g.cam_pos = [eye.x, 2.0 * FLOOR_Y - eye.y, eye.z, tan_half];
            let (rw, rh) = ((s.width / 2).max(1) as f32, (s.height / 2).max(1) as f32);
            g.screen = [rw, rh, 1.0 / rw, 1.0 / rh];
            g.flags[0] = mask;
            g.flags[2] = 0;
            g.misc[1] = REFLECTION_FADE_HEIGHT;
        }
        PassKind::Shadow(layer) => {
            let l = layer.min(2);
            let light = &lights[SHADOW_LIGHTS[l]];
            g.view_proj = light_vp[l];
            g.cam_pos = [light.pos.x, light.pos.y, light.pos.z, light_tan[l]];
            g.screen = [shadow_size, shadow_size, 1.0 / shadow_size, 1.0 / shadow_size];
            g.flags[2] = 0;
            g.strand[2] = 1.5;
            g.strand[3] = 1.0;
        }
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globals_layout_matches_wgsl() {
        assert_eq!(std::mem::size_of::<GlobalsU>(), 688);
        assert_eq!(std::mem::size_of::<LightU>(), 64);
    }

    #[test]
    fn turntable_makes_one_revolution_per_3600_frames() {
        assert_eq!(turntable_angle(0), 0.0);
        assert!((turntable_angle(900) - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert_eq!(turntable_angle(3600), 0.0);
    }

    #[test]
    fn light_ratios_follow_the_concept() {
        let l = studio_lights();
        // Each tint peaks at 1.0 in its brightest channel, so that channel carries the role's intensity.
        let lum = |c: Vec3| c.max_element();
        let key = lum(l[0].color);
        assert!((lum(l[1].color) / key - 0.12).abs() < 0.02);
        assert!((lum(l[2].color) / key - 1.4).abs() < 0.1);
        assert!((lum(l[3].color) / key - 1.1).abs() < 0.1);
        assert!((lum(l[4].color) / key - 0.6).abs() < 0.05);
    }

    #[test]
    fn shadow_projection_contains_the_turntable() {
        for l in studio_lights() {
            let (vp, _) = light_view_proj(&l);
            for p in [
                Vec3::new(2.1, 1.4, 0.0),
                Vec3::new(-1.4, 1.5, 0.0),
                Vec3::new(1.2, 2.5, 0.9),
                Vec3::new(0.0, 0.0, 0.0),
            ] {
                let c = vp * p.extend(1.0);
                let n = c.truncate() / c.w;
                assert!(n.x.abs() <= 1.0 && n.y.abs() <= 1.0 && (0.0..=1.0).contains(&n.z), "{p:?} -> {n:?}");
            }
        }
    }

    #[test]
    fn camera_frames_the_animal() {
        let vp = camera_view_proj(1920, 1080);
        for p in
            [Vec3::new(2.1, 1.4, 0.0), Vec3::new(-1.4, 1.5, 0.0), Vec3::new(0.0, 0.0, 0.0), Vec3::new(1.3, 2.55, 0.0)]
        {
            let c = vp * p.extend(1.0);
            let n = c.truncate() / c.w;
            assert!(n.x.abs() < 1.0 && n.y.abs() < 1.0, "{p:?} -> {n:?}");
        }
    }

    // CPU mirrors of `film` and `studio` in `common.wgsl`; `the_mirrors_match_the_shader` keeps them honest.
    const CENTRE: Vec3 = Vec3::new(0.52, 0.47, 0.0);
    const BASE: Vec3 = Vec3::new(0.0, 0.01188, 0.06265);
    const POOL: Vec3 = Vec3::new(0.00287, 0.07073, 0.08832);

    fn film(x: Vec3) -> Vec3 {
        let x = x.max(Vec3::ZERO);
        let pk = x.max_element().max(1e-6);
        let t = pk * pk * 1.03 / (pk + 0.03);
        let (n, g) = if t < 0.55 {
            (t, 0.0)
        } else {
            let n = 1.0 - 0.2025 / (t - 0.10);
            (n, 1.0 - 1.0 / (0.35 * (t - n) + 1.0))
        };
        (x * (n / pk)).lerp(Vec3::splat(n), g)
    }

    fn studio(u: f32, v: f32) -> Vec3 {
        let d = glam::Vec2::new((u - CENTRE.x) * 1.42, (v - CENTRE.y) * 1.1);
        BASE + POOL * (-7.0 * d.length_squared()).exp()
    }

    fn srgb255(c: f32) -> f32 {
        255.0 * if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
    }

    #[test]
    fn the_mirrors_match_the_shader() {
        let wgsl = include_str!("../../shaders/common.wgsl");
        for literal in [
            "vec2<f32>(0.52, 0.47)) * vec2<f32>(1.42, 1.1)",
            "vec3<f32>(0.0, 0.01188, 0.06265) + vec3<f32>(0.00287, 0.07073, 0.08832) * exp(-7.0 * dot(d, d))",
            "let t = pk * pk * 1.03 / (pk + 0.03);",
            "if (t >= 0.55)",
            "n = 1.0 - 0.2025 / (t - 0.10);",
            "g = 1.0 - 1.0 / (0.35 * (t - n) + 1.0);",
        ] {
            assert!(wgsl.contains(literal), "{literal}");
        }
    }

    #[test]
    fn the_film_curve_is_monotonic_bounded_and_keeps_hue() {
        for colour in [Vec3::ONE, Vec3::new(1.0, 0.6, 0.1), Vec3::new(0.02, 0.45, 0.27), Vec3::new(0.0, 0.2, 1.0)] {
            let mut last = 0.0;
            for i in 0..4000 {
                let x = colour * (i as f32 * 0.005);
                let y = film(x);
                assert!(y.min_element() >= 0.0 && y.max_element() <= 1.0, "{x} -> {y}");
                assert!(y.max_element() >= last - 1e-6, "{x} -> {y} after {last}");
                last = y.max_element();
                // Below the shoulder the channels keep their ratios.
                let pk = x.max_element();
                if pk > 0.0 && pk * pk * 1.03 / (pk + 0.03) < 0.55 {
                    assert!((y / y.max_element() - x / pk).abs().max_element() < 1e-4, "{x} -> {y}");
                }
            }
        }
    }

    #[test]
    fn the_backdrop_reaches_the_screen_in_the_studio_colours() {
        for (uv, want) in [((0.0, 0.0), [0.0, 20.0, 54.0]), ((0.52, 0.47), [7.0, 70.0, 94.0])] {
            let got = film(studio(uv.0, uv.1) * EXPOSURE);
            for (g, w) in got.to_array().into_iter().zip(want) {
                assert!((srgb255(g) - w).abs() <= 1.0, "{uv:?}: {} instead of {w}", srgb255(g));
            }
        }
    }

    #[test]
    fn drawn_segments_follow_the_size_of_a_pixel() {
        use super::super::settings::BenchPreset;
        let inputs = |s: &QualitySettings, view| FrameInputs {
            frame: 0,
            segments: s.density.segments(),
            sim_mask: 0,
            alpha_to_coverage: true,
            camera: None,
            view,
        };
        let want = [(2, 2), (2, 2), (3, 2), (4, 3), (8, 6)];
        for (preset, want) in BenchPreset::ALL.into_iter().zip(want) {
            let s = preset.settings();
            let f = inputs(&s, None);
            assert_eq!(drawn_segments(&s, &f, PassKind::Main), want, "{preset:?}");
            for pass in [PassKind::Reflection, PassKind::Shadow(0), PassKind::Shadow(2)] {
                assert_eq!(drawn_segments(&s, &f, pass), (2, 2));
            }
            let g = build_globals(&s, &f, PassKind::Main);
            assert_eq!((g.strand[0], g.strand[1]), (want.0 as f32, want.1 as f32));
            // Zoomed all the way in, barbs get more segments, never more than are simulated.
            let zoom = Some(ViewOffset { zoom: f32::MAX, ..ViewOffset::default() }.limited());
            let near = drawn_segments(&s, &inputs(&s, zoom), PassKind::Main);
            assert!(near.0 > want.0 && near.1 >= want.1 && near.0 <= s.density.segments(), "{preset:?} {near:?}");
        }
        assert_eq!(raster_segments(1.0, 12), (2, 2));
        assert_eq!(raster_segments(1e-6, 12), (12, 12));
    }

    #[test]
    fn shadow_bias_shrinks_with_the_map() {
        assert_eq!(shadow_bias(512.0), 0.0127);
        assert_eq!(shadow_bias(1024.0), 0.0127);
        assert!((shadow_bias(2048.0) - 0.00635).abs() < 1e-6);
        assert_eq!(shadow_bias(4096.0), 0.0032);
    }
}
