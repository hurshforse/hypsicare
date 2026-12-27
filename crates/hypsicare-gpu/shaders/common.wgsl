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
    misc: vec4<f32>,                  // x exposure, y reflection fade height (m), z width of a plush strand (m)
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

// And back: the body frame, in which a pattern stays put on the animal as it turns.
fn to_body(p: vec3<f32>) -> vec3<f32> {
    let a = globals.frame.y;
    let c = cos(a);
    let s = sin(a);
    return vec3<f32>(c * p.x - s * p.z, p.y, s * p.x + c * p.z);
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

// What sets a feather apart from its neighbours: brightness, a shift along the sheen's colours and the strength
// of its gloss, and how much sheen it shows at all. From the feather's seed, which the vane and its barbs both
// carry; merged plumage, where one feather should not read by itself, varies and shines less.
struct PlumeLife {
    bright: f32,
    hue: f32,
    gloss: f32,
    sheen: f32,
};

fn plume_life(seed: u32, merge: f32) -> PlumeLife {
    let r = fract(vec3<f32>(0.4142, 0.7549, 0.5698) * f32(seed)) - 0.5;
    let own = 1.0 - 0.8 * clamp(7.0 * merge - 2.8, 0.0, 1.0);
    // The tight gloss belongs to feathers that read by themselves: on merged ones it would leave pale flecks.
    let gloss = (1.0 + 0.6 * own * r.z) * clamp(8.0 * (0.55 - merge), 0.0, 1.0);
    // The long loose feathers over thigh and arm lie every which way: a full sheen picks single ones out.
    let sheen = 1.0 - 0.6 * clamp(8.0 * merge - 3.2, 0.0, 1.0);
    return PlumeLife(1.0 + 0.11 * own * r.x, 0.16 * own * r.y, gloss, sheen);
}

// Structural colour of the green plumage, from face-on (0) to grazing (1): emerald, teal, blue, a hint of violet.
fn plume_iris(x: f32) -> vec3<f32> {
    let t = smoothstep(vec3<f32>(0.08, 0.38, 0.64), vec3<f32>(0.46, 0.80, 1.00), vec3<f32>(x));
    let teal = mix(vec3<f32>(0.08, 0.90, 0.52), vec3<f32>(0.04, 0.80, 0.86), t.x);
    return mix(mix(teal, vec3<f32>(0.07, 0.36, 1.20), t.y), vec3<f32>(0.44, 0.22, 1.14), t.z);
}

// How much a feather is honey gold, as against cream or green.
fn plume_honey(albedo: vec3<f32>) -> f32 {
    return smoothstep(0.75, 0.93, (albedo.r - albedo.b) / max(albedo.r, 1e-4)) * smoothstep(0.03, 0.09, albedo.r);
}

// The colour of a feather's vane at `u` along the shaft and `ax` across it, without the fine detail (which
// averages out): what the barb strands lying on the feather must match.
fn plume_pigment(pigment: vec3<f32>, u: f32, ax: f32, merge: f32, bright: f32) -> vec3<f32> {
    // Honey pigment is bright enough to reach the white shoulder of the film curve: hold it back there, by the
    // pigment's own colour so that no feather's brightness shifts its hue.
    let honey = smoothstep(0.62, 0.85, (pigment.r - pigment.b) * 1.05);
    // A paler fringe along the vane's edge keeps overlapping feathers apart.
    var c = pigment * bright * (0.98 + mix(MERGE_EDGE.x, MERGE_EDGE.y, merge) * smoothstep(0.6, 0.98, ax));
    c *= mix(vec3<f32>(1.0), vec3<f32>(0.78, 0.73, 0.24), honey);
    // Darker towards the root, lighter towards the tip, so overlapping rows read at a distance.
    c *= mix(mix(MERGE_ROOT.x, MERGE_ROOT.y, merge), mix(MERGE_TIP.x, MERGE_TIP.y, merge), smoothstep(0.15, 0.95, u));
    // Feathers that read by themselves carry a soft dark band before the tip and a fine pale lace on the edge.
    let loose = 1.0 - smoothstep(0.40, 0.50, merge);
    let band = smoothstep(0.74, 0.80, u) * (1.0 - smoothstep(0.86, 0.93, u));
    c *= 1.0 - 0.24 * loose * band;
    let lace = max(smoothstep(0.82, 0.94, ax), smoothstep(0.93, 0.98, u)) * loose;
    c = mix(c, c * 1.08 + vec3<f32>(0.010, 0.012, 0.008), lace);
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
    hue: f32,          // `PlumeLife`
    gloss: f32,
    taps: i32,         // shadow tap quality of the key
    rim_taps: i32,     // and the most the rims use of it
};

// The way of the world's axes a surface turns to shine bluer: down and to one side.
const IRIS_SWEEP: vec3<f32> = vec3<f32>(0.20, -0.22, -0.06);
const SHEEN: f32 = 0.20;
const TRANSMISSION: f32 = 0.55;
// The tight highlight along the barbs, and how much more the thin edges of large feathers let through from a rim.
const GLOSS: f32 = 0.34;
const EDGE_GLOW: f32 = 0.9;
const CONTACT: f32 = 0.6;
// The least a cast shadow leaves of a direct light on plumage: feathers let some through and scatter it among
// themselves. Without it one leg draws a hard dark crescent on the other.
const SHADOW_FLOOR: f32 = 0.5;
// Strength of the room light on feathers. Too little and the film curve's toe turns shaded plumage black.
const AMBIENT: f32 = 2.2;

// `shadow_transmittance` with a single tap (`q` 0), without its filter loop: the barbs take three at every vertex.
fn plume_shadow_tap(layer: i32, p: vec3<f32>, n: vec3<f32>, lambda: f32) -> f32 {
    let size = globals.shadow_params.x;
    let bias = globals.shadow_params.y;
    let lp = globals.light_vp[layer] * vec4<f32>(p + n * (bias * 0.5), 1.0);
    if (lp.w <= 0.0) { return 1.0; }
    let ndc = lp.xyz / lp.w;
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if (uv.x < 0.0 || uv.y < 0.0 || uv.x >= 1.0 || uv.y >= 1.0 || ndc.z > 1.0) { return 1.0; }
    let at = min(vec2<i32>(floor(uv * size)), vec2<i32>(i32(size) - 1));
    let z_occ = linear_depth(textureLoad(shadow_tex, at, layer, 0));
    return exp(-max(linear_depth(ndc.z) - z_occ - bias, 0.0) / lambda);
}

// Lighting of a point of a feather, shared by the feather surfaces and the barb strands. It uses no
// derivatives, so it may run in either shader stage.
fn plume_light(s: Plume) -> vec3<f32> {
    let sky = mix(vec3<f32>(0.17, 0.19, 0.21), vec3<f32>(0.32, 0.42, 0.47), s.n.y * 0.5 + 0.5);
    // Pale feathers throw warm light among themselves; under the blue sky alone their shade looks grey.
    // Gold counts as pale even where it is dark (undersides, roots), or it greys there.
    let honeyed = plume_honey(s.albedo);
    let pale = max(clamp((s.albedo.r - 0.25) * 2.0, 0.0, 1.0), 0.7 * honeyed);
    let facing = abs(dot(s.n, s.v));
    let graze = 1.0 - facing;
    let sil = graze * graze;
    // Green feathers change colour with the angle; cream and gold do not. By the channels' ratio, so that a
    // feather's dark root and light tip agree.
    let green = smoothstep(0.2, 0.7, (s.albedo.g - s.albedo.r) / max(s.albedo.g, 1e-4));
    // Where a point lies between face-on and grazing. Mostly from which way it turns, not only from the eye, so
    // that broad fields of colour sweep over flanks, back and tail instead of a line along the outline. Bluer
    // pigment (tail, legs) turns sooner, the lime cheek hardly at all.
    let key_h = normalize(light_dir(KEY, s.p) + s.v);
    let cool = clamp(s.albedo.b / max(s.albedo.g, 1e-4), 0.2, 0.85) - 0.55;
    let turn = 0.16 * graze + 0.62 * (1.0 - max(dot(s.n, key_h), 0.0)) + dot(s.n, IRIS_SWEEP);
    // Levels off before the far end: the outline itself stays in the colour of the form.
    let x = 0.9 * smoothstep(-0.15, 1.15, turn + 0.8 * cool + s.hue) * (1.0 - 0.6 * sil * sil);
    let iris = plume_iris(x);
    // The pigment turns with it, far less: face-on it stays green.
    var body = s.albedo * (1.0 + green * (vec3<f32>(-0.04, 0.05, 0.02) + vec3<f32>(-0.40, -0.24, 0.66) * x * x * (3.0 - 2.0 * x)));
    var c = AMBIENT * body * sky * mix(vec3<f32>(1.0), vec3<f32>(1.75, 1.25, 0.72), pale) * s.expose;
    // Green shines in the structural colour; gold has a warm satin, cream a pearly one.
    let root_albedo = sqrt(s.albedo);
    let gold = smoothstep(0.5, 0.8, (s.albedo.r - s.albedo.b) / max(s.albedo.r, 1e-4));
    let satin = root_albedo * mix(vec3<f32>(1.0), mix(vec3<f32>(1.16, 1.08, 1.16), vec3<f32>(1.5, 1.08, 0.5), gold), pale);
    let shine = mix(satin, iris, green);
    // The room seen in the barbs at grazing angles. Gold also glows a little from within, most towards its edges.
    c += shine * (s.sheen * s.expose * (vec3<f32>(sil * mix(0.042 * pale, 0.015, green))
        + vec3<f32>(1.0, 0.62, 0.20) * (honeyed * (0.02 + 0.22 * sil))));
    // The rims graze the outline: in the structural colour they would draw it as a blue line.
    let rim_shine = mix(shine, root_albedo, green * min(1.6 * sil, 1.0));
    let through_albedo = sqrt(s.albedo * root_albedo); // the albedo to the power 0.75
    // The tight highlight is pale: nearly white on cream, blue-green on green, where white under the warm key
    // reads as straw.
    let pale_glint = mix(vec3<f32>(0.78), vec3<f32>(0.15, 0.85, 0.95), green);
    let glint_base = mix(mix(shine, pale_glint, 0.28), vec3<f32>(1.05, 0.72, 0.28), honeyed);
    // A highlight broadened by lost detail is fainter too.
    let glint = glint_base * (GLOSS * s.gloss * s.sheen * clamp(s.m / 28.0, 0.0, 1.0));
    // Thin, loose edges, not the body of a vane or merged plumage, glow more against the rims.
    let rim_through = TRANSMISSION * (1.0 + (EDGE_GLOW + 1.2 * honeyed) * s.thin * s.gloss * s.sheen);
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
            let face = s.n * sign(nl);
            var shade: f32;
            if (q == 0) {
                shade = plume_shadow_tap(layer, s.p, face, 0.006);
            } else {
                shade = shadow_transmittance(layer, s.p, face, 0.006, q);
            }
            tr = mix(SHADOW_FLOOR, 1.0, shade) * mix(1.0, s.expose, CONTACT);
        }
        let h = normalize(l + s.v);
        let bh = dot(s.barb, h);
        let sheen = pow(max(1.0 - bh * bh, 0.0), s.m) * clamp(nl * 4.0, 0.0, 1.0);
        var through = s.thin * clamp(-nl, 0.0, 1.0) * tr;
        // Without a shadow map nothing says whether the body is in the way: only the silhouette glows.
        if (!has) { through *= sil; }
        var spec = select(rim_shine, shine, i == KEY) * (sheen * SHEEN * s.sheen * tr);
        if (i == KEY && has && s.gloss > 0.0) {
            // Four times the sheen's exponent, held to the side of the feather that faces the half vector: it
            // follows the feather's curve. From the key alone: a rim's would hardly show and costs as much.
            let nh = clamp(dot(s.n, h), 0.0, 1.0);
            let s2 = sheen * sheen;
            let nh2 = nh * nh;
            spec += glint * (s2 * s2 * nh2 * nh2 * tr);
        }
        let pass_on = select(TRANSMISSION, rim_through, has && i != KEY);
        c += rad * (body * clamp((nl + 0.2) / 1.2, 0.0, 1.0) * 0.95 * tr + spec + through_albedo * (through * pass_on));
    }
    // Gold stays short of the film curve's shoulder, where it would pale, and leaves room for its highlight.
    return c * mix(vec3<f32>(0.49), vec3<f32>(0.37, 0.34, 0.17), honeyed);
}
