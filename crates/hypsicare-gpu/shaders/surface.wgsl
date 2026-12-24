// Hypsi Bench sculpture, studio backdrop and floor, and filmic output.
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
    @location(4) shaft: vec4<f32>, // feathers: shaft direction in the body frame; zero otherwise
    @location(5) plume: vec4<f32>, // feathers: seed, barb count, cover, half width / PLUME_WIDTH_UNIT
};

struct MeshOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) wpos: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) color: vec4<f32>,
    @location(3) attr: f32,
    @location(4) shaft: vec3<f32>,
    @location(6) @interpolate(flat) merge: f32,
    @location(5) @interpolate(flat) plume: vec4<f32>,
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
    o.shaft = to_world(in.shaft.xyz);
    o.plume = in.plume;
    // `coat::pack_vane`: the five bits above free and blunt.
    o.merge = floor(round(in.shaft.w * 127.0) * 0.25) / 31.0;
    return o;
}

@vertex
fn vs_mesh_shadow(in: MeshIn) -> @builtin(position) vec4<f32> {
    return globals.view_proj * vec4<f32>(to_world(in.pos), 1.0);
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
        if (layer >= 0) { trans = shadow_transmittance(layer, p, n, shadow_lambda, i32(globals.frame.w)); }
        let spec = rect_specular(i, p, n, v, rough, f0);
        c += (albedo * nl * (1.0 / PI) * 3.0 + vec3<f32>(spec)) * rad * trans;
    }
    return c;
}

fn encoded_color(c: vec3<f32>) -> vec3<f32> {
    return c * c;
}

// Weight of a pattern of phase `p` given the phase change across a pixel.
fn detail_fade(dp: vec2<f32>) -> f32 {
    return 1.0 - smoothstep(0.25, 0.5, length(dp));
}

