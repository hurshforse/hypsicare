// Strand ribbons: vertex expansion (no geometry shader), dual-lobe hair shading, shadow/reflection variants.
// Concatenated after strand_rest.wgsl and common.wgsl.

@group(2) @binding(0) var<storage, read> roots: array<Root>;
@group(2) @binding(1) var<storage, read> disp: array<vec4<f32>>;

struct StrandOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) wpos: vec3<f32>,
    @location(1) tangent: vec3<f32>,
    @location(2) side: vec3<f32>,
    @location(3) uv: vec4<f32>,                  // x across (-1..1), y along (0..1), z coverage, w unused
    @location(4) @interpolate(flat) c_root: u32,
    @location(5) @interpolate(flat) c_tip: u32,
    @location(6) @interpolate(flat) seed: u32,
};

fn guide_displacement(g: u32, t: f32) -> vec4<f32> {
    let segs = globals.flags.w;
    let f = clamp(t, 0.0, 1.0) * f32(segs);
    let k0 = min(u32(f), segs - 1u);
    let fr = f - f32(k0);
    let b = g * (segs + 1u) + k0;
    return mix(disp[b], disp[b + 1u], fr);
}

fn strand_point(r: Root, t: f32) -> vec3<f32> {
    var p = rest_point(r, t);
    var under = (r.flags & FLAG_UNDERFUR) != 0u;
    var bit = 1u;
    if (under) { bit = 2u; }
    if ((globals.flags.y & bit) != 0u) {
        let d0 = guide_displacement(r.guide0, t);
        let d1 = guide_displacement(r.guide1, t);
        let d = mix(d1, d0, r.guide_w);
        let scale = clamp(r.len / max(d.w, 1e-3), 0.0, 1.5);
        // A guide on an overlapping feather can be pushed out of a collision
        // capsule. Bound its influence by the length of the receiving barb.
        let offset = d.xyz * scale;
        p += offset * min(1.0, (r.len * t * 0.6) / max(length(offset), 1e-6));
    }
    return p;
}

fn build_strand(vi: u32, ii: u32) -> StrandOut {
    var o: StrandOut;
    let r = roots[ii];
    if (r.len <= 0.0) {
        o.clip = vec4<f32>(0.0, 0.0, 0.0, 0.0);
        o.wpos = vec3<f32>(0.0);
        o.tangent = vec3<f32>(0.0, 1.0, 0.0);
        o.side = vec3<f32>(1.0, 0.0, 0.0);
        o.uv = vec4<f32>(0.0);
        o.c_root = 0u;
        o.c_tip = 0u;
        o.seed = 0u;
        return o;
    }
    let under = (r.flags & FLAG_UNDERFUR) != 0u;
    var segs = u32(globals.strand.x);
    if (under) { segs = u32(globals.strand.y); }
    let k = vi / 2u;
    let side_sign = f32(vi & 1u) * 2.0 - 1.0;
    let dt = 1.0 / f32(segs);
    let t = f32(k) * dt;
    let p = strand_point(r, t);
    let pa = strand_point(r, max(t - dt, 0.0));
    let pb = strand_point(r, min(t + dt, 1.0));
    let tb = pb - pa;
    let pw = to_world(p);
    var tw = to_world(tb);
    let tl = length(tw);
    if (tl > 1e-7) { tw = tw / tl; } else { tw = vec3<f32>(0.0, -1.0, 0.0); }
    let to_cam = globals.cam_pos.xyz - pw;
    let dist = max(length(to_cam), 0.05);
    let view = to_cam / dist;
    var sd = cross(tw, view);
    let sl = length(sd);
    if (sl > 1e-6) { sd = sd / sl; } else { sd = normalize(cross(tw, vec3<f32>(0.0, 0.0, 1.0)) + vec3<f32>(1e-4, 0.0, 0.0)); }
    // Width: 90 um guard / 50 um underfur, tapering to the tip, never thinner than the pixel footprint.
    var w_real = 90.0e-6;
    if (under) { w_real = 50.0e-6; }
    w_real = w_real * (1.0 - 0.65 * t);
    let pix = dist * 2.0 * globals.cam_pos.w * globals.screen.w * globals.strand.z;
    let w = max(w_real, pix);
    let cov = clamp(w_real / pix, globals.strand.w, 1.0);
    let wp = pw + sd * (side_sign * 0.5 * w);
    o.clip = globals.view_proj * vec4<f32>(wp, 1.0);
    o.wpos = pw;
    o.tangent = tw;
    o.side = sd;
    o.uv = vec4<f32>(side_sign, t, cov, 0.0);
    o.c_root = r.col_root;
    o.c_tip = r.col_tip;
    o.seed = r.seed;
    return o;
}

