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
    frame: vec4<f32>,                 // x time (s), y turntable angle (rad), z facing threshold of the strands, w lighting quality 0..2
    screen: vec4<f32>,                // width, height, 1/width, 1/height of the current target
    flags: vec4<u32>,                 // x shadow layer mask, y sim mask (bit0 guard, bit1 under), z alpha-to-coverage, w guide segments
    strand: vec4<f32>,                // x guard segments, y underfur segments, z pixel footprint (px), w alpha floor
    misc: vec4<f32>,                  // x exposure, y reflection fade height (m), zw unused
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
// `q` is the tap quality: 0 a single tap, 1 bilinear 2x2, 2 a 4x4 tent.
fn shadow_transmittance(layer: i32, p: vec3<f32>, n: vec3<f32>, lambda: f32, q: i32) -> f32 {
    if (layer < 0 || (globals.flags.x & (1u << u32(layer))) == 0u) { return 1.0; }
    let size = globals.shadow_params.x;
    let bias = globals.shadow_params.y;
    let lp = globals.light_vp[layer] * vec4<f32>(p + n * (bias * 0.5), 1.0);
    if (lp.w <= 0.0) { return 1.0; }
    let ndc = lp.xyz / lp.w;
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if (uv.x < 0.0 || uv.y < 0.0 || uv.x >= 1.0 || uv.y >= 1.0 || ndc.z > 1.0) { return 1.0; }
    let z_recv = linear_depth(ndc.z);
    let texel = uv * size - vec2<f32>(0.5, 0.5);
    var base = vec2<i32>(floor(texel));
    // A single tap takes the texel the point lies in, not the lower one of the bilinear four.
    if (q == 0) { base = vec2<i32>(floor(uv * size)); }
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
                    // 4x4 tent: weights of taps -1, 0, 1, 2 per axis. Continuous as `fr` wraps into the
                    // next texel; a filter that jumps there draws a row of teeth along every shadow edge.
                    var tx = array<f32, 4>(1.0 - fr.x, 2.0 - fr.x, 1.0 + fr.x, fr.x);
                    var ty = array<f32, 4>(1.0 - fr.y, 2.0 - fr.y, 1.0 + fr.y, fr.y);
                    w = tx[ox + 1] * ty[oy + 1];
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

// ---- studio and film -------------------------------------------------------------------------
// The exposure (scene.rs), `film` and `studio` belong together: the backdrop goes through the same
// curve as the animal, so changing one means recomputing the others.

// Soft blue cyclorama with a teal pool of light behind the silhouette, before exposure.
fn studio(uv: vec2<f32>) -> vec3<f32> {
    let d = (uv - vec2<f32>(0.52, 0.47)) * vec2<f32>(1.42, 1.1);
    return vec3<f32>(0.0, 0.01188, 0.06265) + vec3<f32>(0.00287, 0.07073, 0.08832) * exp(-7.0 * dot(d, d));
}

// Filmic curve on the brightest channel: hue is kept below the shoulder, highlights go to white above it.
fn film(x0: vec3<f32>) -> vec3<f32> {
    let x = max(x0, vec3<f32>(0.0));
    let pk = max(max(x.r, max(x.g, x.b)), 1e-6);
    let t = pk * pk * 1.03 / (pk + 0.03);
    var n = t;
    var g = 0.0;
    if (t >= 0.55) {
        n = 1.0 - 0.2025 / (t - 0.10);
        g = 1.0 - 1.0 / (0.35 * (t - n) + 1.0);
    }
    return mix(x * (n / pk), vec3<f32>(n), g);
}

// ---- feathers --------------------------------------------------------------------------------

// How much of the room a point of a feather sees under the row in front of it: `u` along the shaft,
// `ax` across it (0 shaft, 1 edge), `cover` the fraction hidden. `coat::plume_exposure` is the CPU twin.
fn plume_exposure(u: f32, ax: f32, cover: f32) -> f32 {
    if (cover <= 0.004) { return 1.0; }
    let line = cover - 0.22 * (1.0 - ax); // the two neighbours in front meet over the shaft
    let contact = smoothstep(-0.02, 0.05, u - line);
    let ambient = smoothstep(-0.15, 0.30, u - line);
    return mix(0.35, 1.0, contact * 0.45 + ambient * 0.55);
}

// Desaturates towards the pigment's own luminance.
fn greyed(c: vec3<f32>, amount: f32) -> vec3<f32> {
    return mix(c, vec3<f32>(dot(c, vec3<f32>(0.2126, 0.7152, 0.0722))), amount);
}

// The colour of a feather's vane at `u` along the shaft and `ax` across it, without the fine detail (which
// averages out): what the barb strands lying on the feather must match.
fn plume_pigment(pigment: vec3<f32>, u: f32, ax: f32, merge: f32) -> vec3<f32> {
    // A paler fringe along the vane's edge keeps overlapping feathers apart.
    var c = pigment * (0.98 + mix(MERGE_EDGE.x, MERGE_EDGE.y, merge) * smoothstep(0.6, 0.98, ax));
    // Honey pigment is bright enough to reach the white shoulder of the film curve: hold it back there.
    c *= mix(vec3<f32>(1.0), vec3<f32>(0.78, 0.77, 0.24), smoothstep(0.62, 0.85, c.r - c.b));
    // Darker towards the root, lighter towards the tip, so overlapping rows read at a distance.
    c *= mix(mix(MERGE_ROOT.x, MERGE_ROOT.y, merge), mix(MERGE_TIP.x, MERGE_TIP.y, merge), smoothstep(0.15, 0.95, u));
    // Downy base.
    return greyed(c, 0.12 * (1.0 - smoothstep(0.14, 0.26, u)));
}

// How much of the overlap shade a feather shows: little, so that neighbours merge into one surface.
fn plume_merge(expose: f32, merge: f32) -> f32 {
    return mix(1.0, expose, mix(MERGE_SHADE.x, MERGE_SHADE.y, merge));
}

struct Plume {
    p: vec3<f32>,      // world position
    n: vec3<f32>,      // normal of the visible face
    barb: vec3<f32>,   // unit barb direction
    v: vec3<f32>,      // to the eye
    albedo: vec3<f32>,
    expose: f32,       // plume_exposure
    thin: f32,         // how much light comes through
    m: f32,            // sheen exponent
    sheen: f32,        // sheen strength
    taps: i32,         // shadow tap quality of the key
    rim_taps: i32,     // and the most the rims use of it
};

const SHEEN: f32 = 0.20;
const TRANSMISSION: f32 = 0.55;
const CONTACT: f32 = 0.6;
// The least a cast shadow leaves of a direct light on plumage: feathers let some through and scatter it among
// themselves. Without it one leg draws a hard dark crescent on the other.
const SHADOW_FLOOR: f32 = 0.5;
// Strength of the room light on feathers. Too little and the film curve's toe turns shaded plumage black.
const AMBIENT: f32 = 2.2;

// Lighting of a point of a feather, shared by the feather surfaces and the barb strands. It uses no
// derivatives, so it may run in either shader stage.
fn plume_light(s: Plume) -> vec3<f32> {
    let sky = mix(vec3<f32>(0.17, 0.19, 0.21), vec3<f32>(0.32, 0.42, 0.47), s.n.y * 0.5 + 0.5);
    // Pale feathers throw warm light among themselves; under the blue sky alone their shade looks grey.
    let pale = clamp((s.albedo.r - 0.25) * 2.0, 0.0, 1.0);
    var c = AMBIENT * s.albedo * sky * mix(vec3<f32>(1.0), vec3<f32>(1.75, 1.25, 0.72), pale) * s.expose;
    let facing = abs(dot(s.n, s.v));
    let sil = pow(max(1.0 - facing, 0.0), 2.0);
    // Green feathers shine teal towards grazing angles; cream and gold do not.
    let green = clamp((s.albedo.g - max(s.albedo.r, s.albedo.b)) * 3.0, 0.0, 1.0);
    let tint = mix(vec3<f32>(1.0), vec3<f32>(0.35, 0.95, 1.25), green * clamp(1.3 - facing, 0.0, 1.0));
    let root_albedo = sqrt(s.albedo);
    let through_albedo = pow(s.albedo, vec3<f32>(0.75));
    for (var i = 0u; i < 5u; i = i + 1u) {
        let rad = light_radiance(i, s.p);
        if (rad.x + rad.y + rad.z <= 0.0) { continue; }
        let l = light_dir(i, s.p);
        let nl = dot(s.n, l);
        let layer = shadow_layer_of(i);
        let has = layer >= 0 && (globals.flags.x & (1u << u32(max(layer, 0)))) != 0u;
        var tr = s.expose;
        if (has) {
            var q = s.taps;
            if (i != KEY) { q = min(q, s.rim_taps); }
            // The shadow map cannot resolve every overlap: the row in front also dims the direct light.
            let shade = shadow_transmittance(layer, s.p, s.n * sign(nl), 0.006, q);
            tr = mix(SHADOW_FLOOR, 1.0, shade) * mix(1.0, s.expose, CONTACT);
        }
        let h = normalize(l + s.v);
        let bh = dot(s.barb, h);
        let sheen = pow(max(1.0 - bh * bh, 0.0), s.m) * clamp(nl * 4.0, 0.0, 1.0);
        var through = s.thin * clamp(-nl, 0.0, 1.0) * tr;
        // Without a shadow map nothing says whether the body is in the way: only the silhouette glows.
        if (!has) { through *= sil; }
        c += rad * (s.albedo * clamp((nl + 0.2) / 1.2, 0.0, 1.0) * 0.95 * tr
            + root_albedo * tint * (sheen * SHEEN * s.sheen * tr)
            + through_albedo * (through * TRANSMISSION));
    }
    return c * 0.49;
}
