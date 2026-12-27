# Hypsi Bench

![Feather close-up](../assets/artwork/hypsi-feathers.png)

The live preview and the timed renderer draw a procedural, feathered Hypsilophodon based on the Hypsicare
logo, standing on a turntable over a glossy floor in front of a deep blue studio backdrop. The logo's plaster and
heartbeat line are not drawn: the thighs and tail are unmarked. Nothing is loaded from model or texture files,
and the same settings give the same picture.

## The animal

* 5,240 separate feathers at every mesh quality over a skin: small overlapping contour feathers with blunt,
  merged tips on the body, neck and head; longer pointed scapulars and wing feathers with light tips; fan feathers
  a little lighter towards the tip and tail quills a little lighter along the ridge; gold shoulder patches and
  crest; a bright green cheek under a teal crown; a cream throat and belly.
* Beak, claws, scaled skin, toe scutes, eyes and lids are solid meshes; the brow is small cream feathers. The beak
  and claws have a horn gloss, the eyes a wet cornea over an iris at depth, with catch lights. Green plumage shifts
  colour with the way each feather faces the light, gold feathers carry a soft silky band, and the floor mirrors the
  feet and belly, fading with height. Details are in [SHADERS.md](SHADERS.md).
* Barb strands lie on the feathers and fray their edges. A quarter are guard barbs, three quarters underfur.
  Of the underfur, three in five are plush and two in five lie flush on the vane. Plush is 45 % of all strands. It
  is long and soft, stands off the feathers, leans together in tufts, is dark at the root and light at the tip, and
  moves with the guard barbs. It grows only where the vane is open. The pixel shader adds finer barbs, clumps, a
  shaft and a little splitting on each vane.
* The hands are mirror images: the digits follow the forearm and curl down.

## Presets

| Preset | Resolution | MSAA | Frames | Mesh quality | Mesh triangles | Strands (guard) | Guides | Segments simulated, drawn (guard / underfur) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 720p | 1280x720 | x2 | 1,800 | Low | 377,118 | 150,000 (37,500) | 4,687 | 4, 2 / 2 |
| 1080p | 1920x1080 | x4 | 1,800 | Medium | 603,136 | 600,000 (150,000) | 18,750 | 6, 2 / 2 |
| 1440p | 2560x1440 | x4 | 3,600 | High | 749,280 | 2,000,000 (500,000) | 62,500 | 8, 3 / 2 |
| 4K | 3840x2160 | x8 | 3,600 | Ultra | 764,480 | 6,000,000 (1,500,000) | 187,500 | 8, 4 / 3 |
| 8K | 7680x4320 | x4 | 3,600 | Ultra | 764,480 | 16,000,000 (4,000,000) | 262,144 | 12, 8 / 6 |

| Preset | Simulation | Shadows | Reflection | Lighting | GPU memory |
| --- | --- | --- | --- | --- | --- |
| 720p | Guard | key, 1024 | off | Basic (1 shadow tap) | 58 MiB |
| 1080p | Guard | key, 2048 | body | High (4x4 filter) | 203 MiB |
| 1440p | Full | key and rims, 2048 | body and fur | High | 444 MiB |
| 4K | Full | key and rims, 4096 | body and fur | High | 1,549 MiB |
| 8K | Full | key and rims, 4096 | body and fur | High | 3,358 MiB |

A device that does not offer the sample count uses a lower one and says so in the run's notes. Custom settings
allow other mesh, density (up to 16 million strands), resolution and quality choices. 8K is also a custom
resolution. The 8K preset uses MSAA x4, not x8, because at that size the targets alone would take 3.3 GiB. Compare
runs only with the same scene and settings.

**8K status.** One 8K still was rendered and read back correctly on an AMD Radeon integrated GPU. A 10-frame 8K
profiling run on that GPU ended in a GPU reset and a "GPU device lost" error. 8K has no measured frame time, no
completed benchmark run and no integrity check yet. It is meant for strong discrete cards with at least 4 GB of free
video memory. On an integrated GPU an 8K run can make the driver reset the GPU, which can end the desktop session,
and the app warns before an 8K run starts.

## Camera and the user's view

The benchmark camera is fixed: eye (0, 1.45, 6.6) m, looking at (0, 1.28, 0) m, vertical field of view
30.5 degrees. The turntable makes one revolution in 3,600 frames (one minute at 60 frames per second); the frame
number alone decides the angle and the air.

