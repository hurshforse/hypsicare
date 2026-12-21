// Known-answer compute workloads for the GPU compute test (see docs/SHADERS.md).
// All arithmetic is u32 with wrapping semantics (WGSL defines unsigned overflow as wrapping), so every
// result is bit-exactly reproducible on the CPU. No floats are used anywhere in this file.

struct Params {
    count: u32,      // number of output elements (hash/modmul) or n*n (matmul)
    rounds: u32,     // rounds of the hash / modmul chain
    salt: u32,       // per-run salt
    n: u32,          // matrix dimension (matmul)
    stride: u32,     // total threads per dispatch row (workgroups_x * 64)
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read_write> out_buf: array<u32>;
@group(0) @binding(2) var<storage, read_write> mat_a: array<u32>;
@group(0) @binding(3) var<storage, read_write> mat_b: array<u32>;

// "lowbias32" integer hash (Chris Wellons).
fn mix(x: u32) -> u32 {
    var h = x;
    h ^= h >> 16u;
    h *= 0x7feb352du;
    h ^= h >> 15u;
    h *= 0x846ca68bu;
    h ^= h >> 16u;
    return h;
}

fn rotl5(x: u32) -> u32 {
    return (x << 5u) | (x >> 27u);
}

fn linear_index(gid: vec3<u32>) -> u32 {
    return gid.y * params.stride + gid.x;
}

// out[i] = hash chain of `rounds` rounds seeded with i ^ salt.
@compute @workgroup_size(64)
fn hash_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = linear_index(gid);
    if (i >= params.count) { return; }
    var acc = i ^ params.salt;
    for (var r = 0u; r < params.rounds; r = r + 1u) {
        acc = mix(acc + r * 0x9e3779b9u) ^ rotl5(acc);
    }
    out_buf[i] = acc;
}

// out[i] = chain of acc <- (acc*acc + c_r) mod 65521, a prime below 2^16 so the product fits in u32.
@compute @workgroup_size(64)
fn modmul_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = linear_index(gid);
    if (i >= params.count) { return; }
    var acc = (i ^ params.salt) % 65521u;
    for (var r = 0u; r < params.rounds; r = r + 1u) {
        let c = (r * 40503u + 1u) % 65521u;
        acc = (acc * acc + c) % 65521u;
    }
    out_buf[i] = acc;
}

// Fills the two input matrices with hashed values (count = n*n).
@compute @workgroup_size(64)
fn fill_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = linear_index(gid);
    if (i >= params.count) { return; }
    mat_a[i] = mix(i ^ params.salt);
    mat_b[i] = mix((i * 3u + 1u) ^ (params.salt * 0x85ebca6bu));
}

// C = A * B with wrapping u32 arithmetic (fixed-point without a scale: the low 32 bits of the exact product).
@compute @workgroup_size(64)
fn matmul_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = linear_index(gid);
    if (i >= params.count) { return; }
    let row = i / params.n;
    let col = i % params.n;
    var acc = 0u;
    for (var k = 0u; k < params.n; k = k + 1u) {
        acc += mat_a[row * params.n + k] * mat_b[k * params.n + col];
    }
    out_buf[i] = acc;
}
