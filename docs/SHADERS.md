# Shaders of `hypsicare-gpu`

All shaders are WGSL under `crates/hypsicare-gpu/shaders/` and are compiled at runtime through wgpu (naga),
so one source serves Vulkan, and, through eframe's device, whatever backend the application runs on.
WGSL has no `#include`: the Rust side concatenates files in a fixed order (listed per module below).
Nothing here is copied from another project; the technique references are given for orientation only.

| File | Used by | Stage |
|---|---|---|
| `strand_rest.wgsl` | strand, sim | shared declarations |
| `common.wgsl` | strand, surface | shared declarations |
| `blit.wgsl` | live preview | vertex + fragment |
| `strands.wgsl` | Hypsi Bench | vertex + fragment |
| `surface.wgsl` | Hypsi Bench | vertex + fragment |
| `sim.wgsl` | Hypsi Bench | compute |
| `compute_workloads.wgsl` | GPU compute test | compute |
| `heat.wgsl` | GPU heat stress | compute |
| `verify.wgsl` | GPU compute test, VRAM test | compute |
| `vram_pattern.wgsl` | VRAM test | compute |

Modules as built by `moose/render.rs`: **strands** = `strand_rest + constants + common + strands`,
**surfaces** = `common + constants + floor capsules + surface`, **sim** = `strand_rest + sim`. The generated
constants carry the values that the Rust side and the shaders share (floor height, facing limits, plume sizes,
merge shading), so that each is written once, in Rust.

## Hypsi Bench

The animal is a few closed triangle meshes: a skin, several thousand feathers (5,240 at every mesh quality)
and solid parts (beak, claws, scaled skin, scutes, eyes, lids). The brow is small cream feathers. Barb strands lie
on the feathers and fray their edges. Plush, a share of the underfur, stands off the feathers in tufts. Figures for
each preset are in [MOOSE_BENCH_CONCEPT.md](MOOSE_BENCH_CONCEPT.md).

### Frame structure

1. `sim_main` (compute, only when the simulation is not Off)
2. one depth-only pass per shadow layer (1 layer: key; or 3: key and both rims). All layers draw the body,
   solid-detail meshes (not eyes or lids); only the key layer also draws the guard strands.
3. reflection pass at half resolution, 1 sample (when reflection is not Off): all meshes, plus the guard
   strands with "Body and fur"
4. main pass into an `Rgba16Float` HDR target (MSAA, resolved), in this order: backdrop, solid meshes, the
   plumage mesh, guard and underfur strands, floor. The floor comes last so that it is shaded only where the
   animal does not cover it.
5. tonemap pass into the `Rgba8UnormSrgb` output texture

### Bind groups

| Group | Binding | Resource | Stages |
|---|---|---|---|
| 0 | 0 | `Globals` uniform (688 B, one buffer per pass: main, reflection, 3 shadow layers) | V+F |
| 0 (tonemap only) | 1 | resolved HDR texture | F |
| 1 | 0 | shadow maps, `texture_depth_2d_array` (1 or 3 layers, `Depth32Float`) | V+F (strands are lit per vertex) |
| 1 | 1 | reflection texture (`Rgba16Float`, half resolution; 1x1 black when reflection is off or while it is being rendered) | F |
| 1 | 2 | linear clamp sampler | F |
| 2 | 0 | `roots: array<Root>` storage (read-only), one buffer per chunk of at most 2^20 roots | V |
| 2 | 1 | `disp: array<vec4>` guide displacements (read-only; written by the simulation) | V |
| 3 | 0 | `Material` uniform (kind, roughness, F0) | F |

`Globals` (`scene.rs::GlobalsU` mirrors it exactly) holds the view-projection of the pass, the eye position and
`tan(fov/2)`, the three shadow view-projections, the five lights (rectangle half sizes, cone angles, axes),
shadow-map parameters, the frame time, turntable angle, facing limit and lighting quality, screen size, flags
(shadow layer mask, reflection-available bit 31, simulation mask, alpha-to-coverage, guide segments), strand
segment counts, pixel footprint and alpha floor, and exposure and reflection fade height. One `Globals` per pass
lets the same vertex code serve the camera, the mirrored camera and the lights.

### Vertex format