@vertex
fn vs_strand(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> StrandOut {
    return build_strand(vi, ii);
}

// Dual-lobe hair shading (Marschner tradition via shifted-tangent lobes).
fn hair_shade(in: StrandOut) -> vec3<f32> {
    let t_hair = in.uv.y;
    let tw = normalize(in.tangent);
    let to_cam = globals.cam_pos.xyz - in.wpos;
    let v = normalize(to_cam);
    // Cylinder normal across the ribbon.
    let nv = normalize(v - tw * dot(v, tw));
    let u = clamp(in.uv.x, -1.0, 1.0);
    let n = normalize(nv * sqrt(max(1.0 - u * u, 0.0)) + in.side * u);
    let root_c = dec_color(in.c_root);
    let tip_c = dec_color(in.c_tip);
    let base = mix(root_c, tip_c, smoothstep(0.0, 1.0, t_hair));
    let rnd = hash_to_unit(in.seed);
    let rnd2 = hash_to_unit(in.seed ^ 0x9e3779b9u);
    // Root ambient occlusion: normalised strand parameter.
    // Hair near the dark floor also sees less of the room: a soft ground occlusion over the lowest 55 cm.
    let ground_ao = mix(0.5, 1.0, smoothstep(0.02, 0.55, in.wpos.y));
    let ao = mix(0.22, 1.0, smoothstep(0.0, 0.65, t_hair)) * ground_ao;
    var out_c = vec3<f32>(0.0);
    for (var i = 0u; i < 5u; i = i + 1u) {
        let rad = light_radiance(i, in.wpos);
        if (rad.x + rad.y + rad.z <= 0.0) { continue; }
        let l = light_dir(i, in.wpos);
        var trans = 1.0;
        let layer = shadow_layer_of(i);
        // The rim lights shine through the outer strands (deeper optical-depth scale), so the silhouette glows
        // while the strands behind them stay in shadow.
        let is_rim = (i == RIM_L || i == RIM_R);
        var lambda = 0.022;
        if (is_rim) { lambda = 0.03; }
        if (layer >= 0) { trans = shadow_transmittance(layer, in.wpos, n, lambda); }
        // Kajiya-Kay diffuse with a multiple-scattering tint.
        let tl = dot(tw, l);
        let kk = sqrt(max(1.0 - tl * tl, 0.0));
        let wrap = clamp((dot(n, l) + 0.45) / 1.45, 0.0, 1.0);
        let diffuse = base * (0.55 * kk + 0.45 * wrap) * 0.72;
        // R lobe (white, shifted toward the root) and TRT lobe (tinted, shifted toward the tip).
        let h = normalize(l + v);
        let sh_r = -0.08 + 0.10 * (rnd - 0.5);
        let sh_t = 0.14 + 0.12 * (rnd2 - 0.5);
        let t1 = normalize(tw + n * sh_r);
        let t2 = normalize(tw + n * sh_t);
        let s1 = sqrt(max(1.0 - pow(dot(t1, h), 2.0), 0.0));
        let s2 = sqrt(max(1.0 - pow(dot(t2, h), 2.0), 0.0));
        let spec_r = pow(s1, 140.0) * 0.06;
        var spec_t = vec3<f32>(0.0);
        if (globals.frame.w >= 1.0) {
            spec_t = sqrt(base) * pow(s2, 38.0) * (0.35 + 0.65 * rnd2) * 0.16;
        }
        // Forward scattering: light behind the strand glows through the outer centimetres.
        let fwd = pow(clamp(dot(v, -l), 0.0, 1.0), 3.0) * (1.0 - abs(tl) * 0.6);
        var glow = sqrt(base) * fwd * 0.45;
        if (is_rim) { glow = vec3<f32>(0.0); }
        let lit = (diffuse + vec3<f32>(spec_r) + spec_t + glow) * max(dot(n, l) * 0.5 + 0.5, 0.0);
        out_c += lit * rad * trans;
        if (is_rim) {
            // Transmission through the outer strands: strong, warm and tip-weighted, so the outline of the
            // dark coat lights up. It is not scaled by n.l, because the cylinder normal faces the camera
            // while the light is behind the strand.
            let rim_fwd = pow(clamp(dot(v, -l), 0.0, 1.0), 2.0) * (1.0 - abs(tl) * 0.5);
            // Light passing through a pale hair is absorbed before it leaves the fibre: the transmitted tint
            // is capped at the luminance of the tan tips of the dark coat, so the muted grey-tan stockings glow with the rest of the rim instead of burning out.
            let tb = base * min(1.0, 0.022 / max(dot(base, vec3<f32>(0.3, 0.55, 0.15)), 1e-4));
            let rim_glow = (tb * 2.0 + vec3<f32>(0.022, 0.02, 0.018)) * rim_fwd * 1.2
                * (0.35 + 0.65 * smoothstep(0.05, 0.8, t_hair));
            out_c += rim_glow * rad * trans;
        }
    }
    // Faint ambient so the blacks stay black but not dead.
    out_c = out_c * 0.53 + base * 0.24;
    return out_c * ao;
}

struct FragOut {
    @location(0) color: vec4<f32>,
};

@fragment
fn fs_strand(in: StrandOut) -> FragOut {
    var o: FragOut;
    var c = hair_shade(in);
    var a = in.uv.z;
    if (globals.flags.z == 0u) {
        // No alpha-to-coverage (single sample or reflection): deterministic dither instead.
        let px = vec2<u32>(in.clip.xy);
        let h = hash_to_unit(px.x * 73856093u ^ px.y * 19349663u ^ in.seed);
        if (a < h) { discard; }
        a = 1.0;
    }
    // Reflection pass only: fade with height above the floor.
    if (globals.misc.y > 0.0) { c = c * (1.0 - smoothstep(0.04 * globals.misc.y, globals.misc.y, in.wpos.y)); }
    o.color = vec4<f32>(c, a);
    return o;
}
