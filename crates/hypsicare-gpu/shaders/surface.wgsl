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

// `spec_n` is the highlight's normal: `n`, or one bent to stretch the highlight along a claw.
fn surface_light(p: vec3<f32>, n: vec3<f32>, spec_n: vec3<f32>, v: vec3<f32>, albedo: vec3<f32>, rough: f32, f0: f32, shadow_lambda: f32) -> vec3<f32> {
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
        if (globals.misc.y <= 0.0 && material.kind != 3u) { spec = rect_specular(i, p, spec_n, v, rough, f0); }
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
// catch light with corners rounded by `corner` (share of its half size). `px` is the angle one pixel turns the
// mirrored ray through, so the edge never aliases.
fn catch_light(i: u32, p: vec3<f32>, r: vec3<f32>, grow: f32, corner: f32, px: f32) -> f32 {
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
    // 1 on the rounded rectangle's edge.
    let q = at - vec2<f32>(1.0 - corner);
    let edge = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) + 1.0 - corner;
    let w = max(soft.x, soft.y);
    return 1.0 - smoothstep(1.0 - w, 1.0 + w, edge);
}

// ---- eye -------------------------------------------------------------------------------------

const EYE_RADIUS: f32 = 0.053;
// The iris is a disc this far from the ball's centre towards the gaze, with this radius, both in ball radii.
const IRIS_DEPTH: f32 = 0.58;
const IRIS_RADIUS: f32 = 0.81;
const CORNEA_IOR: f32 = 1.336;

// The iris at `rr` (1 = its rim) and `turn` (angle round the gaze, in turns). `rr_px` is how much of `rr`
// one pixel covers; `fine` is 0 where detail is left out.
fn iris_paint(rr: f32, turn: f32, rr_px: f32, fine: f32) -> vec3<f32> {
    let turn_px = rr_px / (2.0 * PI * max(rr, 0.3));
    // Fibres bend a little on their way out. Every angular frequency is whole, so there is no seam.
    let bent = turn + 0.0040 * sin(9.0 * rr + 6.0 * PI * turn) + 0.0012 * sin(23.0 * rr + 22.0 * PI * turn);
    let fibre = 0.9 * (ring_noise(bent, 37u, rr * 2.0) - 0.5) * pattern_fade(37.0 * turn_px)
        + (ring_noise(bent, 79u, rr * 2.6) - 0.5) * pattern_fade(79.0 * turn_px)
        + 0.6 * (ring_noise(bent, 163u, rr * 3.2) - 0.5) * pattern_fade(163.0 * turn_px);
    var c = mix(vec3<f32>(0.50, 0.150, 0.008), vec3<f32>(1.0, 0.47, 0.034), clamp(0.52 + 1.7 * fibre * fine, 0.0, 1.0));
    // Crypts: dark gaps between the fibres in the outer half.
    let crypt = smoothstep(0.55, 0.85, ring_noise(bent + 0.3, 37u, rr * 3.6)) * smoothstep(0.54, 0.64, rr)
        * (1.0 - smoothstep(0.76, 0.86, rr));
    c *= 1.0 - 0.55 * crypt * fine * pattern_fade(37.0 * turn_px);
    // A fine furrow ring.
    c *= 1.0 - 0.22 * fine * pattern_fade(rr_px * 12.0) * (1.0 - smoothstep(0.0, 0.03, abs(rr - 0.74)));
    // Bright gold collarette with a ruffled border.
    let ruffle = (ring_noise(turn, 31u, 0.0) - 0.5) * pattern_fade(31.0 * turn_px);
    let border = 0.54 + 0.085 * ruffle * fine;
    let ring = 1.0 - smoothstep(border - 0.022, border + 0.022, rr);
    c = mix(c, vec3<f32>(1.0, 0.60, 0.040) * (0.95 + 0.85 * fibre * fine), ring);
    // Dark limbal ring, then the brown round the iris.
    c *= 1.0 - 0.25 * smoothstep(0.66, 0.86, rr);
    c = mix(c, vec3<f32>(0.040, 0.013, 0.003), smoothstep(0.82, 0.91, rr));
    c = mix(c, vec3<f32>(0.023, 0.010, 0.0052), smoothstep(0.98, 1.08, rr));
    // Pupil: its edge slightly soft and faintly uneven, with a warm shade just outside it.
    let pupil = 0.40 + 0.013 * (ring_noise(turn, 29u, 0.0) - 0.5) * fine;
    let soft = max(0.014, rr_px);
    c *= 1.0 - 0.3 * (1.0 - smoothstep(pupil, pupil + 0.07, rr));
    return mix(vec3<f32>(0.002, 0.0015, 0.0012), c, smoothstep(pupil - soft, pupil + soft, rr));
}

