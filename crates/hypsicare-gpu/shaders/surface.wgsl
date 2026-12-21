// Opaque surfaces: body skin, antlers, hooves, eyes, lids, the glossy floor, and the tonemap pass.
// Concatenated after common.wgsl.

struct Material {
    kind: u32,    // 0 body, 1 antler, 2 hoof, 3 eye, 4 lid
    rough: f32,
    f0: f32,
    _pad: f32,
    base: vec4<f32>,
};

@group(3) @binding(0) var<uniform> material: Material;

struct MeshIn {
    @location(0) pos: vec3<f32>,
    @location(1) color: vec4<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) attr: f32,
};

struct MeshOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) wpos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    @location(3) attr: f32,
    @location(4) bpos: vec3<f32>,
};

@vertex
fn vs_mesh(in: MeshIn) -> MeshOut {
    var o: MeshOut;
    let w = to_world(in.pos);
    o.clip = globals.view_proj * vec4<f32>(w, 1.0);
    o.wpos = w;
    o.normal = normalize(to_world(in.normal));
    o.color = in.color;
    o.attr = in.attr;
    o.bpos = in.pos;
    return o;
}

@vertex
fn vs_mesh_shadow(in: MeshIn) -> @builtin(position) vec4<f32> {
    return globals.view_proj * vec4<f32>(to_world(in.pos), 1.0);
}

fn vhash(p: vec3<f32>) -> f32 {
    let q = vec3<u32>(vec3<i32>(floor(p)));
    return hash_to_unit(q.x * 73856093u ^ q.y * 19349663u ^ q.z * 83492791u);
}

fn vnoise(p: vec3<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = mix(mix(vhash(i), vhash(i + vec3<f32>(1.0, 0.0, 0.0)), u.x), mix(vhash(i + vec3<f32>(0.0, 1.0, 0.0)), vhash(i + vec3<f32>(1.0, 1.0, 0.0)), u.x), u.y);
    let b = mix(mix(vhash(i + vec3<f32>(0.0, 0.0, 1.0)), vhash(i + vec3<f32>(1.0, 0.0, 1.0)), u.x), mix(vhash(i + vec3<f32>(0.0, 1.0, 1.0)), vhash(i + vec3<f32>(1.0, 1.0, 1.0)), u.x), u.y);
    return mix(a, b, u.z);
}

// Ridged noise: grooves and vein channels in bone.
fn ridged(p: vec3<f32>) -> f32 {
    let n = vnoise(p) * 2.0 - 1.0;
    return 1.0 - abs(n);
}

fn bone_height(p: vec3<f32>) -> f32 {
    // Grooves stretched along the antler's long axes by anisotropic scaling, plus fine veins.
    let g = ridged(p * vec3<f32>(18.0, 55.0, 55.0)) * 0.6 + ridged(p * vec3<f32>(55.0, 18.0, 55.0)) * 0.4;
    let v = ridged(p * 90.0 + vec3<f32>(3.1, 1.7, 9.2));
    return g * 0.7 + v * 0.3;
}

fn surface_light(p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, albedo: vec3<f32>, rough: f32, f0: f32, shadow_lambda: f32) -> vec3<f32> {
    var c = vec3<f32>(0.0);
    for (var i = 0u; i < 5u; i = i + 1u) {
        let rad = light_radiance(i, p);
        if (rad.x + rad.y + rad.z <= 0.0) { continue; }
        let l = light_dir(i, p);
        let nl = clamp(dot(n, l), 0.0, 1.0);
        var trans = 1.0;
        let layer = shadow_layer_of(i);
        if (layer >= 0) { trans = shadow_transmittance(layer, p, n, shadow_lambda); }
        let spec = rect_specular(i, p, n, v, rough, f0);
        c += (albedo * nl * (1.0 / PI) * 3.0 + vec3<f32>(spec)) * rad * trans;
    }
    return c;
}

fn encoded_color(c: vec3<f32>) -> vec3<f32> {
    return c * c;
}

