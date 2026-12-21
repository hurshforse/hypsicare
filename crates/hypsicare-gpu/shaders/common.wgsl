// Moose Bench shared render declarations: globals, lights, shadows, BRDF helpers.
// Concatenated before strands.wgsl / surface.wgsl (WGSL has no #include).

struct Light {
    pos: vec4<f32>,    // xyz position, w = half width of the emitting rectangle (m)
    color: vec4<f32>,  // rgb radiance scale, w = half height
    axis: vec4<f32>,   // xyz unit direction from the light toward the target (spot axis), w = cos(outer cone)
    right: vec4<f32>,  // xyz unit "right" vector of the rectangle, w = cos(inner cone)
};

struct Globals {
    view_proj: mat4x4<f32>,
    cam_pos: vec4<f32>,               // xyz eye position, w = tan(fov_y / 2)
    light_vp: array<mat4x4<f32>, 3>,  // shadow layer -> light view-projection
    lights: array<Light, 5>,          // key, fill, rim L, rim R, top
    shadow_params: vec4<f32>,         // x map size (px), y depth bias (m), z near, w far
    frame: vec4<f32>,                 // x time (s), y turntable angle (rad), z unused, w lighting quality 0..2
    screen: vec4<f32>,                // width, height, 1/width, 1/height of the current target
    flags: vec4<u32>,                 // x shadow layer mask, y sim mask (bit0 guard, bit1 under), z alpha-to-coverage, w guide segments
    strand: vec4<f32>,                // x guard segments, y underfur segments, z pixel footprint (px), w alpha floor
    misc: vec4<f32>,                  // x exposure, y reflection fade height (m), z floor fade start (m), w floor fade end (m)
};

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var shadow_tex: texture_depth_2d_array;
@group(1) @binding(1) var reflect_tex: texture_2d<f32>;
@group(1) @binding(2) var lin_sampler: sampler;

const PI: f32 = 3.14159265359;
const REF_DIST: f32 = 5.0;
const KEY: u32 = 0u;
const RIM_L: u32 = 2u;
const RIM_R: u32 = 3u;

fn hash_u32(x: u32) -> u32 {
    var h = x;
    h ^= h >> 16u;
    h *= 0x7feb352du;
    h ^= h >> 15u;
    h *= 0x846ca68bu;
    h ^= h >> 16u;
    return h;
}

fn hash_to_unit(x: u32) -> f32 {
    return f32(hash_u32(x) >> 8u) * (1.0 / 16777216.0);
}

// Turntable: world = Ry(angle) * body.
fn to_world(p: vec3<f32>) -> vec3<f32> {
    let a = globals.frame.y;
    let c = cos(a);
    let s = sin(a);
    return vec3<f32>(c * p.x + s * p.z, p.y, -s * p.x + c * p.z);
}

fn linear_depth(d: f32) -> f32 {
    let n = globals.shadow_params.z;
    let f = globals.shadow_params.w;
    return n * f / (f - d * (f - n));
}

// Which shadow layer a light index uses (-1 = unshadowed).
fn shadow_layer_of(light: u32) -> i32 {
    if (light == KEY) { return 0; }
    if (light == RIM_L) { return 1; }
    if (light == RIM_R) { return 2; }
    return -1;
}

// Depth-difference transmittance from the shadow map of `layer`: 1 = fully lit.
// `lambda` is the optical depth scale in metres (fur: ~2 cm, hard surfaces: ~1 mm).
fn shadow_transmittance(layer: i32, p: vec3<f32>, n: vec3<f32>, lambda: f32) -> f32 {
    if (layer < 0 || (globals.flags.x & (1u << u32(layer))) == 0u) { return 1.0; }
    let size = globals.shadow_params.x;
    let bias = globals.shadow_params.y;
    let lp = globals.light_vp[layer] * vec4<f32>(p + n * (bias * 0.5), 1.0);
    if (lp.w <= 0.0) { return 1.0; }
    let ndc = lp.xyz / lp.w;
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if (uv.x < 0.0 || uv.y < 0.0 || uv.x >= 1.0 || uv.y >= 1.0 || ndc.z > 1.0) { return 1.0; }
    let z_recv = linear_depth(ndc.z);
    let q = i32(globals.frame.w);
    let texel = uv * size - vec2<f32>(0.5, 0.5);
    let base = vec2<i32>(floor(texel));
    let fr = texel - floor(texel);
    let imax = vec2<i32>(i32(size) - 1, i32(size) - 1);
    var acc = 0.0;
    var wsum = 0.0;
    // quality 0: single tap, 1: bilinear 2x2, 2: 4x4 tent
    var r0 = 0;
    var r1 = 1;
    if (q >= 2) { r0 = -1; r1 = 2; }
    if (q == 0) { r0 = 0; r1 = 0; }
    for (var oy = r0; oy <= r1; oy = oy + 1) {
        for (var ox = r0; ox <= r1; ox = ox + 1) {
            let c = clamp(base + vec2<i32>(ox, oy), vec2<i32>(0, 0), imax);
            let d = textureLoad(shadow_tex, c, layer, 0);
            let z_occ = linear_depth(d);
            let delta = max(z_recv - z_occ - bias, 0.0);
            let t = exp(-delta / lambda);
            var w = 1.0;
            if (q >= 1) {
                let wx = select(1.0 - fr.x, fr.x, ox >= 1) ;
                let wy = select(1.0 - fr.y, fr.y, oy >= 1) ;
                w = wx * wy;
                if (q >= 2) {
                    // 4x4 tent: outer taps get half weight in each axis.
                    let ax = select(1.0, 0.5, ox == -1 || ox == 2);
                    let ay = select(1.0, 0.5, oy == -1 || oy == 2);
                    w = max(wx, 0.25 * ax) * max(wy, 0.25 * ay);
                }
            }
            acc += t * w;
            wsum += w;
        }
    }
    return acc / max(wsum, 1e-4);
}

