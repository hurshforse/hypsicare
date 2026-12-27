// Barb strands: ribbons expanded in the vertex shader (no geometry shader), lit as part of the feather they
// lie on, with shadow and reflection variants. `STRAND_BATCH` of them make one instance: a single strand is
// too small an instance for the hardware to run well.
// Concatenated after strand_rest.wgsl, the scene constants and common.wgsl.

@group(2) @binding(0) var<storage, read> roots: array<Root>;
@group(2) @binding(1) var<storage, read> disp: array<vec4<f32>>;

// Sheen exponent of the painted vane at viewing distance.
const BARB_SHEEN_EXPONENT: f32 = 28.0;

struct StrandOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) color_cov: vec4<f32>,   // the lit colour and the coverage
    @location(1) @interpolate(flat) seed: u32,
};

// The vane's normal (body frame) from the octahedral bytes of `flags`.
fn oct_normal(flags: u32) -> vec3<f32> {
    let e = unpack4x8snorm(flags >> 16u).xy;
    var n = vec3<f32>(e, 1.0 - abs(e.x) - abs(e.y));
    let t = max(-n.z, 0.0);
    n.x += select(t, -t, n.x >= 0.0);
    n.y += select(t, -t, n.y >= 0.0);
    return normalize(n);
}

struct Curve {
    p: vec3<f32>,   // body frame, metres
    d: vec3<f32>,   // derivative along the strand parameter
};

struct Displacement {
    value: vec4<f32>, // xyz offset, w the guide's length
    slope: vec3<f32>, // change of the offset per unit of the strand parameter
};

// A guide's displacement at `t`, between its two simulated vertices around `t`.
fn guide_displacement(g: u32, t: f32) -> Displacement {
    let segs = globals.flags.w;
    let f = clamp(t, 0.0, 1.0) * f32(segs);
    let k0 = min(u32(f), segs - 1u);
    let b = g * (segs + 1u) + k0;
    let d0 = disp[b];
    let d1 = disp[b + 1u];
    return Displacement(mix(d0, d1, f - f32(k0)), (d1.xyz - d0.xyz) * f32(segs));
}

// Point and derivative of a strand: the rest curve (without the down's crimp in the derivative) plus what its
// guides have moved.
fn strand_curve(r: Root, t: f32) -> Curve {
    var p = rest_point(r, t);
    var d = r.dir * r.len
        + (vec3<f32>(0.0, -1.0, 0.0) * (r.bend * r.len) + unpack4x8snorm(r.clump).xyz * 0.04) * (2.0 * t);
    // Flush barbs lie 0.3 mm above their vane.
    if ((r.flags & (FLAG_UNDERFUR | FLAG_DOWN)) == FLAG_UNDERFUR) { p += oct_normal(r.flags) * 0.0003; }
    let under = (r.flags & FLAG_UNDERFUR) != 0u;
    let plush = (r.flags & FLAG_DOWN) != 0u;
    // Plush stands free of the vane, so it moves with the guards.
    var bit = 1u;
    if (under && !plush) { bit = 2u; }
    if ((globals.flags.y & bit) != 0u) {
        let d0 = guide_displacement(r.guide0, t);
        let d1 = guide_displacement(r.guide1, t);
        let value = mix(d1.value, d0.value, r.guide_w);
        let scale = clamp(r.len / max(value.w, 1e-3), 0.0, 1.5);
        // A guide on an overlapping feather can be pushed out of a collision capsule. Bound its influence by
        // the length of the receiving barb; underfur may move much less, so that the flush barbs do not sink
        // into the vane.
        var reach = 0.6;
        if (under && !plush) { reach = 0.2; }
        var offset = value.xyz * scale;
        // Never into the vane it lies on: that part of the guide's movement is dropped.
        let vn = oct_normal(r.flags);
        let into = dot(offset, vn) < 0.0;
        if (into) { offset -= vn * dot(offset, vn); }
        let far = max(length(offset), 1e-6);
        let bound = min(1.0, (r.len * t * reach) / far);
        p += offset * bound;
        if (bound < 1.0) {
            d += (offset / far) * (r.len * reach);
        } else {
            var slope = mix(d1.slope, d0.slope, r.guide_w) * scale;
            if (into) { slope -= vn * min(dot(slope, vn), 0.0); }
            d += slope;
        }
    }
    return Curve(p, d);
}

