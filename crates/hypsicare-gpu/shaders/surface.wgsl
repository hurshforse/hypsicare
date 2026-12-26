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
    @location(4) shaft: vec4<f32>, // feathers: shaft direction in the body frame; eye balls: gaze axis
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
        // The mirror pass goes without: the backlights' glint along a silhouette is a texel wide there.
        // The eye (kind 3) has its catch lights instead.
        var spec = 0.0;
        if (globals.misc.y <= 0.0 && material.kind != 3u) { spec = rect_specular(i, p, n, v, rough, f0); }
        c += (albedo * nl * (1.0 / PI) * 3.0 + vec3<f32>(spec)) * rad * trans;
    }
    return c;
}

// The cool room as a glossy surface mirrors it, looking along `r`: dark floor, teal horizon, pale ceiling.
fn room(r: vec3<f32>) -> vec3<f32> {
    let low = mix(vec3<f32>(0.010, 0.035, 0.055), vec3<f32>(0.045, 0.17, 0.21), smoothstep(-0.5, 0.05, r.y));
    return mix(low, vec3<f32>(0.34, 0.40, 0.47), smoothstep(0.05, 0.9, r.y));
}

// Horn and wet surfaces mirror the room, more towards their edges.
fn gloss(n: vec3<f32>, v: vec3<f32>, f0: f32, max_f: f32) -> vec3<f32> {
    let f = f0 + (max_f - f0) * pow(1.0 - clamp(dot(n, v), 0.0, 1.0), 4.0);
    return room(reflect(-v, n)) * f;
}

// Coverage of light `i`'s rectangle, `grow` times its size, along the ray from `p` towards `r`: a sharp
// catch light. `px` is the angle one pixel turns the mirrored ray through, so the edge never aliases.
fn catch_light(i: u32, p: vec3<f32>, r: vec3<f32>, grow: f32, px: f32) -> f32 {
    let l = globals.lights[i];
    let nl = l.axis.xyz;
    let denom = dot(r, nl);
    if (denom > -1e-3) { return 0.0; }
    let t = dot(l.pos.xyz - p, nl) / denom;
    if (t <= 0.0) { return 0.0; }
    let rel = p + r * t - l.pos.xyz;
    let size = vec2<f32>(l.pos.w, l.color.w) * grow;
    let at = abs(vec2<f32>(dot(rel, l.right.xyz), dot(rel, cross(nl, l.right.xyz)))) / size;
    let soft = clamp(vec2<f32>(0.7 * px * t) / size, vec2<f32>(0.12), vec2<f32>(1.0));
    let cov = vec2<f32>(1.0) - smoothstep(vec2<f32>(1.0) - soft, vec2<f32>(1.0) + soft, at);
    return cov.x * cov.y;
}