40 bytes a vertex: position (3 floats), colour (RGBA8: sqrt-encoded pigment; on feathers alpha is the position
across the vane, on claws, beak, scaled skin and scutes the position from root (0) to tip (1)),
normal (3 floats), `attr` (float: 1 + position along the shaft on feathers; below that it
marks horn for the gloss: 0.25 on beak and claws, 0.15 on scaled skin, 0 on everything else), `shaft` (Snorm8x4: on
feathers the shaft direction, the fourth byte packing a free-quill bit, a blunt-tip bit and a five-bit merge value;
on the eye balls the gaze axis, on claws, beak, scaled skin and scutes the direction of the part's centre line,
root to tip) and `plume` (Unorm8x4: seed, barb count, hidden fraction, half width). On solid parts byte 0 of
`plume` is the part id instead: 0 plain, 1 claw, 2 scaled skin, 3 beak, 4 scute.

The merge value says how far a feather melts into its neighbours (body contour feathers high, flight and tail
feathers low). It sets how strong the root-to-tip brightness, pale edge, overlap shade and midrib crease are.

### `strand_rest.wgsl`

The 64-byte `Root` record (matches `coat.rs::Root`) and the rest curve `rest_point(root, t)`. A strand is not stored
as vertices: it is a root position, a direction, a length, a gravity droop, a clump offset, two guide indices with a
weight, two packed words, a seed and flags (underfur, plush, free quill, merge value, vane normal). Plush is the
`FLAG_DOWN` bit: the name is kept from the older down strands. `col_root` is the
colour and the exposure at the root; `col_tip` holds no colour but the feather coordinates (`u` at the root and at
the end, `|x|` at the root) and the exposure at the end. The curve is evaluated in the vertex shader and, with the
same code, in the simulation shader.

`p(t) = pos + dir*len*t + down*bend*len*t^2 + clump*0.04*t^2`. Plush adds a loose two-octave curl round its axis,
9 % and 4.5 % of its length wide. The colour is sqrt-encoded RGBA8 (`dec_color` squares it back to linear).

### `common.wgsl`

`Globals`, the lights, the shadow lookup, the film curve and the feather lighting.

* `shadow_transmittance`: depth-difference transmittance, `T = exp(-max(z_receiver - z_occluder - bias, 0) /
  lambda)`. Plumage uses `lambda` = 6 mm, solid parts 8 mm and the floor 3 mm. Taps: 1, a bilinear 2x2, or a
  4x4 tent, by lighting quality; the rim lights on feather surfaces use at most the 2x2. Strands always take one
  tap.
* `light_radiance`, `rect_point`, `rect_specular`: five fixed rectangular lights, treated as spot lights with a
  rectangular highlight (closest point of the rectangle to the reflection ray, widened GGX lobe).
* `plume_exposure`, `plume_pigment`, `plume_merge`: the shade under the row in front, and the colour along and
  across a vane. Feathers and strands use the same functions, so a barb matches the vane under it.
  `plume_pigment` also darkens a soft band before the tip and adds a fine pale lace on the edge, but only on
  feathers that read by themselves (merge value low).
* `plume_life`: from a feather's seed, small differences in brightness, sheen colour and gloss, fading out on
  merged plumage. Vane and barbs share it.
* `plume_light`, shared by feathers and strands: a sky-coloured room light (warmer on pale and gold feathers),
  and for each light a wrapped diffuse term, a sheen along the barb direction and light coming through from
  behind (more through the thin edges of large feathers against the rims). Green plumage is iridescent
  (`plume_iris`: emerald, teal, blue, a hint of violet), by which way the surface turns more than by the eye,
  and its body colour follows faintly; gold has a warm satin, cream a pearly one. The key adds a tight, pale
  highlight along the barbs. A cast shadow leaves at least half of a direct light.
* `to_body`: back from the world to the body frame, so that a pattern stays on the animal as it turns.
* `studio` (backdrop colour) and `film`: a filmic curve applied to the brightest channel, so hue is kept below
  the shoulder and highlights go to white above it.
* References: Karis, "Real Shading in Unreal Engine 4" (2013) for the representative-point method and GGX;
  Lokovic and Veach, "Deep Shadow Maps" (2000) for the transmittance idea; Kajiya and Kay, "Rendering Fur with
  Three Dimensional Textures" (1989) for the sheen along a fibre.