// How far (m) behind itself a barb casts its shadow. A guard barb lies a millimetre or two over the feather
// below; at its own depth the fray would throw dark combs onto it.
const SHADOW_SINK: f32 = 0.02;

// Width of a guard barb (m), and how much of its length is drawn as it covers less of a pixel than the second
// share: down to `DRAWN_IN` at the first.
const GUARD_WIDTH: f32 = 1000.0e-6;
const DRAWN_IN: f32 = 0.6;
const DRAWN_IN_SHARE: vec2<f32> = vec2<f32>(0.3, 0.7);

// With multisampling a plush strand is drawn whole, never narrower than this share of a pixel, and tapers to a
// point: the samples it happens to cover are its coverage. Alpha-to-coverage gives every strand of one alpha the
// same samples, which showed as a dotted halo round the outline.
const PLUSH_MIN_PIX: f32 = 0.32;

// One vertex of a strand's ribbon.
struct Ribbon {
    clip: vec4<f32>,
    pw: vec3<f32>,      // world position on the strand's axis
    tw: vec3<f32>,      // unit tangent, world
    t: f32,             // strand parameter
    drawn_t: f32,       // the same, at the place this vertex is drawn: a shortened barb stops early
    cov: f32,           // share of its drawn width that the barb covers
};

// A barb that cannot show: its vane faces well away from the pass's eye (not the guard barbs of free quills,
// whose fringe shows from behind; barbs near a vane's edge have a looser limit), or, in the mirror pass, it lies
// above the height where the reflection has faded to nothing.
// A facing threshold of -1 or less draws every facing (comparisons only). Decided at the root, so that all of a
// ribbon goes together.
fn skipped(r: Root, eye: vec3<f32>) -> bool {
    var limit = globals.frame.z;
    // `col_tip.w` is |x| at the root (see `paint`).
    // Plush has the looser limit too: it stands far enough off its vane to show round the outline.
    if ((unpack4x8unorm(r.col_tip).w > EDGE_ROOT || (r.flags & FLAG_DOWN) != 0u) && limit > -1.0) { limit = EDGE_FACING; }
    // `coat::merge_bits`, five bits of the root's flags.
    else if (f32((r.flags >> 3u) & 31u) > MERGED_FROM * 31.0 && limit > -1.0) { limit = MERGED_FACING; }
    return r.len <= 0.0 || (globals.misc.y > 0.0 && r.pos.y > globals.misc.y) || ((r.flags & FLAG_FREE) == 0u
        && dot(to_world(oct_normal(r.flags)), normalize(eye - to_world(r.pos))) < limit);
}

// The eye of the pass: the camera, or the light of a shadow layer. The mirror pass is squashed, so its real eye
// lies further below the floor than `cam_pos`.
fn pass_eye() -> vec3<f32> {
    var eye = globals.cam_pos.xyz;
    if (globals.misc.y > 0.0) { eye.y = FLOOR_Y - (FLOOR_Y - eye.y) / REFLECTION_SQUASH; }
    return eye;
}

// `sink` moves the ribbon away from the eye of the pass (the light, for a shadow map). A guard barb that is much
// narrower than a pixel is shortened, so that it ends on its vane: past the edge it could only be dithered into
// dots.
fn ribbon(r: Root, vi: u32, sink: f32) -> Ribbon {
    let under = (r.flags & FLAG_UNDERFUR) != 0u;
    var segs = u32(globals.strand.x);
    if (under) { segs = u32(globals.strand.y); }
    let k = vi / 2u;
    let side_sign = f32(vi & 1u) * 2.0 - 1.0;
    var t = f32(k) / f32(segs);
    var drawn = 1.0;
    if (!under) {
        // By the footprint at the root, so that the whole barb agrees.
        let footprint = max(length(globals.cam_pos.xyz - to_world(r.pos)), 0.05) * 2.0 * globals.cam_pos.w
            * globals.screen.w * globals.strand.z;
        drawn = mix(DRAWN_IN, 1.0, smoothstep(DRAWN_IN_SHARE.x, DRAWN_IN_SHARE.y, GUARD_WIDTH / footprint));
    }
    let curve = strand_curve(r, t * drawn);
    let pw = to_world(curve.p);
    var tw = to_world(curve.d);
    let tl = length(tw);
    if (tl > 1e-7) { tw = tw / tl; } else { tw = vec3<f32>(0.0, -1.0, 0.0); }
    let to_cam = globals.cam_pos.xyz - pw;
    let dist = max(length(to_cam), 0.05);
    let view = to_cam / dist;
    var sd = cross(tw, view);
    let sl = length(sd);
    if (sl > 1e-6) { sd = sd / sl; } else { sd = normalize(cross(tw, vec3<f32>(0.0, 0.0, 1.0)) + vec3<f32>(1e-4, 0.0, 0.0)); }
    // Width: 1 mm guard (a barb with its barbules) / 50 um underfur, tapering to the tip, never thinner than
    // the pixel footprint.
    var w_real = GUARD_WIDTH;
    if ((r.flags & FLAG_DOWN) != 0u) { w_real = globals.misc.z; }
    else if (under) { w_real = 50.0e-6; }
    w_real = w_real * (1.0 - 0.65 * t);
    let pix = dist * 2.0 * globals.cam_pos.w * globals.screen.w * globals.strand.z;
    var w = max(w_real, pix);
    var cov = clamp(w_real / pix, globals.strand.w, 1.0);
    if ((r.flags & FLAG_DOWN) != 0u && globals.flags.z != 0u) {
        w = max(globals.misc.z, PLUSH_MIN_PIX * pix) * (1.0 - t * t);
        cov = 1.0;
    }
    let wp = pw + sd * (side_sign * 0.5 * w) - view * sink;
    return Ribbon(globals.view_proj * vec4<f32>(wp, 1.0), pw, tw, t, t * drawn, cov);
}