In the live picture the model can be grabbed: drag turns and tilts it, Shift-drag moves it, Ctrl+wheel zooms,
double-click or "Reset view" returns. Pitch runs from -8 to +70 degrees from the benchmark camera's, zoom from
about 0.7x to 3x; while the model is held the turntable does not carry it away. "Feather detail" moves the view
close to the shoulder. The view changes only what is drawn: the strand simulation never sees it.

**A moved view and scores.** This can also be done during a timed run. A moved view changes the work (zoomed
in, the animal covers more pixels, barbs get more segments and none are skipped for facing away), so such a run
says in its notes how many frames were drawn from a moved view and that its frame rates are not comparable with
other runs. An untouched run draws exactly the benchmark camera.

From the benchmark's own view, barbs facing well away from the camera are not drawn, and guard barbs much
narrower than a pixel (at 720p and 1080p above all) are drawn shortened.

The idle preview on a discrete graphics card is drawn at 1280x720, 1920x1080 or 2560x1440, depending on the size
of the picture: High mesh, 60,000 strands, MSAA x4 (x2 at 2560x1440), one 2048 shadow map and body reflection. On
any other adapter, or when the page is opened during a run, it is a small scene at 640x360: Low mesh, 45,000
strands, MSAA x2, one 1024 shadow map, no reflection.

## A run

60 untimed warm-up frames, then the preset's frames rendered offscreen with two frames in flight. Results are
average FPS, 1 % and 0.1 % lows, average, 99th percentile and worst frame time, and the frame count, with
sensor readings where the driver gives them. After the frames, an integrity pass renders a fixed frame twice at
480x270 on fresh resources and compares the two bit for bit; a difference is a suspected fault, not a verified
one. A stress run repeats the scene, optionally alternating load and idle, for at most one hour unless a
duration is set. A run stops itself above 90 C where the driver reports the temperature.

Scores are comparable only between builds that draw the same scene. The feathered model replaced an earlier
scene, so scores from earlier builds must not be compared with these. The current scene is revision 4 (it changed
the hands and the plush underfur), so results from revisions 1 to 3 are not comparable with it.

The internal view ID remains `moose_bench`. Old preset identifiers are retained for saved configurations. How the
shaders work is in [SHADERS.md](SHADERS.md).

## Archived moose concept

The following is the historical design for the retired scene (a moose). **It does not describe the present
program.** Source comments that cite "concept" sections 3 to 5 and 7 to 9 (anatomy, pose, coat, simulation, lights
and camera, benchmark definitions) refer to it, but the values have since changed; the sections above and
[SHADERS.md](SHADERS.md) describe the present code.

Original scene and artwork for Hypsicare's GPU benchmark. FurMark is the workload reference,
AMD TressFX the technical reference for strand simulation; nothing is copied from either.
Everything here is procedural and deterministic: no external model or texture files.

## 1. The picture

A full-grown bull moose stands on a turntable in a bare black studio and turns once per minute.
Nothing else is in frame. The background is pure black. The light is hard, bright and fixed —
the animal moves through it, so every part of the coat gets raked by light once per revolution:
the broad palmate antlers flash pale when they cross the top light; the shoulder hump and its
long mane catch the key; when he turns away, two rim lights draw a thin bright line around the
whole silhouette — ears, antler tines, the hanging bell under the throat, the long legs — and
the coat becomes a dark mass edged with glowing guard hairs. The eyes and the wet nostril rims
hold small, sharp, rectangular softbox reflections. The floor is dark and glossy: a soft, dim
reflection of the legs and belly fades out within a metre or so.

The moose is calm. The fur breathes: a slow, barely perceptible air current moves through the
mane and the bell, and the long hairs lag a little behind the rotation.

## 2. Conventions

Right-handed, metres. `+X` = toward the nose, `+Y` = up, `+Z` = the animal's left. Ground plane `y = 0`.
The turntable rotates the animal about the Y axis through the origin; lights, floor and camera are fixed.
Master seed for all procedural content: `0x4D4F4F5345` ("MOOSE"), PCG32. Same settings ⇒ same geometry, same strands.

## 3. Anatomy (signed-distance construction)

The body is the smooth union (polynomial smooth-min; `k = 0.08` torso/neck/head, `k = 0.04` limbs,
`k = 0.02` antlers) of the primitives below, meshed once at startup (dual contouring or marching cubes,
grid resolution per quality level, vertex normals from the SDF gradient). `E(c; r)` = ellipsoid centre/radii,
`C(a → b; ra → rb)` = tapered capsule. `±` = mirrored on Z.

