// On-GPU verification: counts words where `got` differs from `expected` and records the first
// 16 mismatches (index, got, expected). Shared by the compute test and the VRAM test.

struct Params {
    len: u32,     // number of u32 words to compare
    stride: u32,  // threads per dispatch row (workgroups_x * 64)
    base: u32,    // index offset added to reported locations
    _pad: u32,
};

struct Result {
    count: atomic<u32>,      // total mismatching words
    recorded: atomic<u32>,   // slots handed out (may exceed 16)
    first_index: atomic<u32>, // smallest mismatching index (0xFFFFFFFF if none)
    _pad: u32,
    records: array<vec4<u32>, 16>, // (index + base, got, expected, 0)
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var<storage, read> got: array<u32>;
@group(0) @binding(2) var<storage, read> expected: array<u32>;
@group(0) @binding(3) var<storage, read_write> result: Result;

@compute @workgroup_size(64)
fn verify_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let i = gid.y * params.stride + gid.x;
    if (i >= params.len) { return; }
    let g = got[i];
    let e = expected[i];
    if (g != e) {
        atomicAdd(&result.count, 1u);
        atomicMin(&result.first_index, i + params.base);
        let slot = atomicAdd(&result.recorded, 1u);
        if (slot < 16u) {
            result.records[slot] = vec4<u32>(i + params.base, g, e, 0u);
        }
    }
}