// What a point of a strand looks like: it is lit as part of its feather.
struct Paint {
    albedo: vec3<f32>,
    expose: f32,
    n: vec3<f32>,       // the visible side of the vane
    thin: f32,          // how much light comes through
    cov: f32,
    m: f32,             // sheen exponent
    sheen: f32,
    hue: f32,
    gloss: f32,
};

// Sheen exponent and strength of plush: a broad soft band across the strands.
const PLUSH_SHEEN_EXPONENT: f32 = 14.0;
const PLUSH_SHEEN: f32 = 1.5;
// Brightness of plush at the root, deep in the coat, and at the tip.
const PLUSH_DEPTH: vec2<f32> = vec2<f32>(0.68, 1.28);

// A plush strand: dark between the roots, light and translucent at the tips, so that the coat has depth and its
// outline glows against the rims.
fn paint_plush(r: Root, s: Ribbon, eye: vec3<f32>, u: f32, merge: f32, expose: f32, life: PlumeLife) -> Paint {
    let t = s.t;
    var albedo = plume_pigment(dec_color(r.col_root), mix(0.45, u, 0.4), 0.3, merge, life.bright);
    let own = hash_to_unit(r.seed) - 0.5;
    albedo *= mix(PLUSH_DEPTH.x, PLUSH_DEPTH.y, smoothstep(0.0, 0.85, t)) * (1.0 + 0.30 * own);
    var n = to_world(oct_normal(r.flags));
    // Rounded over the tuft: the tip turns the way the strand points.
    n = normalize(n + s.tw * (0.35 * t));
    if (dot(n, eye - s.pw) < 0.0) { n = normalize(n - 2.0 * dot(n, normalize(eye - s.pw)) * normalize(eye - s.pw)); }
    return Paint(albedo, mix(plume_merge(expose, merge), 1.0, 0.5 * t), n, mix(0.3, 1.0, t), s.cov, PLUSH_SHEEN_EXPONENT,
        PLUSH_SHEEN * t * (1.0 + 0.5 * own), life.hue + 0.10 * own, 0.5 * t);
}