@fragment
fn fs_mesh(in: MeshOut) -> @location(0) vec4<f32> {
    var n = normalize(in.normal);
    let v = normalize(globals.cam_pos.xyz - in.wpos);
    var albedo = vec3<f32>(0.02);
    var rough = material.rough;
    var f0 = material.f0;
    var lambda = 0.004;
    switch material.kind {
        case 0u: { // body skin under the coat
            albedo = encoded_color(in.color.rgb);
            let wet = clamp(in.attr, 0.0, 1.0);
            albedo = mix(albedo, vec3<f32>(0.030, 0.022, 0.020), wet);
            rough = mix(material.rough, 0.22, wet);
            f0 = mix(material.f0, 0.025, wet);
            lambda = 0.02;
        }
        case 1u: { // antler bone
            let burr = vec3<f32>(0.155, 0.102, 0.058);   // #6e5a43 linear
            let palm = vec3<f32>(0.485, 0.376, 0.236);   // #b9a585 linear
            let tipc = vec3<f32>(0.62, 0.55, 0.42);
            let a = clamp(in.attr, 0.0, 1.0);
            // Dark at the burr, pale over the palm: the ramp spans the first ~45 cm of the antler.
            albedo = mix(burr * 0.8, palm, smoothstep(0.03, 0.45, a));
            albedo = mix(albedo, tipc, smoothstep(0.75, 1.0, a) * 0.6);
            let h0 = bone_height(in.bpos);
            let e = 0.004;
            let hx = bone_height(in.bpos + vec3<f32>(e, 0.0, 0.0)) - h0;
            let hy = bone_height(in.bpos + vec3<f32>(0.0, e, 0.0)) - h0;
            let hz = bone_height(in.bpos + vec3<f32>(0.0, 0.0, e)) - h0;
            let g = vec3<f32>(hx, hy, hz) / e;
            let gb = to_world(g);
            n = normalize(n - (gb - n * dot(gb, n)) * 0.005);
            albedo = albedo * (0.82 + 0.28 * h0) * 0.6;
            rough = mix(0.55, 0.32, smoothstep(0.8, 1.0, a));
            f0 = 0.045;
        }
        case 2u: { // hoof horn: dark, but lifted enough from #17120f to read against the black floor
            albedo = vec3<f32>(0.016, 0.011, 0.0085);
            rough = 0.28;
            f0 = 0.05;
            lambda = 0.006;
        }
        case 3u: { albedo = vec3<f32>(0.004, 0.003, 0.0025); }   // eye
        default: { albedo = vec3<f32>(0.0015); }                 // lid ring
    }
    var c = surface_light(in.wpos, n, v, albedo, rough, f0, lambda);
    if (material.kind == 3u) {
        // Clear-coat: the mirror image of every softbox in the cornea. At 1080p and 6.6 m the true image of a
        // 1.4 m softbox in a 2.8 cm sphere is well under a pixel, so the image is traced analytically on an
        // enlarged copy of the rectangle (EYE_CATCH_SCALE): a crisp, window-shaped catchlight a few pixels wide,
        // blocked by the same shadow maps as the lights themselves.
        let r = reflect(-v, n);
        let fr = fresnel_schlick(clamp(dot(n, v), 0.0, 1.0), 0.05);
        for (var i = 0u; i < 5u; i = i + 1u) {
            let rad = light_radiance(i, in.wpos);
            if (rad.x + rad.y + rad.z <= 0.0) { continue; }
            let li = globals.lights[i];
            let axis = li.axis.xyz;
            let right = li.right.xyz;
            let up = cross(axis, right);
            let denom = dot(r, axis);
            if (denom >= -1e-4) { continue; }
            let t = dot(li.pos.xyz - in.wpos, axis) / denom;
            if (t <= 0.0) { continue; }
            let rel = in.wpos + r * t - li.pos.xyz;
            let uu = abs(dot(rel, right)) / (li.pos.w * EYE_CATCH_SCALE);
            let vv = abs(dot(rel, up)) / (li.color.w * EYE_CATCH_SCALE);
            // Soft edge over the outer 12 % so the rectangle stays crisp but is not aliased.
            let edge = (1.0 - smoothstep(0.88, 1.0, uu)) * (1.0 - smoothstep(0.88, 1.0, vv));
            if (edge <= 0.0) { continue; }
            var trans = 1.0;
            let layer = shadow_layer_of(i);
            if (layer >= 0) { trans = shadow_transmittance(layer, in.wpos, n, 0.004); }
            // Every softbox leaves a clearly visible window, however dim its light is (the fill is only 12 % of the
            // key): the colour is the light's, the brightness is a soft-compressed version of its radiance.
            let peak = max(max(rad.x, rad.y), max(rad.z, 1e-4));
            let tint = rad / peak;
            c += tint * edge * trans * (0.9 + 0.6 * min(peak, 2.0)) * (0.5 + 5.0 * fr);
        }
    }
    c += albedo * 0.004;
    if (globals.misc.y > 0.0) { c = c * (1.0 - smoothstep(0.04 * globals.misc.y, globals.misc.y, in.wpos.y)); }
    return vec4<f32>(c, 1.0);
}