Proportions to protect (these make it read as a moose and not a horse or a deer): shoulder hump clearly
higher than the rump; very long legs — clear daylight under the belly for half the animal's height;
short thick neck carried forward, not up; a long, heavy, down-curved face ending in a bulbous overhanging nose;
a hanging bell; wide flat antlers held out sideways like open hands.

**Torso**
- ribcage `E((0.35,1.45,0); (0.62,0.50,0.36))`
- withers hump `E((0.50,1.86,0); (0.38,0.24,0.20))`
- barrel `E((-0.25,1.38,0); (0.62,0.42,0.36))`
- hindquarters `E((-0.85,1.42,0); (0.42,0.40,0.33))`
- tail `C((-1.25,1.55,0) → (-1.33,1.40,0); 0.045 → 0.03)`

**Neck and head** (apply the pose in §4 after construction)
- neck `C((0.80,1.62,0) → (1.30,1.78,0); 0.27 → 0.19)`
- skull `C((1.30,1.80,0) → (1.62,1.66,0); 0.17 → 0.135)`
- muzzle `C((1.62,1.66,0) → (1.95,1.48,0); 0.135 → 0.125)`
- nose bulb `E((2.00,1.44,0); (0.13,0.12,0.125))`
- lower jaw `C((1.40,1.62,0) → (1.92,1.38,0); 0.09 → 0.07)`
- nostrils: subtract `E((2.09,1.45,±0.06); (0.035,0.022,0.03))`
- brow ridges `E((1.46,1.84,±0.11); (0.07,0.04,0.05))`
- ears `E((1.22,1.98,±0.17); (0.05,0.14,0.07))`, rolled 30° outward, 15° back
- bell `C((1.42,1.52,0) → (1.45,1.20,0); 0.07 → 0.03)`, Z scaled ×0.6

**Front legs** (`z = ±0.22`)
- shoulder/upper arm `C((0.55,1.30) → (0.52,0.95); 0.15 → 0.085)`
- forearm `C((0.52,0.95) → (0.55,0.55); 0.075 → 0.05)`, knee `E((0.55,0.55); 0.062)`
- cannon `C((0.55,0.55) → (0.56,0.14); 0.045 → 0.04)`
- pastern `C((0.56,0.14) → (0.61,0.06); 0.048 → 0.055)`

**Hind legs** (`z = ±0.24`)
- thigh `C((-0.85,1.35) → (-0.78,0.95); 0.22 → 0.11)`
- gaskin `C((-0.78,0.95) → (-1.02,0.62); 0.10 → 0.055)`, hock `E((-1.02,0.62); 0.068)`
- cannon `C((-1.02,0.62) → (-0.95,0.14); 0.05 → 0.04)`
- pastern `C((-0.95,0.14) → (-0.90,0.06); 0.048 → 0.055)`

**Hooves** (separate furless mesh, material *horn*): cloven — two mirrored half-cones per foot, 9 cm long,
6 cm tall, 1 cm gap, toe pointing +X, plus two small dewclaws behind each pastern.

**Eyes** (separate mesh, material *eye*): spheres `r = 0.028` at `(1.48,1.80,±0.125)`, 60 % embedded, with a thin dark lid ring.

**Antlers** (separate furless mesh, material *antler*), per side, mirrored:
- pedicle + beam `C((1.30,1.93,±0.10) → (1.28,2.03,±0.42); 0.038 → 0.032)`
- palm: `E((1.20,2.20,±0.80); (0.32,0.040,0.36))` rotated so it rises 35° outward and tips 15° backward — a shallow dish facing up and slightly forward
- 9 palm tines radiating from the outer and front rim of the palm, evenly fanned over 150°, lengths 0.16–0.30 (longest at the back-outer corner), `0.022 → 0.007`, each curving 20° upward
- brow palm: `E((1.42,2.06,±0.34); (0.12,0.025,0.09))` with 3 forward tines, lengths 0.14–0.20
- total spread ≈ 1.75 m. Left and right differ subtly (tine lengths ±8 %, seeded) — real antlers are never symmetric.

## 4. Pose

Standing square with life in it: near (left) fore leg 6 cm forward, off (right) hind leg 8 cm back,
head yawed 8° to the animal's left and pitched 4° down, ears asymmetric (left 10° further forward).
Apply as rigid transforms on the leg/head primitive groups before blending.