// The eyeball: the painted iris given depth, under a wet cornea with a catch light of the key and of the fill.
fn eye_light(p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, axis: vec3<f32>, paint: vec3<f32>) -> vec3<f32> {
    // Angle from the gaze: pupil to about 0.45, iris to 0.9.
    let a = acos(clamp(dot(n, axis), -1.0, 1.0));
    let iris = smoothstep(0.45, 0.55, a) * (1.0 - smoothstep(0.86, 0.98, a));
    // A dark rim, and light that entered opposite the key collects in the lower half of the iris.
    let key_dir = light_dir(KEY, p);
    let out = n - axis * dot(n, axis);
    let to_key = key_dir - axis * dot(key_dir, axis) + vec3<f32>(0.0, 0.6, 0.0);
    let lower = clamp(-dot(out, to_key) / max(length(out) * length(to_key), 1e-4), 0.0, 1.0);
    let albedo = paint * (1.0 - 0.55 * smoothstep(0.68, 0.90, a)) * (1.0 + iris * (0.9 * lower * lower - 0.14));
    let sky = mix(vec3<f32>(0.14, 0.18, 0.22), vec3<f32>(0.34, 0.45, 0.50), n.y * 0.5 + 0.5);
    var c = surface_light(p, n, v, albedo, 0.5, 0.0, 0.008) * 0.49 + albedo * sky;
    c += gloss(n, v, 0.012, 0.16);
    // One pixel turns the mirrored ray by twice the angle it covers of the ball (53 mm radius).
    let pixel = 2.0 * globals.cam_pos.w * distance(globals.cam_pos.xyz, p) * globals.screen.w;
    let px = 2.0 * pixel / 0.053;
    let r = reflect(-v, n);
    c += vec3<f32>(1.25, 1.18, 1.08) * catch_light(KEY, p, r, 1.15, px);
    c += vec3<f32>(0.34, 0.42, 0.52) * catch_light(1u, p, r, 0.7, px);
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
        let life = plume_life(u32(seed), merge);
        albedo = plume_pigment(albedo, u, ax, merge, life.bright);
        m = mix(m, 4.0, down);
        sheen *= life.sheen;
        // Shaft, 1.2 mm half width at the root to 0.25 mm at the tip, never fainter than its pixel share.
        let quill = mix(0.0012, 0.00025, u);
        let line = 1.0 - smoothstep(quill - 0.5 * across_px, quill + 0.5 * across_px, across);
        let shaft = line * min(1.0, 2.0 * quill / across_px) * (1.0 - smoothstep(0.82, 0.98, u));
        albedo = mix(albedo, albedo * 1.08 + vec3<f32>(0.03, 0.036, 0.016), shaft);
        // The shaft is a smooth rod: on a large feather it catches a fine line of light where its barbs do not.
        let rod = shaft * (1.0 - smoothstep(0.3, 0.7, merge));
        let lie = normalize(mix(barb, shaft_dir, rod));
        sheen *= 1.0 - shaft + 2.2 * rod;
        let thin = mix(0.35, 1.0, smoothstep(0.2, 1.0, ax)) * (1.0 - shaft) * (1.0 - 0.7 * down);
        let expose = plume_merge(plume_exposure(u, ax, cover), merge);
        c = plume_light(Plume(in.wpos, n, lie, v, albedo, expose, thin, m, sheen, life.hue, life.gloss,
            i32(globals.frame.w), 1));
        // Gold is silky: a band of light runs along the feather and slides across it as the animal turns.
        let honeyed = plume_honey(albedo);
        if (honeyed > 0.0 && !under) {
            let l = light_dir(KEY, in.wpos);
            let at = clamp(1.8 * dot(side, normalize(l + v)), -0.5, 0.5);
            let off = (x - at) / 0.24;
            // Never narrower than a pixel or so.
            let band = exp(-off * off) * min(1.0, 0.2 * half_width / across_px);
            let run = smoothstep(0.12, 0.45, u) * (1.0 - smoothstep(0.72, 0.98, u));
            c += vec3<f32>(0.42, 0.34, 0.13) * (honeyed * band * run * clamp(dot(n, l) + 0.35, 0.0, 1.0)) * expose;
        }
    } else if (material.kind == 3u) {
        // The eye balls carry their gaze axis where feathers carry their shaft.
        c = eye_light(in.wpos, top, v, normalize(in.shaft), encoded_color(in.color.rgb));
    } else {
        let albedo = encoded_color(in.color.rgb);
        // `attr` below the feathers' marks horn (`mascot::HORN`): beak and claws, less so the scaled skin.
        let horn = clamp(in.attr * 4.0, 0.0, 1.0);
        let rough = mix(material.rough, 0.33, horn);
        let rim = pow(1.0 - abs(clamp(dot(top, v), -1.0, 1.0)), 3.0);
        let key = surface_light(in.wpos, top, v, albedo, rough, material.f0 + 0.02 * horn, 0.008);
        let sky = mix(vec3<f32>(0.14, 0.18, 0.22), vec3<f32>(0.34, 0.45, 0.50), top.y * 0.5 + 0.5);
        // Neither edge light nor gloss in the mirror pass: one texel wide there, they only show its steps.
        let direct = globals.misc.y <= 0.0;
        c = key * 0.49 + albedo * sky + select(0.0, rim, direct) * vec3<f32>(0.014, 0.075, 0.088);
        // The lids (kind 4) are moist.
        let wet = select(horn, 0.3, material.kind == 4u);
        if (wet > 0.0 && direct) { c += gloss(top, v, 0.10, 0.65) * wet; }
    }
    if (globals.misc.y > 0.0) {
        // Mirror pass: colour and coverage fade together with height, and the floor blends by the coverage.
        let fade = 1.0 - smoothstep(0.04 * globals.misc.y, globals.misc.y, in.wpos.y);
        c *= fade;
        cov = fade;
    }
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