// The eyeball: an iris at depth behind a wet cornea, shaded from the upper lid, with a catch light of the key
// and of the fill.
fn eye_light(p: vec3<f32>, n: vec3<f32>, v: vec3<f32>, axis: vec3<f32>) -> vec3<f32> {
    let pixel = pixel_size(p);
    let fine = select(1.0, 0.0, globals.misc.y > 0.0);
    // The eye's own frame: `side` and `up` across the gaze.
    let side = unit_or(cross(vec3<f32>(0.0, 1.0, 0.0), axis), vec3<f32>(1.0, 0.0, 0.0));
    let up = cross(axis, side);
    // Refract the view ray at the cornea and meet the iris plane: the iris has depth and moves behind it.
    let ca = dot(n, axis);
    let t = refract(-v, n, 1.0 / CORNEA_IOR);
    let s = max((IRIS_DEPTH - ca) / min(dot(t, axis), -0.05), 0.0);
    let q = n + t * s - axis * IRIS_DEPTH; // from the iris centre, in ball radii
    let flat_q = vec2<f32>(dot(q, side), dot(q, up));
    // Behind the plane there is no iris.
    let rr = mix(1.15, length(flat_q) / IRIS_RADIUS, smoothstep(IRIS_DEPTH - 0.03, IRIS_DEPTH + 0.01, ca));
    let turn = atan2(flat_q.y, flat_q.x + 1e-6) / (2.0 * PI);
    var albedo = iris_paint(rr, turn, pixel / (IRIS_RADIUS * EYE_RADIUS), fine);
    // Light that entered opposite the key collects in the lower half of the iris.
    let key_dir = light_dir(KEY, p);
    let out = q - axis * dot(q, axis);
    let to_key = key_dir - axis * dot(key_dir, axis) + vec3<f32>(0.0, 0.6, 0.0);
    let lower = clamp(-dot(out, to_key) / max(length(out) * length(to_key), 1e-4), 0.0, 1.0);
    let in_iris = smoothstep(0.42, 0.55, rr) * (1.0 - smoothstep(0.82, 0.95, rr));
    albedo *= 0.74 * (1.0 + in_iris * (0.6 * lower * lower - 0.14));
    let sky = mix(vec3<f32>(0.14, 0.18, 0.22), vec3<f32>(0.34, 0.45, 0.50), n.y * 0.5 + 0.5);
    var c = surface_light(p, n, n, v, albedo, 0.5, 0.0, 0.008) * 0.49 + albedo * sky;
    c += gloss(n, v, 0.012, 0.16);
    // The upper lid's shadow lies over the top of the ball.
    let height = dot(n, up);
    c *= 1.0 - 0.76 * smoothstep(0.08, 0.66, height);
    // A wet line where the ball meets the lower lid, whose margin runs from 0.92 rad to 0.98 at the corners.
    let off_axis = acos(clamp(ca, -1.0, 1.0));
    let sn = max(sqrt(max(1.0 - ca * ca, 0.0)), 1e-3);
    let across = dot(n, side) / sn;
    let at = 0.885 + 0.05 * across * across;
    let width = max(0.014, pixel / EYE_RADIUS);
    let wet = (1.0 - smoothstep(0.0, width, abs(off_axis - at))) * min(1.0, 0.018 / width)
        * smoothstep(0.35, 0.85, -height / sn);
    c += vec3<f32>(0.26, 0.31, 0.34) * (wet * fine * (0.75 + 0.25 * sin(31.0 * across)));
    // One pixel turns the mirrored ray by twice the angle it covers of the ball.
    let px = 2.0 * pixel / EYE_RADIUS;
    let r = reflect(-v, n);
    c += vec3<f32>(1.25, 1.18, 1.08) * catch_light(KEY, p, r, 1.15, 0.55, px);
    c += vec3<f32>(0.34, 0.42, 0.52) * catch_light(1u, p, r, 0.7, 0.3, px);
    return c;
}

// ---- solid parts -----------------------------------------------------------------------------

// Part ids of the solid meshes (`plume.x`, written by mascot.rs).
const PART_CLAW: u32 = 1u;
const PART_SKIN: u32 = 2u;
const PART_BEAK: u32 = 3u;
const PART_SCUTE: u32 = 4u;

const SCALE_CELL: f32 = 0.007;