// Irradiance scale of light `i` at world point p (spot + inverse square), without shadowing.
fn light_radiance(i: u32, p: vec3<f32>) -> vec3<f32> {
    let l = globals.lights[i];
    let to_p = p - l.pos.xyz;
    let d = max(length(to_p), 0.1);
    let cosang = dot(to_p / d, l.axis.xyz);
    let spot = smoothstep(l.axis.w, l.right.w, cosang);
    return l.color.rgb * spot * (REF_DIST * REF_DIST) / (d * d);
}

fn light_dir(i: u32, p: vec3<f32>) -> vec3<f32> {
    return normalize(globals.lights[i].pos.xyz - p);
}

// Closest point of light i's rectangle to the ray p + t*r (Karis' representative-point method).
fn rect_point(i: u32, p: vec3<f32>, r: vec3<f32>) -> vec3<f32> {
    let l = globals.lights[i];
    let nl = l.axis.xyz;
    let right = l.right.xyz;
    let up = cross(nl, right);
    let denom = dot(r, nl);
    var t = 1.0;
    if (denom < -1e-4) { t = dot(l.pos.xyz - p, nl) / denom; }
    let hit = p + r * max(t, 0.0);
    let rel = hit - l.pos.xyz;
    let u = clamp(dot(rel, right), -l.pos.w, l.pos.w);
    let v = clamp(dot(rel, up), -l.color.w, l.color.w);
    return l.pos.xyz + right * u + up * v;
}

fn fresnel_schlick(cos_t: f32, f0: f32) -> f32 {
    return f0 + (1.0 - f0) * pow(1.0 - clamp(cos_t, 0.0, 1.0), 5.0);
}

fn ggx_d(nh: f32, a: f32) -> f32 {
    let a2 = a * a;
    let d = nh * nh * (a2 - 1.0) + 1.0;
    return a2 / (PI * d * d);
}

fn smith_v(nl: f32, nv: f32, a: f32) -> f32 {
    let a2 = a * a;
    let gv = nl * sqrt(nv * nv * (1.0 - a2) + a2);
    let gl = nv * sqrt(nl * nl * (1.0 - a2) + a2);
    return 0.5 / max(gv + gl, 1e-4);
}

// Specular of one rectangular area light on a smooth surface (representative point + roughness widening).
fn rect_specular(i: u32, p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, rough: f32, f0: f32) -> f32 {
    let r = reflect(-v, n);
    let lp = rect_point(i, p, r);
    let to_l = lp - p;
    let dist = max(length(to_l), 0.05);
    let l = to_l / dist;
    let nl = clamp(dot(n, l), 0.0, 1.0);
    let nv = clamp(dot(n, v), 1e-3, 1.0);
    let h = normalize(l + v);
    let nh = clamp(dot(n, h), 0.0, 1.0);
    let lh = clamp(dot(l, h), 0.0, 1.0);
    let a = max(rough * rough, 0.002);
    let light = globals.lights[i];
    let size = max(light.pos.w, light.color.w);
    let a_wide = clamp(a + size / (2.0 * max(length(light.pos.xyz - p), 0.5)) * 0.35, a, 1.0);
    // Energy normalisation for the widened lobe (Karis).
    let norm = pow(a / a_wide, 2.0);
    let d = ggx_d(nh, a_wide) * norm;
    let f = fresnel_schlick(lh, f0);
    return d * f * smith_v(nl, nv, a) * nl;
}

fn aces(x: vec3<f32>) -> vec3<f32> {
    // Narkowicz's ACES filmic fit.
    return clamp((x * (2.51 * x + 0.03)) / (x * (2.43 * x + 0.59) + 0.14), vec3<f32>(0.0), vec3<f32>(1.0));
}