### `strands.wgsl`

Barb strands as camera-facing ribbons.

* **Vertex** (`vs_strand`): no vertex buffer. One instance is a batch of strands; the index buffer lists two
  triangles for each segment of each strand. The point is the rest curve plus the displacement of the two guide
  strands, limited to a share of the barb's length and never into the vane it lies on.
* **Width**: 1 mm for a guard barb (a barb with its barbules), 50 um for underfur, tapering by 65 % to the tip,
  never narrower than the pixel footprint; a thinner strand keeps a coverage value (at least 0.35), which also
  fades by 60 % towards its tip. A plush strand is 1.1 mm x sqrt(600,000 / total strands), clamped to 0.20 to 4.5 mm
  (passed in `globals.misc.z`). Without MSAA it tapers by 65 % to the tip, like underfur.
* **Plush** (`paint_plush`): dark between the roots (brightness 0.68 at the root, 1.28 at the tip), lighter and
  translucent towards the tip, with a broad sheen band. Its normal turns the way the strand points over the tip.
* **Plush with MSAA**: plush is drawn whole, never narrower than 0.32 of a pixel. Its width falls as 1 - t² to a
  point, so it tapers to a point. Its coverage is 1, so it is not made by alpha-to-coverage, and it does not fade
  by 60 % towards the tip. Without MSAA it follows the other strands.
* **Segments drawn**: 2 at least, up to the simulated count of the density, by the pixel size (more when zoomed
  in). Shadow and reflection passes draw 2.
* **Shortened barbs**: a guard barb much narrower than a pixel ends on its vane instead of past the edge: it is
  drawn to 60 % of its length where 1 mm covers 0.3 of a pixel or less, and whole from 0.7.
* **Skipped barbs** (decided at the root, the whole ribbon): a barb whose vane faces well away from the eye of
  the pass (cosine below -0.6, about 127 degrees; -0.9 for barbs rooted near a vane's edge; -0.45 for the other
  barbs of merged contour feathers). Plush uses the looser limit of barbs rooted at a vane's edge (-0.9). Guard barbs
  of free quills are never skipped for this; their underfur is.
  The main pass of a view zoomed in draws every facing. The reflection pass also skips barbs above its fade height.
* **Lighting**: per vertex, with `plume_light`; the colour is interpolated.
* **No sorted blending**: with MSAA the coverage goes to alpha and the pipeline uses alpha-to-coverage; with 1
  sample (and in the reflection pass) a fixed per-pixel hash dither discards instead.
* The shadow pass uses only the vertex stage, with the light's matrices, and moves guard barbs 2 cm away from
  the light so that the fringe does not comb the feather below.

### `surface.wgsl`

Meshes, floor, backdrop and tonemap.