@fragment
fn fs_mesh(in: MeshOut) -> @location(0) vec4<f32> {
    // Feather coordinates: x across (-1..1, +x is normal x shaft), u from root to tip.
    let x = clamp(in.color.a * 2.0 - 1.0, -1.0, 1.0);
    let u = clamp(in.attr - 1.0, 0.0, 1.0);
    let ax = abs(x);
    let merge = in.merge;
    let seed = round(in.plume.x * 255.0);
    let barbs = max(round(in.plume.y * 255.0), 1.0);
    let cover = in.plume.z;
    let half_width = in.plume.w * PLUME_WIDTH_UNIT;
    let scale = plume_scale(half_width);
    let span = barbs * BARB_SPACING * scale; // length in metres
    let phi = mix(BARB_ANGLE_ROOT, BARB_ANGLE_TIP, u); // angle between barb and shaft
    let s = u - ax * half_width / (span * tan(phi)); // shaft position this barb started from
    let wobble = BARB_WOBBLE * sin(5.0 * u + 2.1 * ax + seed);
    let p1 = 2.0 * (s * barbs + wobble) + 0.3 * sin(23.0 * u - 11.0 * ax + 3.0 * seed); // half barb spacings
    let p0 = (s * barbs + wobble) * CLUMP_PHASE + CLUMP_WOBBLE * sin(9.0 * u + seed); // clumps
    let across = ax * half_width; // metres from the shaft
    // All derivatives before any branch.
    let k0 = detail_fade(vec2<f32>(dpdx(p0), dpdy(p0)));
    let k1 = detail_fade(vec2<f32>(dpdx(p1), dpdy(p1)));
    let across_px = max(fwidth(across), 1e-6);
    let face = cross(dpdx(in.wpos), dpdy(in.wpos));

    let v = normalize(globals.cam_pos.xyz - in.wpos);
    let top = normalize(in.normal);
    var c: vec3<f32>;
    var cov = 1.0;
    if (in.attr >= 0.5) {
        // The vane ends in loose barbs, not in a cut edge: its coverage frays over the last millimetres. Only
        // where alpha-to-coverage can do the work (`flags.z`); elsewhere the vane stays opaque.
        if (globals.flags.z != 0u && material.kind == 0u) {
            let q = clamp((u - 0.42) / 0.58, 0.0, 1.0);
            let inside = min((1.0 - ax) * half_width * (1.0 - q * q), (1.0 - u) * span * 0.5);
            let reach = max(min(FRAY * scale, FRAY_LIMIT * half_width), 1e-5);
            // Further in than 1.65 reaches (the largest `fray` plus its soft edge) the vane is whole.
            if (inside < 1.65 * reach) {
                let uneven = 0.5 + 0.3 * sin(2.7 * p0 + seed) + 0.2 * sin(6.1 * p0 + 2.0 * seed + sign(x));
                let gap = 0.7 * mix(0.5, 0.5 + 0.5 * cos(2.0 * PI * p1), k1);
                cov = smoothstep(gap - 0.2, gap + 0.3, inside / (reach * (0.35 + 1.3 * uneven)));
                // A fray of a pixel or so cannot be drawn, only dithered: there the vane ends at its geometry,
                // whose edge the multisampling smooths.
                cov = mix(1.0, cov, smoothstep(1.0, 2.5, reach / across_px));
            }
        }
        // Both faces of a feather carry the normal of its top face.
        // The mirror pass is squashed, so its real eye lies further below the floor than `cam_pos`.
        var eye = globals.cam_pos.xyz;
        if (globals.misc.y > 0.0) { eye.y = FLOOR_Y - (FLOOR_Y - eye.y) / REFLECTION_SQUASH; }
        var g = face;
        if (dot(g, eye - in.wpos) < 0.0) { g = -g; }
        let under = dot(top, g) < 0.0;
        var n = top;
        var albedo = encoded_color(in.color.rgb);
        var sheen = 1.0;
        if (under) {
            n = -top;
            albedo *= 0.75;
            sheen = 0.3;
        }
        let shaft_dir = in.shaft * inverseSqrt(max(dot(in.shaft, in.shaft), 1e-12));
        let side = cross(top, shaft_dir);
        let barb = normalize(shaft_dir * cos(phi) + side * (sign(x) * sin(phi)));
        // Each web falls away from the shaft, so one side of a feather catches the light before the other.
        // Mirrored underneath, where the normal is turned over.
        let web = side * (select(1.0, -1.0, under) * (WEB_SLOPE * x + mix(MERGE_CREASE.x, MERGE_CREASE.y, merge) * sign(x) * k0));
        n = normalize(n + web + shaft_dir * (0.08 * k0 * cos(2.0 * PI * p0) + 0.07 * k1 * cos(2.0 * PI * p1)));
        // Some feathers show their barbs more than others.
        let grain = 0.6 + 0.7 * fract(seed * 0.618);
        albedo *= 1.0 + grain * (0.04 * k0 * sin(2.0 * PI * p0) + 0.03 * k1 * sin(2.0 * PI * p1));
        // Here and there the vane has come apart between two clumps: a thin dark slit towards the edge.
        // Every second clump or so, differently in each web. The slit averages 0.08 over a clump and somewhat
        // under half of the clumps open, so 0.04 is added back: fading it does not change brightness.
        let apart = step(0.25, sin(2.4 * floor(p0 + 0.5) + 1.3 * seed + 2.0 * sign(x)));
        let slit = pow(max(cos(2.0 * PI * p0), 0.0), 24.0) * apart;
        albedo *= 1.0 - 0.6 * k0 * smoothstep(0.45, 0.9, ax) * (slit - 0.04);
        // Lost detail becomes a broader highlight.
        let s2 = 0.0128 * (1.0 - k0 * k0) + 0.005 * (1.0 - k1 * k1);
        var m = 40.0 / (1.0 + 80.0 * s2);
        // Downy base.
        let down = 1.0 - smoothstep(0.14, 0.26, u);
        albedo = plume_pigment(albedo, u, ax, merge);
        m = mix(m, 4.0, down);
        // Shaft, 1.2 mm half width at the root to 0.25 mm at the tip, never fainter than its pixel share.
        let quill = mix(0.0012, 0.00025, u);
        let line = 1.0 - smoothstep(quill - 0.5 * across_px, quill + 0.5 * across_px, across);
        let shaft = line * min(1.0, 2.0 * quill / across_px) * (1.0 - smoothstep(0.82, 0.98, u));
        albedo = mix(albedo, albedo * 1.05 + vec3<f32>(0.02, 0.025, 0.012), shaft);
        sheen *= 1.0 - shaft;
        let thin = mix(0.35, 1.0, smoothstep(0.2, 1.0, ax)) * (1.0 - shaft) * (1.0 - 0.7 * down);
        let expose = plume_merge(plume_exposure(u, ax, cover), merge);
        c = plume_light(Plume(in.wpos, n, barb, v, albedo, expose, thin, m, sheen, i32(globals.frame.w), 1));
    } else {
        let albedo = encoded_color(in.color.rgb);
        let rim = pow(1.0 - abs(clamp(dot(top, v), -1.0, 1.0)), 3.0);
        let key = surface_light(in.wpos, top, v, albedo, material.rough, material.f0, 0.008);
        let sky = mix(vec3<f32>(0.14, 0.18, 0.22), vec3<f32>(0.34, 0.45, 0.50), top.y * 0.5 + 0.5);
        c = key * 0.49 + albedo * sky + rim * vec3<f32>(0.014, 0.075, 0.088);
    }
    if (globals.misc.y > 0.0) { c = c * (1.0 - smoothstep(0.04 * globals.misc.y, globals.misc.y, in.wpos.y)); }
    return vec4<f32>(c, cov);
}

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
    o.wpos = vec3<f32>(c.x, FLOOR_Y, c.y);
    o.clip = globals.view_proj * vec4<f32>(o.wpos, 1.0);
    return o;
}