fn paint(r: Root, s: Ribbon, eye: vec3<f32>) -> Paint {
    // Where this point lies on its feather.
    let along = unpack4x8unorm(r.col_tip); // u at the root and the end, exposure at the end, |x| at the root
    let u = mix(along.x, along.y, s.drawn_t);
    let ax = mix(along.w, f32(r.clump >> 24u) / 255.0, s.drawn_t);
    let expose = mix(unpack4x8unorm(r.col_root).a, along.z, s.drawn_t);
    let merge = f32((r.flags >> 3u) & 31u) / 31.0;
    // The feather's seed (see `coat::Root`), so that a barb agrees with its vane.
    let life = plume_life((r.flags >> 8u) & 0xffu, merge);
    var albedo = plume_pigment(dec_color(r.col_root), u, ax, merge, life.bright);
    var cov = s.cov;
    if ((r.flags & FLAG_DOWN) != 0u) { return paint_plush(r, s, eye, u, merge, expose, life); }
    if ((r.flags & FLAG_UNDERFUR) != 0u) {
        // Flush barbs leave the shaft free to be seen.
        cov *= smoothstep(0.0, 0.18, ax);
    }
    var n = to_world(oct_normal(r.flags));
    var sheen = 1.0;
    // Seen from behind the vane, as `fs_mesh` draws an underside.
    if (dot(n, eye - s.pw) < 0.0) {
        n = -n;
        albedo *= 0.75;
        sheen = 0.3;
    }
    let down = 1.0 - smoothstep(0.14, 0.26, u);
    let thin = mix(0.35, 1.0, smoothstep(0.2, 1.0, ax)) * (1.0 - 0.7 * down);
    return Paint(albedo, plume_merge(expose, merge), n, thin, cov, mix(BARB_SHEEN_EXPONENT, 4.0, down), sheen * life.sheen, life.hue,
        life.gloss);
}

fn strand_light(wpos: vec3<f32>, tangent: vec3<f32>, p: Paint) -> vec3<f32> {
    let v = normalize(globals.cam_pos.xyz - wpos);
    var c = plume_light(Plume(wpos, p.n, tangent, v, p.albedo, p.expose, p.thin, p.m, p.sheen, p.hue, p.gloss, 0, 0));
    // Reflection pass only: fade with height above the floor.
    if (globals.misc.y > 0.0) { c = c * (1.0 - smoothstep(0.04 * globals.misc.y, globals.misc.y, wpos.y)); }
    return c;
}

// Which strand a vertex of a batch belongs to and which vertex of its ribbon it is.
struct Addr {
    strand: u32,
    vertex: u32,
};

fn address(vi: u32, ii: u32) -> Addr {
    return Addr(ii * STRAND_BATCH + vi / STRAND_STRIDE, vi % STRAND_STRIDE);
}

// Strands are lit per vertex: they are a pixel or two wide, so lighting every fragment (and the helper
// invocations round it) cost most of a large frame. Every light takes a single shadow tap: the colour is
// interpolated between the vertices anyway, and millions of barbs average the steps out.
@vertex
fn vs_strand(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> StrandOut {
    var o: StrandOut;
    let at = address(vi, ii);
    // The last batch of a buffer is not full.
    if (at.strand >= arrayLength(&roots)) {
        o.clip = vec4<f32>(0.0);
        return o;
    }
    let r = roots[at.strand];
    let eye = pass_eye();
    if (skipped(r, eye)) {
        o.clip = vec4<f32>(0.0);
        return o;
    }
    let s = ribbon(r, at.vertex, 0.0);
    let p = paint(r, s, eye);
    o.clip = s.clip;
    // The coverage fades towards the tip, so that the fray ends softly. Multisampled plush ends by its shape.
    var fade = 1.0 - 0.6 * s.t;
    if ((r.flags & FLAG_DOWN) != 0u && globals.flags.z != 0u) { fade = 1.0; }
    o.color_cov = vec4<f32>(strand_light(s.pw, s.tw, p), p.cov * fade);
    o.seed = r.seed;
    return o;
}

// The shadow maps need only the shape.
@vertex
fn vs_strand_shadow(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> @builtin(position) vec4<f32> {
    let at = address(vi, ii);
    if (at.strand >= arrayLength(&roots)) { return vec4<f32>(0.0); }
    let r = roots[at.strand];
    if (skipped(r, pass_eye())) { return vec4<f32>(0.0); }
    return ribbon(r, at.vertex, SHADOW_SINK).clip;
}

// Coverage without alpha-to-coverage (single sample or reflection): a deterministic dither.
fn dithered_out(clip: vec4<f32>, cov: f32, seed: u32) -> bool {
    let px = vec2<u32>(clip.xy);
    return cov < hash_to_unit(px.x * 73856093u ^ px.y * 19349663u ^ seed);
}

// No `discard` where alpha-to-coverage does the work: the depth test stays early.
@fragment
fn fs_strand_cov(in: StrandOut) -> @location(0) vec4<f32> {
    return in.color_cov;
}

@fragment
fn fs_strand_dither(in: StrandOut) -> @location(0) vec4<f32> {
    if (dithered_out(in.clip, in.color_cov.a, in.seed)) { discard; }
    return vec4<f32>(in.color_cov.rgb, 1.0);
}
