# Shaders of `hypsicare-gpu`

All shaders are WGSL under `crates/hypsicare-gpu/shaders/` and are compiled at runtime through wgpu (naga),
so one source serves Vulkan, and, through eframe's device, whatever backend the application runs on.
WGSL has no `#include`: the Rust side concatenates files in a fixed order (listed per module below).
Nothing here is copied from another project; the technique references are given for orientation only.

| File | Used by | Stage |
|---|---|---|
| `strand_rest.wgsl` | strand, sim | shared declarations |
| `common.wgsl` | strand, surface | shared declarations |
| `strands.wgsl` | Hypsi Bench | vertex + fragment |
| `surface.wgsl` | Hypsi Bench | vertex + fragment |
| `sim.wgsl` | Hypsi Bench | compute |
| `compute_workloads.wgsl` | GPU compute test | compute |
| `heat.wgsl` | GPU heat stress | compute |
| `verify.wgsl` | GPU compute test, VRAM test | compute |
| `vram_pattern.wgsl` | VRAM test | compute |

Modules as built by `moose/render.rs`: **strands** = `strand_rest + common + strands`, **surfaces** =
`common + surface`, **sim** = `strand_rest + sim`.

## Hypsi Bench

### Frame structure

1. `sim_main` (compute, only when the simulation is not Off)
2. one depth-only pass per shadow layer: body meshes (not eyes/lids) + guard strands
3. reflection pass at half resolution, 1 sample (when reflection is not Off)
4. main pass into an `Rgba16Float` HDR target (MSAA, resolved): floor, meshes, guard strands, underfur strands
5. tonemap pass into the `Rgba8UnormSrgb` output texture

### Bind groups

| Group | Binding | Resource | Stages |
|---|---|---|---|
| 0 | 0 | `Globals` uniform (688 B, one buffer per pass: main, reflection, 3 shadow layers) | V+F |
| 0 (tonemap only) | 1 | resolved HDR texture | F |
| 1 | 0 | shadow maps, `texture_depth_2d_array` (1 or 3 layers, `Depth32Float`) | F |
| 1 | 1 | reflection texture (`Rgba16Float`, half resolution; 1x1 black when unused or while it is being rendered) | F |
| 1 | 2 | linear clamp sampler | F |
| 2 | 0 | `roots: array<Root>` storage (read-only), one buffer per chunk of at most 2^20 roots | V |
| 2 | 1 | `disp: array<vec4>` guide displacements (read-only; written by the simulation) | V |
| 3 | 0 | `Material` uniform (kind, roughness, F0) | F |

`Globals` (`scene.rs::GlobalsU` mirrors it exactly) holds the view-projection of the pass, camera position and
`tan(fov/2)`, the three shadow view-projections, the five lights (rectangle half-extents, cone angles,
axes), shadow-map parameters, the frame time and turntable angle, screen size, flags (shadow layer mask,
reflection-available bit 31, simulation mask, alpha-to-coverage, guide segments), strand parameters and
exposure/fade distances. Using one `Globals` per pass is how the same vertex code serves the camera, the
mirrored reflection camera and the light cameras.

### `strand_rest.wgsl`

Purpose: the 64-byte `Root` record (matches `coat.rs::Root`) and the analytic rest curve
`rest_point(root, t)`. A strand is *not* stored as vertices: it is a root position, a direction, a length, a
gravity droop `bend`, a clump offset and two guide-hair indices. Its polyline is evaluated on the fly in the
vertex shader and, with identical code, in the simulation shader. That is what keeps 16 M strands within
about 1 GiB of roots instead of ~13 GiB of explicit vertices.

Technique: `p(t) = pos + dir*len*t + down*bend*len*t^2 + clump*0.04*t^2`; underfur adds a two-octave helix
(crimp). Colours are sqrt-encoded RGBA8 (`dec_color` squares them back to linear).

### `common.wgsl`

Purpose: `Globals`, light model, shadow lookup, BRDF helpers, filmic curve.

* `shadow_transmittance`: depth-difference transmittance (a deep-shadow approximation): the occluder depth
  is read from the shadow map, `T = exp(-(z_receiver - z_occluder - bias) / lambda)`. Fur uses
  `lambda = 2.2 cm` so it darkens toward the root and rim light glows through the outer centimetres; hard
  surfaces use millimetres. Filter by lighting quality: 1 tap / bilinear / 4x4 tent.
* `light_radiance`, `rect_point`, `rect_specular`: fixed rectangular area lights approximated as spot lights
  with a rectangular specular highlight (closest point of the rectangle to the reflection ray, widened GGX lobe
  with energy normalisation), the basis of the window-shaped catchlights.