// How far a floor point lies from the soles (m), in the body frame: the first two `FLOOR_OCCLUDERS`.
fn from_soles(p: vec3<f32>) -> f32 {
    let a = globals.frame.y;
    let body = vec2<f32>(cos(a) * p.x - sin(a) * p.z, sin(a) * p.x + cos(a) * p.z);
    var capsules = FLOOR_OCCLUDERS;
    var d = 1e3;
    for (var i = 0; i < 2; i = i + 1) {
        let from_r = capsules[2 * i].xz;
        let ab = capsules[2 * i + 1].xz - from_r;
        let t = clamp(dot(body - from_r, ab) / max(dot(ab, ab), 1e-6), 0.0, 1.0);
        d = min(d, distance(body, from_r + ab * t));
    }
    return d;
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
    // The studio's soft boxes as the polish spreads them: a broad cool glow round the animal, long towards
    // the camera, gone well inside the fade radius. It does not turn: the lights do not.
    let spread = vec2<f32>(in.wpos.x - 0.15, in.wpos.z - 0.55) / vec2<f32>(1.35, 1.05);
    let glow = vec3<f32>(0.0032, 0.0290, 0.0400) * exp(-1.6 * dot(spread, spread)) * (1.0 - smoothstep(1.3, 2.3, r));
    var c = (back + pool + glow) * key * mix(1.0, contact(in.wpos), refl_fade);
    // Planar reflection of a polished floor: sharp where the soles touch, softer away from them. The floor
    // smears it mostly along the view, so mostly vertically.
    if ((globals.flags.x & 0x80000000u) != 0u) {
        let d = from_soles(in.wpos);
        let soft = smoothstep(0.02, 1.1, d);
        // Blur set in metres, but never under a texel of the half-resolution target (two screen pixels), or its
        // steps show, and at most two, with the rows staggered, or copies show. So it follows metres only over a
        // short stretch near the feet and is held to 1 to 2 texels further out: larger pictures are somewhat
        // sharper.
        let texels_per_m = globals.screen.y / (4.0 * globals.cam_pos.w * distance(globals.cam_pos.xyz, in.wpos));
        let step_t = clamp(vec2<f32>(0.008, 0.026) * soft * texels_per_m, vec2<f32>(1.0, 1.05), vec2<f32>(2.0, 1.7));
        let texel = globals.screen.zw * 2.0;
        var acc = vec4<f32>(0.0);
        var wsum = 0.0;
        for (var j = 0; j < 6; j = j + 1) {
            for (var i = 0; i < 4; i = i + 1) {
                // Rows staggered, so that a thin tip does not come out as a comb.
                let at = vec2<f32>(f32(i) - 1.75 + 0.5 * f32(j & 1), f32(j) - 2.5);
                let w = exp(-dot(at * at, vec2<f32>(0.35, 0.22)));
                acc += textureSampleLevel(reflect_tex, lin_sampler, uv + at * step_t * texel, 0.0) * w;
                wsum += w;
            }
        }
        // Premultiplied by the coverage: the image takes the floor's place rather than adding to its blue,
        // by the Fresnel term and less further out. Soft-limited so that no highlight forms a bright patch.
        // What lies far from the soles (the end of the tail) all but melts into the floor: it is thinner there
        // than the half-resolution image can hold, and would show its edge as teeth.
        // Seen from low down Fresnel nears 1: a weight above it would turn the floor's colour negative.
        let k = min(fresnel_schlick(dot(n, v), 0.04) * mix(2.25, 1.8, soft), 1.0)
            * (1.0 - 0.65 * smoothstep(1.0, 1.8, d)) * refl_fade;
        var refl = acc / wsum;
        // Barbs add colour but no coverage, so alone past a tip they would comb the floor: keep the image to
        // what a vane covers.
        refl *= smoothstep(0.0, 0.18, refl.a);
        // Skin mirrored thinly over the blue turns mauve: away from the soles it loses its warmth.
        let cool = vec3<f32>(min(refl.r, refl.g * 0.55), refl.g, max(refl.b, min(refl.r, refl.g) * 0.8));
        refl = vec4<f32>(mix(refl.rgb, cool, smoothstep(0.30, 0.65, soft)), refl.a);
        c = c * (1.0 - k * refl.a) + k * refl.rgb / (vec3<f32>(1.0) + refl.rgb);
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
