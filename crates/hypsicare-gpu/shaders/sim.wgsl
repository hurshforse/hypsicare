// Fur simulation: one thread per guide hair (TressFX-style, see docs/SHADERS.md).
// Concatenated after strand_rest.wgsl. Simulation runs in the turntable's body frame.

struct SimParams {
    time: f32,
    dt: f32,
    angle: f32,
    omega: f32,
    guide_count: u32,
    segs: u32,
    reset: u32,
    iterations: u32,
    global_stiff: f32,
    local_stiff: f32,
    damping: f32,
    drag: f32,
    gravity_scale: f32,
    ncolliders: u32,
    stride: u32,
    _pad: u32,
    wind: vec4<f32>,                  // x base speed, y gust speed, z gust period (s), w spatial frequency
    colliders: array<vec4<f32>, 64>,  // pairs: (a.xyz, radius), (b.xyz, 0)
};

@group(0) @binding(0) var<uniform> sim: SimParams;
@group(0) @binding(1) var<storage, read> guide_roots: array<Root>;
@group(0) @binding(2) var<storage, read_write> gpos: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> gprev: array<vec4<f32>>;
@group(0) @binding(4) var<storage, read_write> gdisp: array<vec4<f32>>;

const MAX_VERTS: u32 = 13u;

fn rot_y(v: vec3<f32>, a: f32) -> vec3<f32> {
    let c = cos(a);
    let s = sin(a);
    return vec3<f32>(c * v.x + s * v.z, v.y, -s * v.x + c * v.z);
}

// Divergence-free "studio air": the curl of a sinusoidal vector potential, two octaves,
// drifting slowly, with a gust every `wind.z` seconds.
fn studio_air(p: vec3<f32>, t: f32) -> vec3<f32> {
    let f1 = sim.wind.w;
    let f2 = sim.wind.w * 2.3;
    let u1 = vec3<f32>(cos(f1 * p.z + 0.31 * t + 1.0), cos(f1 * p.x + 0.23 * t + 2.0), cos(f1 * p.y + 0.27 * t + 4.0));
    let u2 = vec3<f32>(cos(f2 * p.z - 0.53 * t + 3.0), cos(f2 * p.x - 0.41 * t + 0.5), cos(f2 * p.y - 0.47 * t + 5.0));
    let pulse = smoothstep(0.7, 1.0, 0.5 + 0.5 * sin(TAU * t / sim.wind.z));
    let speed = sim.wind.x + (sim.wind.y - sim.wind.x) * pulse;
    return (u1 * 0.7 + u2 * 0.3) * speed;
}

fn collide(x: vec3<f32>) -> vec3<f32> {
    var p = x;
    for (var i = 0u; i < sim.ncolliders; i = i + 1u) {
        let a4 = sim.colliders[i * 2u];
        let b4 = sim.colliders[i * 2u + 1u];
        let a = a4.xyz;
        let ab = b4.xyz - a;
        let h = clamp(dot(p - a, ab) / max(dot(ab, ab), 1e-8), 0.0, 1.0);
        let c = a + ab * h;
        let d = p - c;
        let dl = length(d);
        if (dl < a4.w) {
            p = c + d * (a4.w / max(dl, 1e-6));
        }
    }
    return p;
}

@compute @workgroup_size(64)
fn sim_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let g = gid.y * sim.stride + gid.x;
    if (g >= sim.guide_count) { return; }
    let segs = sim.segs;
    let base = g * (segs + 1u);
    let root = guide_roots[g];
    var rest: array<vec3<f32>, 13>;
    for (var k = 0u; k <= segs; k = k + 1u) {
        rest[k] = rest_point(root, f32(k) / f32(segs));
    }
    if (sim.reset != 0u) {
        for (var k = 0u; k <= segs; k = k + 1u) {
            gpos[base + k] = vec4<f32>(rest[k], 0.0);
            gprev[base + k] = vec4<f32>(rest[k], 0.0);
            gdisp[base + k] = vec4<f32>(0.0, 0.0, 0.0, root.len);
        }
        return;
    }
    var p: array<vec3<f32>, 13>;
    var q: array<vec3<f32>, 13>;
    var seglen: array<f32, 13>;
    for (var k = 0u; k <= segs; k = k + 1u) {
        p[k] = gpos[base + k].xyz;
        q[k] = gprev[base + k].xyz;
        if (k > 0u) { seglen[k] = length(rest[k] - rest[k - 1u]); }
    }
    let dt = sim.dt;
    let gravity_b = vec3<f32>(0.0, -9.81 * sim.gravity_scale, 0.0);
    var np: array<vec3<f32>, 13>;
    np[0] = rest[0];
    for (var k = 1u; k <= segs; k = k + 1u) {
        let x = p[k];
        let vel = (x - q[k]) * sim.damping;
        let wp = rot_y(x, sim.angle);
        let wind = studio_air(wp, sim.time);
        let surf = sim.omega * vec3<f32>(wp.z, 0.0, -wp.x); // omega * (y_hat x r)
        let rel_b = rot_y(wind - surf, -sim.angle);
        let acc = gravity_b + sim.drag * rel_b;
        var xn = x + vel + acc * (dt * dt);
        // Global shape: stiff at the root, soft at the tip.
        let tk = f32(k) / f32(segs);
        let gs = sim.global_stiff * (1.0 - tk) * (1.0 - tk);
        xn = xn + (rest[k] - xn) * gs;
        // Local shape: keep each segment's rest direction relative to its parent.
        let target_p = np[k - 1u] + (rest[k] - rest[k - 1u]);
        xn = xn + (target_p - xn) * sim.local_stiff;
        np[k] = xn;
    }
    for (var it = 0u; it < sim.iterations; it = it + 1u) {
        for (var k = 1u; k <= segs; k = k + 1u) {
            let d = np[k] - np[k - 1u];
            let dl = max(length(d), 1e-7);
            np[k] = np[k - 1u] + d * (seglen[k] / dl);
        }
        for (var k = 1u; k <= segs; k = k + 1u) {
            np[k] = collide(np[k]);
        }
    }
    for (var k = 0u; k <= segs; k = k + 1u) {
        gprev[base + k] = vec4<f32>(p[k], 0.0);
        gpos[base + k] = vec4<f32>(np[k], 0.0);
        gdisp[base + k] = vec4<f32>(np[k] - rest[k], root.len);
    }
}