* `vs_mesh` / `fs_mesh`: feathers (`attr` of 1 or more) get barbs and clumps from their coordinates, faded by screen
  derivatives where they cannot be resolved, a shaft, a few slits, the merge shading and `plume_light`. Barb
  contrast is stronger, with a finer barbule pattern; the shaft is a rounded rod, light along its centre with a
  thin groove either side. In the main pass, where alpha-to-coverage works, the vane's edge frays over its last
  millimetres (plumage mesh only; where the fray would be about a pixel the geometry's edge is kept). Undersides
  are 25 % darker. The shaft of a large feather catches a fine line of light, and gold feathers carry a soft band
  that slides as the animal turns. Every fine pattern fades by its pixel footprint, so most of it shows only zoomed
  in or at high resolution.
* `part_look` (`surface.wgsl`): solid parts are shaded by the part id in `plume` byte 0 (see the vertex format),
  with the root-to-tip position from colour alpha and the centre-line tangent from `shaft`. Claws: curved horn with
  fine lengthwise grooves, growth bands near the root, a dark crescent where the horn leaves the skin, a highlight
  stretched along the claw, and warm light through thin tips. Scaled skin: pebbled cells, each a small dome, with
  darker creases and some hue variation. Scutes: broad overlapping shields with growth lines, darker towards the
  root and a worn pale edge at the tip. Beak: faint curved growth lines, darker towards the tip and along the
  lower edge. Part 0 keeps the plain shading: a diffuse and rectangular-light highlight with a teal rim. Parts with
  a gloss (`gloss`) mirror a simple model of the room.
* Eyes (`eye_light`): a wet cornea refracts the view ray onto an iris that sits at depth behind it, with fibres, a
  collarette and a dark limbal ring. The upper lid's shadow lies over the ball, a wet line marks where it meets the
  lower lid, and sharp catch lights of the key and the fill sit on the cornea. The lids (`lid`) wrap the ball, and
  bare pebbled skin lies round them, darker next to the lid.
* On skin, horn and lids the reflection pass leaves out highlights, rim and gloss.
* `vs_mesh_shadow`: position only.
* `vs_floor` / `fs_floor`: a shadow catcher that starts from the backdrop colour, so that no horizon shows. It
  adds a teal pool, a broad cool glow of the soft boxes, a soft key-light shadow near the turntable, contact
  shading from capsules that stand for the body and feet, and the reflection: 6 by 4 staggered taps of the
  half-resolution image, sharp at the soles and softer (mostly vertically) away from them. It replaces the floor
  colour by its coverage (the image's alpha) times a weight: Fresnel (F0 0.04) times 2.25 at the soles to 1.8
  further out, never above 1, fading far from the soles. The colour is soft-limited (`r / (1 + r)`) and cooled
  well away from the soles. Everything fades out between 2.4 and 3.4 m from the centre.
* The reflection image is drawn with the camera mirrored in the floor and squashed to 40 % of its height (a
  stylisation: a true mirror would hide the belly), flipped winding, and fades with height, gone at 1.6 m. Its
  alpha is the coverage: cleared to 0, written by the meshes as their height fade, and not written by the
  strands, which add colour only.
* `vs_fullscreen` / `fs_backdrop` / `fs_tonemap`: the backdrop; then exposure 0.88, the film curve and a
  fixed per-pixel dither against banding, into the `Rgba8UnormSrgb` target.

### `sim.wgsl`

Strand motion in the turntable's body frame, one thread per *guide* strand (a sample of the guard strands, one
in eight, at most 262,144). The other strands follow their two nearest guides.

| Binding | Resource |
|---|---|
| 0 | `SimParams` uniform (time, fixed `dt = 1/60`, turntable angle and speed, guide count, segments, reset flag, constraint iterations, stiffness, damping, drag, air, capsule colliders) |
| 1 | guide roots (read-only) |
| 2 | current positions (`vec4`, read-write) |
| 3 | previous positions |
| 4 | displacement from rest (+ rest length in `w`), read by `vs_strand` |

Per step and vertex: Verlet integration with damping and forces (a little gravity; drag toward the "studio air"
minus the velocity the turntable gives the point), a pull toward the rest pose (stiff at the root, soft at the
tip), a pull that keeps each segment's rest direction, then 2 to 4 iterations (by density) of segment length and
collision with three capsules through the torso, neck and tail. The air is a sum of cosines with no divergence
(0.15 m/s, gusts to 0.40 m/s every 11 s). The reset pass writes the rest pose. The root is pinned.
Simulation "Guard" moves guard strands and plush; "Full" also moves the flush underfur. The benchmark steps once
per rendered frame, so frame N is the same picture and work everywhere.

### Memory

| Item | Size |
|---|---|
| strand roots, 64 B each, in chunks of at most 2^20 | 1.02 GB at 16 M strands |
| guide state, 3 x 16 B x (segments + 1) per guide, plus 64 B roots | 0.18 GB at 262,144 guides and 12 segments |
| shadow maps, 3 x 4096^2 x 4 B | 0.20 GB |
| 3840x2160 targets: MSAA x8 colour and depth, HDR, output | 0.9 GB |
| reflection (half resolution) | 0.025 GB |
| meshes, indices and uniforms (measured; the estimate reserves 64 MiB) | 10 to 22 MiB |

Measured on a renderer: 58 MiB (720p), 203 MiB (1080p), 444 MiB (1440p), 1,549 MiB (4K), 3,358 MiB (8K).
`settings.rs::memory_budget` computes the estimate; a unit test asserts that 4K settings with 16 M strands stay
under 3 GiB, and an integration test compares the estimate with what a renderer allocates. Strands are generated
and uploaded in chunks, so host memory holds one chunk at a time.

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