// Enlargement of a softbox's rectangle when it is traced in the eye's cornea (see `fs_mesh`).
const EYE_CATCH_SCALE: f32 = 4.0;

// Radii (m) over which the floor's planar reflection fades out.
const REFL_FADE_START: f32 = 2.4;
const REFL_FADE_END: f32 = 3.4;

// ---- floor -----------------------------------------------------------------------------------

struct FloorOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) wpos: vec3<f32>,
};

@vertex
fn vs_floor(@builtin(vertex_index) vi: u32) -> FloorOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
        vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, 1.0));
    let c = corners[vi] * 9.0;
    var o: FloorOut;
    o.wpos = vec3<f32>(c.x, 0.0, c.y);
    o.clip = globals.view_proj * vec4<f32>(o.wpos, 1.0);
    return o;
}

@fragment
fn fs_floor(in: FloorOut) -> @location(0) vec4<f32> {
    let r = length(in.wpos.xz);
    // The floor's own sheen dies out near the turntable; the mirror image reaches further so the belly's
    // dim reflection (see `REFLECTION_SQUASH` in scene.rs) is not faded away with it.
    let fade = 1.0 - smoothstep(globals.misc.z, globals.misc.w, r);
    let refl_fade = 1.0 - smoothstep(REFL_FADE_START, REFL_FADE_END, r);
    if (fade <= 0.0 && refl_fade <= 0.0) { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
    let n = vec3<f32>(0.0, 1.0, 0.0);
    let v = normalize(globals.cam_pos.xyz - in.wpos);
    let rough = 0.22;
    var c = surface_light(in.wpos, n, v, vec3<f32>(0.015), rough, 0.04, 0.003) * 0.12;
    c = min(c, vec3<f32>(0.05));
    // Planar reflection, roughness-blurred, Fresnel weighted. A glossy floor smears the mirror image mostly
    // vertically (the lobe is stretched along the view direction), so the taps are a separable-looking
    // Gaussian: 9 vertical by 5 horizontal, about 3 and 1.5 half-resolution pixels wide.
    if ((globals.flags.x & 0x80000000u) != 0u) {
        let uv = in.clip.xy * vec2<f32>(globals.screen.z, globals.screen.w);
        // One texel of the half-resolution reflection target is two screen pixels.
        let texel = globals.screen.zw * 2.0 * rough * 4.5;
        var acc = vec3<f32>(0.0);
        var wsum = 0.0;
        for (var j = -4; j <= 4; j = j + 1) {
            for (var i = -2; i <= 2; i = i + 1) {
                let w = exp(-(f32(j * j) / 9.0 + f32(i * i) / 3.0));
                let o = vec2<f32>(f32(i) * 0.5 * texel.x, f32(j) * texel.y);
                acc += textureSampleLevel(reflect_tex, lin_sampler, uv + o, 0.0).rgb * w;
                wsum += w;
            }
        }
        // The mirror image is dim: Fresnel only (no roughness-independent floor term), soft-limited so that no
        // reflected highlight can form a bright patch under the hooves.
        let f = fresnel_schlick(dot(n, v), 0.04);
        let refl = acc / wsum;
        let refl_lim = refl / (vec3<f32>(1.0) + refl * 2.0);
        c = c * fade + refl_lim * f * 0.55 * refl_fade;
        return vec4<f32>(c, 1.0);
    }
    return vec4<f32>(c * fade, 1.0);
}

// ---- tonemap ---------------------------------------------------------------------------------

@group(0) @binding(1) var hdr_tex: texture_2d<f32>;

struct TmOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_fullscreen(@builtin(vertex_index) vi: u32) -> TmOut {
    var o: TmOut;
    let x = f32((vi << 1u) & 2u);
    let y = f32(vi & 2u);
    o.clip = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return o;
}

@fragment
fn fs_tonemap(in: TmOut) -> @location(0) vec4<f32> {
    let px = vec2<i32>(in.clip.xy);
    let hdr = textureLoad(hdr_tex, px, 0).rgb;
    return vec4<f32>(aces(hdr * globals.misc.x), 1.0);
}
