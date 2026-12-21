//! Fixed studio scene of the concept (section 8): camera, the five area lights, shadow projections and
//! the uniform block shared by all Moose Bench shaders (`common.wgsl::Globals`).

use super::settings::{LightingQuality, QualitySettings, ReflectionMode};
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
/// Fixed simulation step.
pub const SIM_DT: f32 = 1.0 / 60.0;
/// Camera position.
pub const CAMERA_EYE: Vec3 = Vec3::new(0.0, 1.45, 6.6);
/// Camera target.
pub const CAMERA_TARGET: Vec3 = Vec3::new(0.0, 1.22, 0.0);
/// Camera vertical field of view in degrees.
pub const CAMERA_FOV_DEG: f32 = 28.0;
/// Fixed exposure applied before the filmic tonemap: 2/3 of a stop below unity (art direction note 3), so
/// the dark coat sits dark and the key light picks out strand highlights.
pub const EXPOSURE: f32 = 0.63;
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

/// Vertical scale of the floor's mirror image relative to a true mirror (1.0).
///
/// A true planar reflection never shows the belly: the fixed camera (eye at 1.45 m, 6.6 m back) sees the floor
/// only out to 1.54 m in front of the turntable centre, and a point `h` metres above the floor reflects to
/// `6.6 h / (1.45 + h)` metres in front of it, so only the lowest 0.43 m of the animal (the legs) could ever
/// appear. Foreshortening the mirror image to 40 % of its true height lets the belly's dim reflection land at
/// about 1.2 m, inside the frame, while hooves keep touching their reflections (the floor contact point is
/// unchanged). This is a deliberate stylisation (art direction note 6: the belly's dim reflection should be visible).
pub const REFLECTION_SQUASH: f32 = 0.4;

/// Reflection about the floor plane `y = 0`, foreshortened by [`REFLECTION_SQUASH`].
#[must_use]
pub fn floor_mirror() -> Mat4 {
    Mat4::from_scale(Vec3::new(1.0, -REFLECTION_SQUASH, 1.0))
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
    /// Time (s), turntable angle (rad), unused, lighting quality.
    pub frame: [f32; 4],
    /// Target width, height, 1/width, 1/height.
    pub screen: [f32; 4],
    /// Shadow layer mask (bit 31: reflection available), sim mask, alpha-to-coverage, guide segments.
    pub flags: [u32; 4],
    /// Guard segments, underfur segments, pixel footprint (px), alpha floor.
    pub strand: [f32; 4],
    /// Exposure, reflection fade height, floor fade start, floor fade end.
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
    let (eye, target, fov, near) = match &f.camera {
        Some(c) => (c.eye, c.target, c.fov_rad(), 0.3),
        None => (CAMERA_EYE, CAMERA_TARGET, CAMERA_FOV_DEG.to_radians(), 1.0),
    };
    let cam_vp = view_proj_of(eye, target, fov, near, s.width, s.height);
    let tan_half = (fov * 0.5).tan();
    let quality = match s.lighting {
        LightingQuality::Basic => 0.0,
        LightingQuality::Standard => 1.0,
        LightingQuality::High => 2.0,
    };
    let mask = (1u32 << layers) - 1;
    let reflection_on = s.reflection != ReflectionMode::Off;
    let main_mask = mask | if reflection_on { 0x8000_0000 } else { 0 };
    let mut g = GlobalsU {
        view_proj: cam_vp.to_cols_array(),
        cam_pos: [eye.x, eye.y, eye.z, tan_half],
        light_vp,
        lights: lu,
        shadow_params: [shadow_size, 0.012, SHADOW_NEAR, SHADOW_FAR],
        frame: [frame_time(f.frame), turntable_angle(f.frame), 0.0, quality],
        screen: [w, h, 1.0 / w, 1.0 / h],
        flags: [main_mask, f.sim_mask, u32::from(f.alpha_to_coverage), f.segments],
        strand: [f.segments as f32, f.segments as f32, 1.0, 0.35],
        misc: [EXPOSURE, 0.0, 1.2, 2.2],
    };
    match pass {
        PassKind::Main => {}
        PassKind::Reflection => {
            let m = floor_mirror();
            g.view_proj = (cam_vp * m).to_cols_array();
            g.cam_pos = [eye.x, -eye.y, eye.z, tan_half];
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
}