* `aces`: Narkowicz's fit of the ACES filmic curve.
* References: Karis, "Real Shading in Unreal Engine 4" (2013) for the representative-point method and GGX;
  Lokovic and Veach, "Deep Shadow Maps" (2000) for the transmittance idea; Narkowicz, "ACES Filmic Tone
  Mapping Curve" (2016).

### `strands.wgsl`

Purpose: strand ribbons and hair shading.

* **Vertex** (`vs_strand`): no vertex buffer. Instance = strand (`instance_index` indexes the chunk's `roots`),
  vertex `vi` -> segment `vi/2`, side `vi&1`; drawn as a triangle strip of `2*(segments+1)` vertices.
  The point is `rest_point` plus the displacement interpolated from the strand's two guide hairs (weights
  `guide_w`), scaled by `len / guide_len`. The ribbon is expanded perpendicular to both tangent and view
  vector (camera-facing; no geometry shader). Width: 90 um guard / 50 um underfur, tapering by 65 % to the tip,
  never narrower than the pixel footprint; a strand thinner than a pixel is faded by a coverage value
  (`uv.z`, floored at `alpha floor`) instead of being aliased.
* **Fragment** (`fs_strand`): dual-lobe hair shading in the Marschner tradition using shifted-tangent
  lobes: primary reflection **R** (white, tangent shifted toward the root) and secondary **TRT** (tinted by the
  strand colour, shifted toward the tip), each shifted by a per-strand random amount so highlights sparkle
  instead of banding; Kajiya-Kay diffuse with wrap; a forward-scattering term that lets a light behind the
  strand glow through it (the rim effect); root ambient occlusion from the normalised strand parameter plus a soft ground occlusion over the lowest
  55 cm; the rim lights' transmission term uses a tint capped at the luminance of the feather tips to preserve highlights; shadow
  transmittance per lit light. The cylinder normal comes from the ribbon's across-coordinate.
* **Order independence**: no sorted blending. With MSAA the coverage value goes to the alpha output and the
  pipeline enables alpha-to-coverage; with 1 sample (and in the reflection pass) a deterministic per-pixel hash
  dither discards instead. This is what makes frame N bit-identical on repeat.
* The shadow pipelines use only the vertex stage (depth only); their `Globals` carry the light's matrices
  and its position as `cam_pos` so the ribbons face the light.
* References: Marschner et al., "Light Scattering from Human Hair Fibers" (2003); Kajiya and Kay,
  "Rendering Fur with Three Dimensional Textures" (1989); AMD TressFX for the strand-as-ribbon expansion
  idea (nothing copied).

### `surface.wgsl`

Purpose: opaque surfaces and the final pass.

* `vs_mesh` and `fs_mesh` use vertex RGB for pigment. On feather surfaces, alpha encodes the
  transverse coordinate and the fourth attribute stores one plus the longitudinal coordinate.
  Screen derivatives filter the barb pattern and reconstruct the shaft tangent for directional highlights.
  Other surfaces use a zero attribute and skip feather highlights.
* `vs_mesh_shadow`: position only.
* `vs_floor` / `fs_floor`: a large dark glossy plane (albedo 0.015, roughness 0.22). Lit by the same lights
  and shadow maps (contact shadows under the toes), plus the planar reflection: the reflection texture is
  sampled at the pixel's screen position with a 5 (horizontal) x 9 (vertical) Gaussian blur, stretched vertically
  like a glossy floor's lobe, Fresnel weighted with no constant floor term (about 0.18 at the camera's grazing
  angle), and soft-limited (`r / (1 + 2 r)`) so a bright reflected highlight can never form a patch. The lit
  term is faded to black with distance from the turntable centre and clamped so a softbox reflection can
  never form a bright pool.
* The reflection texture itself is rendered by the mesh/strand pipelines with `Globals.view_proj` multiplied by
  the floor mirror, the camera position mirrored (so view-dependent shading matches), flipped winding, and
  `misc.y` = 1.6 m, the height at which the reflection fades to nothing (the fade starts 6 cm above the floor, so the
  mirror image dims steadily with height).
* `vs_fullscreen` / `fs_tonemap`: the exposure-scaled ACES curve, output as sRGB through the `Rgba8UnormSrgb`
  render target.

### `sim.wgsl`

Purpose: fur motion, TressFX-style, in the turntable's body frame, one thread per *guide* hair (not per
strand: strands interpolate between their two nearest guide hairs, so the simulated count is at most 262 144
whatever the density).

| Binding | Resource |
|---|---|
| 0 | `SimParams` uniform (time, fixed `dt = 1/60`, turntable angle and angular speed, guide count, segments, reset flag, constraint iterations, stiffness/damping/drag, 32 capsule colliders) |
| 1 | guide roots (read-only) |
| 2 | current positions (`vec4`, read-write) |
| 3 | previous positions |
| 4 | displacement from rest (+ rest length in `w`), read by `vs_strand` |

