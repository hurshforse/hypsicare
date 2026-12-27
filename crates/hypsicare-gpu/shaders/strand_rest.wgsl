// Strand record and analytic rest-pose curve. Shared (by textual concatenation) by the render and
// simulation shaders so a simulated guide hair and a rendered strand are the same curve at rest.

struct Root {
    pos: vec3<f32>,
    len: f32,
    dir: vec3<f32>,
    bend: f32,
    col_root: u32,
    col_tip: u32,
    seed: u32,
    flags: u32,
    guide0: u32,
    guide1: u32,
    clump: u32,
    guide_w: f32,
};

const FLAG_UNDERFUR: u32 = 1u;
const FLAG_DOWN: u32 = 2u;
const FLAG_FREE: u32 = 4u;
const TAU: f32 = 6.28318530718;

fn root_perp(dir: vec3<f32>, seed: u32) -> array<vec3<f32>, 2> {
    var helper = vec3<f32>(0.0, 1.0, 0.0);
    if (abs(dir.y) > 0.9) { helper = vec3<f32>(1.0, 0.0, 0.0); }
    let b1 = normalize(cross(dir, helper));
    let b2 = cross(dir, b1);
    return array<vec3<f32>, 2>(b1, b2);
}

// Rest-pose point at parameter t in [0,1] (body frame, metres).
fn rest_point(r: Root, t: f32) -> vec3<f32> {
    let l = r.len;
    var p = r.pos + r.dir * (l * t) + vec3<f32>(0.0, -1.0, 0.0) * (r.bend * l * t * t);
    p += unpack4x8snorm(r.clump).xyz * (0.04 * t * t);
    if ((r.flags & FLAG_DOWN) != 0u) {
        // Plush: a loose curl round the strand's axis, wide enough for the few segments it is drawn with.
        let ph = f32(r.seed & 0xffffu) * (TAU / 65535.0);
        let b = root_perp(r.dir, r.seed);
        let a1 = ph + 2.6 * t;
        let a2 = 2.3 * ph + 5.5 * t;
        p += (b[0] * cos(a1) + b[1] * sin(a1)) * (0.09 * l * t);
        p += (b[0] * cos(a2) + b[1] * sin(a2)) * (0.045 * l * t);
    }
    return p;
}

// sqrt-encoded RGBA8 colour back to linear RGB.
fn dec_color(c: u32) -> vec3<f32> {
    let v = unpack4x8unorm(c).rgb;
    return v * v;
}