## 5. Coat

Two strand populations grown from the body mesh (never from antlers, hooves, eyes):

| Region | Guard hair length | Colour root → tip | Notes |
|---|---|---|---|
| Body, flanks | 6–10 cm | `#1f140e` → `#4a3524` | lies back and down (flow field: −X, −Y, following the surface) |
| Withers mane / hump, top of neck | 14–18 cm | `#150e0a` → `#3a2a1c` | stands more upright; the showpiece for rim light |
| Bell | 20–26 cm | `#120c08` → `#2e2118` | hangs straight down, most responsive to simulation |
| Belly, brisket | 8–11 cm | `#120c08` → `#32241a` | |
| Rump, upper thighs | 5–8 cm | `#241810` → `#55402c` | |
| Lower legs (below knee / hock) | 1.5–3 cm | `#6e5f50` → `#a8977f` | the pale "stockings" |
| Face, muzzle | 0.6–1.5 cm | `#2a1f19` → `#5c4c40` | velvet-short; greyer toward the nose |
| Ears | 1–2 cm outside, 3 cm pale tufts inside `#9b8b78` | | |

Region membership comes from smooth masks evaluated on the rest-pose SDF primitives (weights blend over 8–12 cm), never hard seams.

- **Guard hairs**: straight-ish, slightly clumped (clump seeds on a coarse Poisson set, 60 % pull toward clump axis at the tip),
  per-strand length jitter ±20 %, melanin jitter ±12 %, 5–10 % sun-bleached tips. Width 90 µm rendered with a minimum pixel footprint + coverage fade.
- **Underfur**: 3× the guard count, 40 % of local guard length, crimped (two octaves of curl noise), colour `#5d4c3d`,
  desaturated, low specular. It fills the coat so no skin shows; skin under it is near-black `#0c0806`.

### Density presets (guard + underfur strands, total)

| Preset | Strands | Segments / strand |
|---|---|---|
| Low | 150 k | 4 |
| Medium | 600 k | 6 |
| High | 2 M | 8 |
| Ultra | 6 M | 8 |
| Extreme | 16 M | 12 |

## 6. Strand rendering

- Strands are polylines stored in a GPU buffer, expanded to camera-facing ribbons in the vertex shader (no geometry shader); width tapers to the tip.
- Shading: dual-lobe hair BSDF in the Marschner tradition — primary reflection `R` shifted toward the root, coloured secondary `TRT` shifted toward the tip,
  plus a wrapped diffuse/multiple-scatter term; per-strand random lobe shift so highlights sparkle instead of banding.
- Self-shadowing: shadow maps from the key and both rims (quality-scaled), with depth-difference transmittance (deep-shadow approximation) so fur darkens toward the root and rim light *glows through* the outer centimetres.
- Root ambient occlusion from normalised strand parameter. Thin-strand anti-aliasing: MSAA ×1/2/4/8 with alpha-to-coverage.
- Order-independent: alpha-to-coverage only, no sorted blending — required for determinism.

## 7. Simulation (fur motion)

GPU compute, per strand vertex, TressFX-style: Verlet integration → global shape constraint (toward rest pose in the rotating frame, stiff at the root,
soft at the tip) → local shape constraint → length constraints (2–4 iterations by quality) → capsule collision against the body primitives.
Forces: gravity, turntable inertia (centripetal + Euler terms are tiny at 1 rpm but the *lag* on long hairs reads beautifully),
and "studio air": a slow deterministic 3D curl-noise field, 0.15 m/s typical, 0.4 m/s gusts every ~11 s.
Simulation settings: Off (static rest pose), Guard only, Full (guard + underfur follows nearest guards).
**Benchmark mode uses a fixed timestep of 1/60 s per rendered frame** so frame *N* is the same picture and the same workload on every machine.

## 8. Light, floor, camera

| Light | Position (m) | Colour / role |
|---|---|---|
| Key | (3.2, 3.6, 3.4) | warm white (≈ 5200 K), brightest, large softbox — shapes the shoulders and face |
| Fill | (-2.6, 1.6, 4.0) | cool, 12 % of key — keeps the shadow side readable, never flat |
| Rim L | (-3.4, 3.0, -3.6) | neutral-cool, 140 % of key, narrow — silhouette separation |
| Rim R | (3.6, 2.6, -3.2) | neutral-warm, 110 % of key, narrow |
| Top | (0, 5.2, -0.4) | 60 % of key, small — antler palms, spine line, ear tips |