Per step and vertex: Verlet integration with damping -> forces (small gravity, since the rest curve already
droops; drag toward the relative air velocity: "studio air" minus the velocity the turntable gives the point,
which is what makes long hair lag the rotation) -> **global shape** constraint (pull toward the rest pose,
stiff at the root and soft at the tip, quadratic falloff) -> **local shape** constraint (keep each segment's
rest vector relative to its parent) -> 2-4 **length constraint** iterations (by density) interleaved with
**capsule collision** against the torso, tail and neck capsules. The studio air is a divergence-free
field, the curl of a sinusoidal vector potential with two octaves (0.15 m/s typical, 0.40 m/s gusts every 11 s);
the reset pass writes the rest pose. The root is pinned. Dispatch is 2-D (`stride` = threads per row) so any
guide count fits the 65 535 workgroup limit. Benchmark mode steps exactly once per rendered frame at
`dt = 1/60 s`, so frame N is the same picture and workload everywhere.

Memory: guide state is 3 x 16 B x (segments+1) per guide (about 54 MB at the 262 144 cap).

### Memory budget (16 M strands)

| Item | Size |
|---|---|
| roots, 16 M x 64 B, in chunks of 2^20 (64 MiB each) | 1.02 GB |
| guide hairs, 262 144 x 13 vertices x 16 B x 3 + roots | 0.18 GB |
| shadow maps, 3 x 4096^2 x 4 B (Monarch) | 0.20 GB |
| 3840x2160 targets: MSAA x8 colour + depth, HDR, output | 0.9 GB |
| reflection (half resolution) | 0.05 GB |
| meshes (estimate reserves 64 MB; real meshes are a few MB) | < 0.07 GB |
| **total at Monarch settings with Extreme density** | **about 2.4 GB (< 3 GB)** |

`settings.rs::memory_budget` computes the estimate; a unit test asserts it stays under 3 GiB, and an
integration test compares the estimate with what a renderer really allocates. Strand generation and upload are
chunked, so host memory stays at one chunk (64 MiB) per generation thread regardless of density.

## GPU compute test

### `heat.wgsl`

The optional Heat stress mode runs four independent FP32 vectors through 256 iterations of
`x = fma(-x, x, k)`. Each invocation writes its result into the next dispatch’s seed. A 4 MiB
storage buffer holds the state on hardware adapters. Two batches can be in flight, with 1–64
dispatches per batch adjusted by observed completion times. The worker polls for cancellation
and uses the duration and stop conditions from Stability. This mode skips reference checks and
readback. The dispatch count measures completed work. Use GPU telemetry to check utilization.

### `compute_workloads.wgsl`

Purpose: workloads with bit-exact CPU references; no floating point anywhere.

| Entry | Workload |
|---|---|
| `hash_main` | per element: `rounds` rounds of the "lowbias32" integer hash (Wellons) mixed with a rotate, wrapping `u32` |
| `modmul_main` | per element: `acc = acc*acc + c mod 65521` chain (the square of a value below 65521 fits in `u32`) |
| `fill_main` | fills the A and B matrices from the hash of the index and a salt |
| `matmul_main` | `n x n` `u32` matrix product with wrapping arithmetic (fixed-point-style integer GEMM) |

Bindings (group 0): 0 params uniform, 1 output, 2 matrix A, 3 matrix B. The Rust side
(`compute.rs::cpu_hash`, `cpu_modmul`, `cpu_matmul`) is the reference. Results are compared on the GPU by
`verify.wgsl`, so sustained runs never read large buffers back.

### `verify.wgsl`

Purpose: `verify_main` compares `got` with `expected` word for word; counts mismatches with an atomic,
records the first 16 `(index, got, expected)` and the smallest mismatching index. Bindings: 0 params, 1 got,
2 expected, 3 result.

## VRAM test

### `vram_pattern.wgsl`

Purpose: fill and check one chunk of the allocation with a pattern that is a pure function of the global word
index, so no reference copy occupies VRAM and the whole budget is test memory.

| Entry | Does |
|---|---|
| `fill_main` | writes the pattern (or its complement) |
| `check_main` | reads, compares, counts mismatches, records the first 16 locations |
| `flip_check_main` | parallel inversion test: checks the pattern, writes its complement in one dispatch; the `descending` flag only reverses the thread-to-word mapping (no address-ordered march: words within a dispatch have no ordering) |

Patterns: zeros, ones, `0xAAAAAAAA`, `0x55555555`, checkerboard, address-in-address, seeded random (hash of
index and seed), walking ones. Bindings: 0 params, 1 data chunk (read-write), 2 result.
Reference: the inversion idea of memtest86's moving-inversions test (a technique, no code); this implementation is a parallel inversion test, not an ordered march.
