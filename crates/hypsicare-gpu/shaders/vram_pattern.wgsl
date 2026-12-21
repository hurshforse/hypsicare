// VRAM pattern test kernels (see docs/SHADERS.md). One storage buffer chunk is filled with a
// deterministic pattern, checked, and optionally walked with moving inversions.
// The expected value of every word is a pure function of its global word index, so no
// "expected" copy of the data is ever kept in VRAM: the whole budget is test memory.

struct Params {
    len_words: u32,   // words in this chunk binding
    stride: u32,      // threads per dispatch row (workgroups_x * 64)
    base_word: u32,   // global word index of word 0 of this chunk
    pattern: u32,     // 0 zeros, 1 ones, 2 0xAA.., 3 0x55.., 4 checkerboard, 5 address, 6 seeded random, 7 walking ones
    seed: u32,
    invert: u32,      // 1: expected value is the bitwise complement of the pattern
    descending: u32,  // 1: thread i handles word len-1-i (reverses the walk order)
    _pad: u32,
};

struct Result {
    count: atomic<u32>,
    recorded: atomic<u32>,
    first_index: atomic<u32>,
    _pad: u32,
    records: array<vec4<u32>, 16>,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read_write> data: array<u32>;
@group(0) @binding(2) var<storage, read_write> result: Result;

fn mix(x: u32) -> u32 {
    var h = x;
    h ^= h >> 16u;
    h *= 0x7feb352du;
    h ^= h >> 15u;
    h *= 0x846ca68bu;
    h ^= h >> 16u;
    return h;
}

fn pattern_word(idx: u32) -> u32 {
    var v = 0u;
    switch params.pattern {
        case 0u: { v = 0u; }
        case 1u: { v = 0xffffffffu; }
        case 2u: { v = 0xaaaaaaaau; }
        case 3u: { v = 0x55555555u; }
        case 4u: {
            // Checkerboard across words and rows of 1024 words: neighbouring cells always differ.
            if (((idx + (idx >> 10u)) & 1u) == 0u) { v = 0xaaaaaaaau; } else { v = 0x55555555u; }
        }
        case 5u: { v = idx; }
        case 6u: { v = mix(idx ^ (params.seed * 0x9e3779b9u)); }
        default: { v = 1u << (idx & 31u); }
    }
    return v;
}

fn expected_word(idx: u32) -> u32 {
    let v = pattern_word(idx);
    if (params.invert != 0u) { return ~v; }
    return v;
}

fn slot_of(gid: vec3<u32>) -> u32 {
    let t = gid.y * params.stride + gid.x;
    if (params.descending != 0u) { return params.len_words - 1u - t; }
    return t;
}

fn in_range(gid: vec3<u32>) -> bool {
    return gid.y * params.stride + gid.x < params.len_words;
}

fn report(i: u32, got: u32, exp: u32) {
    atomicAdd(&result.count, 1u);
    atomicMin(&result.first_index, i + params.base_word);
    let s = atomicAdd(&result.recorded, 1u);
    if (s < 16u) {
        result.records[s] = vec4<u32>(i + params.base_word, got, exp, 0u);
    }
}

@compute @workgroup_size(64)
fn fill_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (!in_range(gid)) { return; }
    let i = slot_of(gid);
    data[i] = expected_word(i + params.base_word);
}

@compute @workgroup_size(64)
fn check_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (!in_range(gid)) { return; }
    let i = slot_of(gid);
    let e = expected_word(i + params.base_word);
    let g = data[i];
    if (g != e) { report(i, g, e); }
}

// Verify the current polarity, then write the opposite one (one parallel inversion step).
@compute @workgroup_size(64)
fn flip_check_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if (!in_range(gid)) { return; }
    let i = slot_of(gid);
    let e = expected_word(i + params.base_word);
    let g = data[i];
    if (g != e) { report(i, g, e); }
    data[i] = ~e;
}