// What a fragment of a solid part knows of itself; every derivative is taken before the branches.
struct Solid {
    wpos: vec3<f32>,
    n: vec3<f32>,
    v: vec3<f32>,
    tan: vec3<f32>,  // along the part's centre line, root to tip
    t: f32,          // 0 at the root, 1 at the tip
    t_px: f32,       // change of `t` across a pixel
    n_px: f32,       // change of the normal across a pixel (rad)
    p_px: f32,       // metres a pixel covers
    fine: f32,       // 0 in the mirror pass
};

struct Look {
    albedo: vec3<f32>,
    n: vec3<f32>,
    spec_n: vec3<f32>,
    rough: f32,
    f0: f32,
    wet: f32,        // how much it mirrors the room
    glow: vec3<f32>, // light from within, added after lighting
};

// Pebbled scales: cellular noise in the body frame. Returns the nearest centre's offset from `p` (in cells),
// the gap to the second nearest, and the nearest cell's random number.
struct Cell {
    off: vec3<f32>,
    gap: f32,
    id: u32,
};

fn scale_cell(p: vec3<f32>) -> Cell {
    let base = vec3<i32>(floor(p));
    var d1 = 9.0;
    var d2 = 9.0;
    var best = Cell(vec3<f32>(0.0), 0.0, 0u);
    for (var k = -1; k <= 1; k = k + 1) {
        for (var j = -1; j <= 1; j = j + 1) {
            for (var i = -1; i <= 1; i = i + 1) {
                let c = base + vec3<i32>(i, j, k);
                let u = bitcast<vec3<u32>>(c);
                let h = hash_u32(u.x * 73856093u ^ u.y * 19349663u ^ u.z * 83492791u);
                let jit = vec3<f32>(vec3<u32>(h & 1023u, (h >> 10u) & 1023u, (h >> 20u) & 1023u)) / 1023.0;
                let off = vec3<f32>(c) + 0.15 + 0.7 * jit - p;
                let d = length(off);
                if (d < d1) {
                    d2 = d1;
                    d1 = d;
                    best.off = off;
                    best.id = h;
                } else if (d < d2) {
                    d2 = d;
                }
            }
        }
    }
    best.gap = d2 - d1;
    return best;
}

