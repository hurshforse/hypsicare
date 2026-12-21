// Each lane has independent persistent state. A bounded quadratic recurrence
// keeps the FP32 units busy without streaming large buffers through VRAM.
@group(0) @binding(0) var<storage, read_write> state: array<vec4<f32>>;

@compute @workgroup_size(128)
fn heat(@builtin(global_invocation_id) id: vec3<u32>) {
    let i = id.x;
    let seed = fract(state[i] + f32(i & 1023u) / 1024.0);
    var a = seed + vec4<f32>(0.13, 0.27, 0.39, 0.51);
    var b = seed + vec4<f32>(0.24, 0.36, 0.48, 0.60);
    var c = seed + vec4<f32>(0.31, 0.43, 0.55, 0.67);
    var d = seed + vec4<f32>(0.45, 0.57, 0.69, 0.81);
    // For 0 < k < 2, k - x*x maps [-k,k] into itself.
    for (var step = 0u; step < 256u; step++) {
        a = fma(-a, a, vec4<f32>(1.91));
        b = fma(-b, b, vec4<f32>(1.93));
        c = fma(-c, c, vec4<f32>(1.95));
        d = fma(-d, d, vec4<f32>(1.97));
    }
    state[i] = (a + b) + (c + d);
}