All lights are fixed rectangular area lights approximated as oriented spot lights with rectangular specular highlight shapes (this is what puts
*window-shaped* catchlights in the eyes). No ambient term beyond 0.4 % so the blacks stay black.

- **Eyes**: near-black brown, roughness 0.04, clear-coat; mirror reflections of all five light rectangles.
- **Nose**: nostril rims and the small bare patch between them are wet skin: roughness 0.18, dark grey-brown.
- **Antlers**: bone, `#b9a585` palms darkening to `#6e5a43` at the burr, polished pale tine tips; procedural longitudinal grooves and vein channels (ridged noise in the normal), roughness 0.55.
- **Hooves**: dark horn `#17120f`, roughness 0.35.
- **Floor**: infinite dark plane, albedo 0.015, roughness 0.22. Planar reflection (mirrored render at ½ resolution, roughness-blurred, Fresnel-weighted,
  faded to nothing 1.6 m above the floor and with distance from the turntable centre). Contact shadows under the hooves from the key shadow map.
  Reflection settings: Off / Body only / Body + fur.
- **Camera**: fixed at (0, 1.45, 6.6) looking at (0, 1.22, 0), vertical FOV 28° (portrait-lens compression), no motion, no depth of field, no motion blur, no grain.
  Tone mapping: filmic (ACES-fitted), exposure fixed. Output sRGB.

## 9. Benchmark definitions

One revolution = 3600 simulation frames. A benchmark run renders a fixed frame count offscreen at the preset's resolution
(independent of window size and vsync) and reports frames ÷ wall time, frame-time series, 1 % and 0.1 % lows.

| Preset | Resolution | Strands | Sim | Shadows | Reflection | MSAA | Frames |
|---|---|---|---|---|---|---|---|
| Calf | 1280×720 | Low | Guard | Key 1024² | Off | ×2 | 1800 |
| Yearling | 1920×1080 | Medium | Guard | Key 2048² | Body | ×4 | 1800 |
| Bull | 2560×1440 | High | Full | Key+Rims 2048² | Body+fur | ×4 | 3600 |
| Monarch | 3840×2160 | Ultra | Full | Key+Rims 4096² | Body+fur | ×8 | 3600 |

Stress mode loops the scene indefinitely at any settings (including Extreme density), optionally with load transitions
(alternating full load and idle at a configurable period) to exercise power-state changes. Alongside frame times it records
GPU utilisation, temperature, clocks, power, VRAM and fault indicators (device-lost, driver reset events, validation errors).
A separate short **integrity pass** renders a fixed low-resolution frame twice and compares the two images bit-for-bit on the same device:
a mismatch is a suspected (not verified) GPU/VRAM fault. Verified GPU errors come only from the compute and VRAM tests.

## 10. Art direction notes — review round 1 (from the first software-rendered stills)

It reads as a moose. To fix, in priority order:

1. **Antlers.** In side view each palm is a round disc with tines all the way round ("a sun"). A real palm is a long, shallow, swept-back blade.
   Replace the palm ellipsoid with radii `(0.46, 0.035, 0.20)` whose long axis runs from the beam *backward and upward* (about 35° above horizontal, 25° outward),
   dished slightly (bend the plate so the outer edge curls up ~0.06 m). Tines grow only from the **outer/upper rim**, all pointing up-and-out and slightly forward at the front,
   none on the inner or lower rim. Keep the separate small brow palm pointing forward. Antler colour is right; darken toward the burr.
2. **Head.** The face hangs almost vertically and the muzzle is a blob. Carry the head more horizontally (the muzzle line about 25° below horizontal), make the face
   longer and flatter on top, keep the nose bulbous but distinct from the jaw. Halve the bell's thickness and shorten it to ~22 cm so it reads as a tassel, not a second chin.
3. **Coat colour and exposure.** Too pale and uniformly grey-brown. Use the palette in §5 literally: near-black chocolate body, darker mane and belly, only the lower legs pale.
   Lower exposure about 2/3 stop so the body sits dark and the key picks out strand highlights.
4. **Rim light.** The silhouette edge barely glows. Raise rim transmittance through the outer strands and narrow the rim beams so the outline lights up when the animal faces away or sideways.
5. **Legs.** Slightly longer cannon bones and more pronounced knees/hocks; hooves should be visible below the fur.
6. **Floor.** Good. Extend the reflection so the belly's dim reflection is just visible, fading within 1.6 m.