fn part_look(part: u32, s: Solid, albedo: vec3<f32>, horn: f32) -> Look {
    let rough = mix(material.rough, 0.33, horn);
    var o = Look(albedo, s.n, s.n, rough, material.f0 + 0.02 * horn, horn, vec3<f32>(0.0));
    if (part == 0u) { return o; }
    let t = s.t;
    // A frame round the centre line: `ang` is the angle of the surface's normal about it.
    let e1 = unit_or(cross(s.tan, to_world(vec3<f32>(0.0, 0.0, 1.0))), cross(s.tan, vec3<f32>(0.0, 1.0, 0.0)));
    let e2 = cross(e1, s.tan);
    let ang = atan2(dot(s.n, e2), dot(s.n, e1) + 1e-6);
    let round_dir = unit_or(cross(s.tan, s.n), e1); // towards growing `ang`
    let turn_px = s.n_px / (2.0 * PI);
    if (part == PART_CLAW) {
        // Fine lengthwise grooves: whole frequencies, so they close round the claw.
        let k0 = pattern_fade(13.0 * turn_px) * s.fine;
        let k1 = pattern_fade(29.0 * turn_px) * s.fine;
        let w = 1.3 * sin(3.0 * ang + 7.0 * t);
        let groove = 0.6 * k0 * sin(13.0 * ang + w) + 0.4 * k1 * sin(29.0 * ang + 2.0 * w);
        let slope = 0.6 * k0 * cos(13.0 * ang + w) + 0.4 * k1 * cos(29.0 * ang + 2.0 * w);
        o.n = normalize(s.n + round_dir * (0.22 * slope));
        o.albedo *= 1.0 + 0.16 * groove;
        // Growth bands near the root.
        let kg = pattern_fade(11.0 * s.t_px) * s.fine;
        o.albedo *= 1.0 + 0.16 * kg * sin(2.0 * PI * 11.0 * t + sin(2.0 * ang)) * (1.0 - smoothstep(0.15, 0.55, t));
        // A dark crescent where the horn leaves the skin.
        o.albedo *= 1.0 - 0.45 * (1.0 - smoothstep(0.04, 0.16 + 0.04 * cos(ang), t));
        // A tight highlight stretched along the claw: the normal gives way along the centre line.
        let h = normalize(light_dir(KEY, s.wpos) + s.v);
        o.spec_n = normalize(o.n + s.tan * (0.7 * dot(h - o.n, s.tan)));
        o.rough = 0.25;
        o.f0 = 0.05;
        o.wet = 0.75;
        // Thin horn lets warm light through towards the tip, at its edges.
        let edge = 1.0 - clamp(dot(s.n, s.v), 0.0, 1.0);
        o.glow = vec3<f32>(0.20, 0.085, 0.022) * (smoothstep(0.35, 0.95, t) * (0.25 + 0.75 * edge * edge));
    } else if (part == PART_SKIN) {
        o.rough = 0.42;
        o.wet = 0.22;
        let k = pattern_fade(0.9 * s.p_px / SCALE_CELL) * s.fine;
        if (k > 0.0) {
            let cell = scale_cell(to_body(s.wpos) / SCALE_CELL);
            // Each scale a small dome: the normal leans away from its centre.
            let off = to_world(cell.off);
            let lean = -(off - s.n * dot(off, s.n));
            o.n = normalize(s.n + lean * (0.8 * k));
            o.spec_n = o.n;
            let soft = max(s.p_px / SCALE_CELL, 0.03);
            let crease = 1.0 - smoothstep(0.08 - soft, 0.08 + soft, cell.gap);
            let r = vec2<f32>(hash_to_unit(cell.id), hash_to_unit(cell.id ^ 0x5bd1e995u)) - 0.5;
            // About zero mean, so that fading it does not change brightness.
            let value = (1.0 + 0.20 * r.x) * (1.0 - 0.45 * crease) * 1.06 - 1.0;
            let hue = vec3<f32>(0.10, -0.02, -0.08) * r.y;
            o.albedo *= vec3<f32>(1.0) + k * (vec3<f32>(value) + hue);
        }
    } else if (part == PART_SCUTE) {
        // Growth lines across, darker under the shield above, a pale worn edge at the tip.
        let k = pattern_fade(5.0 * s.t_px) * s.fine;
        o.albedo *= 1.0 + 0.055 * k * sin(2.0 * PI * 5.0 * t + 1.4 * sin(2.0 * ang));
        o.albedo *= mix(0.40, 0.92, smoothstep(0.25, 0.75, t));
        let worn = smoothstep(0.80, 0.96, t);
        o.albedo = mix(o.albedo, o.albedo * 1.22 + vec3<f32>(0.03, 0.026, 0.018), 0.8 * worn);
        o.rough = 0.36;
        o.wet = 0.35;
    } else if (part == PART_BEAK) {
        // Faint curved growth lines.
        let k = pattern_fade(17.0 * s.t_px) * s.fine;
        let line = sin(2.0 * PI * (17.0 * t + 0.9 * cos(ang) * cos(ang)) + 0.8 * sin(31.0 * t));
        o.albedo *= 1.0 + 0.030 * k * line;
        // Darker towards the tip and along the lower, cutting edge.
        o.albedo *= mix(vec3<f32>(1.0), vec3<f32>(0.66, 0.58, 0.50), smoothstep(0.62, 1.0, t));
        let under = smoothstep(0.35, 0.90, -s.n.y);
        o.albedo *= 1.0 - 0.28 * under;
        o.rough = 0.36;
        o.wet = 0.24;
    }
    return o;
}

fn encoded_color(c: vec3<f32>) -> vec3<f32> {
    return c * c;
}

// Weight of a pattern that runs through `cycles` periods across a pixel.
fn pattern_fade(cycles: f32) -> f32 {
    return 1.0 - smoothstep(0.25, 0.5, cycles);
}

// Metres one pixel covers at `p`, from the camera: needs no derivatives, so it may follow a branch.
fn pixel_size(p: vec3<f32>) -> f32 {
    return 2.0 * globals.cam_pos.w * distance(globals.cam_pos.xyz, p) * globals.screen.w;
}

// `a` normalised, or `b` normalised where `a` has no length.
fn unit_or(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let d = dot(a, a);
    if (d > 1e-10) { return a * inverseSqrt(d); }
    return b * inverseSqrt(max(dot(b, b), 1e-12));
}