// Analytic contact shadow: the animal as capsules (`FLOOR_OCCLUDERS`, generated from mascot.rs), in the
// body frame, so it turns with the turntable.
fn contact(p: vec3<f32>) -> f32 {
    let a = globals.frame.y;
    let cs = cos(a);
    let sn = sin(a);
    let body = vec3<f32>(cs * p.x - sn * p.z, p.y, sn * p.x + cs * p.z);
    var capsules = FLOOR_OCCLUDERS;
    var open = 1.0;
    for (var i = 0; i < FLOOR_OCCLUDER_COUNT; i = i + 1) {
        let from_r = capsules[2 * i];
        let to_s = capsules[2 * i + 1];
        let ab = to_s.xyz - from_r.xyz;
        let t = clamp(dot(body - from_r.xyz, ab) / max(dot(ab, ab), 1e-6), 0.0, 1.0);
        let d = from_r.xyz + ab * t - body;
        let dist = max(length(d), 1e-3);
        let hidden = max(to_s.w * from_r.w * from_r.w * d.y / (dist * dist * dist), 0.0);
        // A soft limit: a clamp would give the dark patch under a foot a hard edge.
        open *= 1.0 - 0.85 * (1.0 - exp(-hidden / 0.85));
    }
    return open;
}

// The floor is a shadow catcher: it starts from the backdrop's colour, so no horizon or edge shows.
@fragment
fn fs_floor(in: FloorOut) -> @location(0) vec4<f32> {
    let uv = in.clip.xy * globals.screen.zw;
    let back = studio(uv);
    let r = length(in.wpos.xz);
    // Everything the floor adds is gone at `REFL_FADE_END`.
    let refl_fade = 1.0 - smoothstep(REFL_FADE_START, REFL_FADE_END, r);
    if (refl_fade <= 0.0) { return vec4<f32>(back, 1.0); }
    let n = vec3<f32>(0.0, 1.0, 0.0);
    let v = normalize(globals.cam_pos.xyz - in.wpos);
    let lit = shadow_transmittance(0, in.wpos, n, 0.003, i32(globals.frame.w));
    let key = mix(1.0, lit, 0.40 * (1.0 - smoothstep(1.0, 1.95, r)));
    let pool = vec3<f32>(0.001, 0.016, 0.022) * exp(-r * r / 2.4) * refl_fade;
    var c = (back + pool) * key * mix(1.0, contact(in.wpos), refl_fade);
    // Planar reflection, roughness-blurred, Fresnel weighted. A glossy floor smears the mirror image mostly
    // vertically (the lobe is stretched along the view direction). Linear filtering merges neighbouring taps
    // of a 9 by 5 Gaussian into 5 by 3.
    if ((globals.flags.x & 0x80000000u) != 0u) {
        // One texel of the half-resolution reflection target is two screen pixels.
        let texel = globals.screen.zw * 2.0 * 0.22 * 4.5;
        var vertical = array<vec2<f32>, 5>(
            vec2<f32>(-3.315, 0.537), vec2<f32>(-1.417, 1.536), vec2<f32>(0.0, 1.0),
            vec2<f32>(1.417, 1.536), vec2<f32>(3.315, 0.537));
        var acc = vec3<f32>(0.0);
        var wsum = 0.0;
        for (var j = 0; j < 5; j = j + 1) {
            for (var i = -1; i <= 1; i = i + 1) {
                var w = vertical[j].y;
                if (i != 0) { w *= 0.264; }
                let o = vec2<f32>(f32(i) * texel.x, vertical[j].x * texel.y);
                acc += textureSampleLevel(reflect_tex, lin_sampler, uv + o, 0.0).rgb * w;
                wsum += w;
            }
        }
        // The mirror image is dim: Fresnel only (no roughness-independent floor term), soft-limited so that no
        // reflected highlight can form a bright patch under the hooves.
        let f = fresnel_schlick(dot(n, v), 0.04);
        let refl = acc / wsum;
        let refl_lim = refl / (vec3<f32>(1.0) + refl * 2.0);
        c += refl_lim * f * 0.55 * refl_fade;
    }
    return vec4<f32>(c, 1.0);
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

// The backdrop, drawn first in the main pass.
@fragment
fn fs_backdrop(in: TmOut) -> @location(0) vec4<f32> {
    return vec4<f32>(studio(in.clip.xy * globals.screen.zw), 1.0);
}

fn srgb_encode(c: vec3<f32>) -> vec3<f32> {
    let hi = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055;
    return select(hi, c * 12.92, c <= vec3<f32>(0.0031308));
}

fn srgb_decode(c: vec3<f32>) -> vec3<f32> {
    let hi = pow((max(c, vec3<f32>(0.0)) + 0.055) / 1.055, vec3<f32>(2.4));
    return select(hi, c / 12.92, c <= vec3<f32>(0.04045));
}

@fragment
fn fs_tonemap(in: TmOut) -> @location(0) vec4<f32> {
    let px = vec2<u32>(in.clip.xy);
    let hdr = textureLoad(hdr_tex, vec2<i32>(in.clip.xy), 0).rgb;
    // Dither against banding in the backdrop. The target is sRGB, so the noise goes into the encoded
    // value; no frame number, so a frame stays a function of its number.
    let noise = (hash_to_unit((px.x * 73856093u) ^ (px.y * 19349663u)) - 0.5) / 255.0;
    return vec4<f32>(srgb_decode(srgb_encode(film(hdr * globals.misc.x)) + noise), 1.0);
}
