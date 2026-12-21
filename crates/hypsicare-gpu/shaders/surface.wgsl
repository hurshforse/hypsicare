// Hypsi Bench sculpture, studio floor and filmic output.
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
    // Chevron-shaped barbs fan away from the raised rachis. Filter both
    // frequencies at grazing angles and as feathers turn away from camera.
    let x = in.color.a * 2.0 - 1.0;
    let u = in.attr - 1.0;
    let lateral = abs(x);
    let flow = u - 0.24*lateral + 0.095*x*x + 0.012*sin(17.0*u + x);
    let drift = sin(32.0*u + 1.4*x) * 0.28 + sin(61.0*u - 2.0*x) * 0.11;
    let phase = flow * 35.0 + drift + 0.16*sin(9.0*lateral + 18.0*u);
    let fine = phase * 3.73 + 0.21*sin(phase);
    let ribs = sin(phase*2.0*PI) * (1.0-smoothstep(0.12,0.62,fwidth(phase)));
    let filaments = sin(fine*2.0*PI) * (1.0-smoothstep(0.12,0.62,fwidth(fine)));
    let feather = in.attr >= 0.5;
    let aa = max(fwidth(x),0.002);
    let shaft = (1.0-smoothstep(0.008,0.038+aa,lateral))*min(1.0,0.08/aa)*(1.0-u);
    let grain = select(0.0, 0.18*ribs + 0.13*filaments + 0.65*shaft, feather);
    let dx = dpdx(in.wpos);
    let dy = dpdy(in.wpos);
    let along = dx*dpdy(x) - dy*dpdx(x);
    let tangent = along * inverseSqrt(max(dot(along,along),1e-16));
    let n = normalize(in.normal + tangent*grain*0.42);
    let v = normalize(globals.cam_pos.xyz - in.wpos);
    let albedo = encoded_color(in.color.rgb) * (1.0 + grain);
    let rough = select(0.43, 0.66, feather);
    let rim = pow(1.0 - abs(clamp(dot(n, v), -1.0, 1.0)), 3.0);
    let key = surface_light(in.wpos, n, v, albedo, rough, 0.018, 0.008);
    let sky = mix(vec3<f32>(0.14,0.18,0.22), vec3<f32>(0.34,0.45,0.50), n.y * 0.5 + 0.5);
    var c = key * 0.49 + albedo * sky + rim * vec3<f32>(0.014,0.075,0.088);
    if (feather) {
        let half_vector = normalize(v + light_dir(0u,in.wpos));
        let tilt = dot(tangent,half_vector);
        let sheen = pow(max(0.0,1.0-tilt*tilt),18.0);
        c += sqrt(albedo) * vec3<f32>(0.045,0.106,0.14) * sheen * (1.0 + grain);
    }
    if (globals.misc.y > 0.0) { c = c * (1.0 - smoothstep(0.04 * globals.misc.y, globals.misc.y, in.wpos.y)); }
    return vec4<f32>(c, 1.0);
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
    // Soft blue cyclorama with a teal pool of light behind the silhouette.
    let uv = in.clip.xy * globals.screen.zw;
    let d = (uv - vec2<f32>(0.52, 0.47)) * vec2<f32>(1.42, 1.1);
    let halo = exp(-7.0 * dot(d, d));
    let studio = vec3<f32>(0.002,0.009,0.032) + vec3<f32>(0.002,0.076,0.094)*halo;
    let subject = aces(hdr * globals.misc.x);
    return vec4<f32>(subject + studio * exp(-32.0 * max(hdr.r,max(hdr.g,hdr.b))), 1.0);
}