// Value noise round a circle: `turn` in turns, `n` cells round it (whole, so there is no seam), `y` free (>= 0).
fn ring_noise(turn: f32, n: u32, y: f32) -> f32 {
    let x = fract(turn) * f32(n);
    let i = u32(x);
    let j = u32(y);
    let f = vec2<f32>(fract(x), fract(y));
    let w = f * f * (3.0 - 2.0 * f);
    let a = (i % n) + n * 131u;
    let b = ((i + 1u) % n) + n * 131u;
    let lo = mix(hash_to_unit(a + j * 9277u), hash_to_unit(b + j * 9277u), w.x);
    let hi = mix(hash_to_unit(a + (j + 1u) * 9277u), hash_to_unit(b + (j + 1u) * 9277u), w.x);
    return mix(lo, hi, w.y);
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
    // Barbules: short ticks slanting across each barb, `BARBULES` to a barb spacing along it. The second term
    // tilts them, by a whole number of ticks across a barb.
    let barb_gap = 0.5 * BARB_SPACING * scale;
    let p2 = BARBULES * across / (sin(phi) * barb_gap) + 2.0 * p1;
    // All derivatives before any branch.
    let k2 = detail_fade(vec2<f32>(dpdx(p2), dpdy(p2))) * select(1.0, 0.0, globals.misc.y > 0.0);
    let t_along = in.color.a;
    let t_px = fwidth(t_along);
    let n_px = length(fwidth(in.normal));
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
        let tick = sin(2.0 * PI * p2) * (0.6 + 0.4 * sin(2.0 * PI * p1));
        n = normalize(n + web + shaft_dir * (0.11 * k0 * cos(2.0 * PI * p0) + 0.13 * k1 * cos(2.0 * PI * p1))
            + barb * (0.09 * k2 * cos(2.0 * PI * p2)));
        // Some feathers show their barbs more than others.
        // Gold's brightness is compressed by the film curve: its barbs need more to show.
        let grain = (0.6 + 0.7 * fract(seed * 0.618)) * (1.0 + 0.8 * plume_honey(albedo));
        albedo *= 1.0 + grain * (0.065 * k0 * sin(2.0 * PI * p0) + 0.09 * k1 * sin(2.0 * PI * p1) + 0.055 * k2 * tick);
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
        // A round shaft: a light centre line with a thin darker groove either side.
        let flank = 1.0 - smoothstep(2.6 * quill - 0.5 * across_px, 2.6 * quill + 0.5 * across_px, across);
        let groove = max(flank - line, 0.0) * min(1.0, 2.0 * quill / across_px) * (1.0 - smoothstep(0.78, 0.95, u));
        albedo *= 1.0 - 0.20 * groove;
        albedo = mix(albedo, albedo * 1.14 + vec3<f32>(0.040, 0.048, 0.022), shaft);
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
            // Broken by the barbs it crosses.
            let ribbed = 1.0 + 0.35 * k1 * sin(2.0 * PI * p1);
            c += vec3<f32>(0.42, 0.34, 0.13) * (ribbed * honeyed * band * run * clamp(dot(n, l) + 0.35, 0.0, 1.0)) * expose;
        }
    } else if (material.kind == 3u) {
        // The eye balls carry their gaze axis where feathers carry their shaft.
        c = eye_light(in.wpos, top, v, normalize(in.shaft));
    } else {
        let albedo = encoded_color(in.color.rgb);
        // `attr` below the feathers' marks horn (`mascot::HORN`): beak and claws, less so the scaled skin.
        let horn = clamp(in.attr * 4.0, 0.0, 1.0);
        let part = u32(round(in.plume.x * 255.0));
        // Neither edge light nor gloss in the mirror pass: one texel wide there, they only show its steps.
        let direct = globals.misc.y <= 0.0;
        let tan = unit_or(in.shaft, vec3<f32>(1.0, 0.0, 0.0));
        let look = part_look(part, Solid(in.wpos, top, v, tan, clamp(t_along, 0.0, 1.0), t_px, n_px,
            pixel_size(in.wpos), select(0.0, 1.0, direct)), albedo, horn);
        let rim = pow(1.0 - abs(clamp(dot(top, v), -1.0, 1.0)), 3.0);
        let key = surface_light(in.wpos, look.n, look.spec_n, v, look.albedo, look.rough, look.f0, 0.008);
        let sky = mix(vec3<f32>(0.14, 0.18, 0.22), vec3<f32>(0.34, 0.45, 0.50), look.n.y * 0.5 + 0.5);
        c = key * 0.49 + look.albedo * sky + select(0.0, rim, direct) * vec3<f32>(0.014, 0.075, 0.088) + look.glow;
        // The lids (kind 4) are moist.
        let wet = select(look.wet, 0.3, material.kind == 4u);
        if (wet > 0.0 && direct) { c += gloss(look.n, v, 0.10, 0.65) * wet; }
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
const BARBULES: f32 = 6.0;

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
    let body = to_body(p);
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
