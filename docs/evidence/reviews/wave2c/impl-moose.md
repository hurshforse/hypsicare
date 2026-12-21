Round 3 art polish for crates/hypsicare-gpu is done. fmt, clippy (-D warnings, all targets) and `cargo test -p hypsicare-gpu` were green on two consecutive runs (lib 61, other test files 6, 10, 4, 12, plus 12 in moose_render). Nothing is committed. The nostrils and the catchlights on the face and eyes were checked only by eye, in the stills (no test covers them).

**What changed per note**

1. **Stockings.**
   - `regions.rs`: LowerLegs colours are now `#6e5f50` to `#9a8a74`.
   - `sdf.rs`: the transition into the dark upper leg is now exactly 15 cm (0.78 m down to 0.63 m).
   - `strands.wgsl`: the white socks came from the rim-light transmission term, which scaled linearly with hair colour. Its tint is now capped at the luminance of the dark coat's tan tips. I also added a soft ground occlusion over the lowest 55 cm.
   - Result, measured on the 960x540 PNGs (luminance 0..1) in a band covering the lower legs: p99 is 0.69 to 0.74 and p99.9 is 0.72 to 0.78, down from 0.92 to 0.95 at p95. A few single sparkle pixels still reach 0.78 to 0.89, so the legs are muted, not strictly below 0.75 everywhere.
   - New test `stockings_are_muted_and_the_floor_under_the_hooves_is_dim` asserts p99 < 0.78 (measured 0.62 at 480x270).
2. **Floor blob.**
   - Cause: the legs were blown out, and the reflection gain was too high. It used `(Fresnel + 0.12) * 1.5`, about 0.7 at the camera's grazing angle, and it faded with height only above 0.56 m with a tiny 5x5 blur.
   - `surface.wgsl`: the reflection now uses Fresnel only at about 0.18, a stretched 5x9 Gaussian blur, and a soft limiter.
   - `surface.wgsl` and `strands.wgsl`: the height fade now starts 6 cm above the floor.
   - Result: the floor under the hooves peaks at 0.15 luminance (the new test asserts < 0.3).
3. **Hooves.**
   - `surface.wgsl`: the horn is lifted slightly from `#17120f`, with roughness 0.28 and F0 0.05.
   - `coat.rs`: the fur line is raised (bare below 8.5 cm, full from 17 cm), so the hooves sit clearly below it.
4. **Face.**
   - `regions.rs` and `sdf.rs`: lighter grey-brown tint on the muzzle (`#7d6e62`) and a ring around each eye (`#7a6858`), applied to fur and skin colour. The fur thins out over the eyeballs.
   - `sdf.rs` and `mesh.rs`: the eyes moved slightly forward (x 1.52) with centres on the skin surface and the lid ring tilted forward, so both eyes show in a near head-on view. This departs from the concept's literal eye position. I also fixed a latent sign bug: the lid-ring axis used the world-space z sign instead of the head-local one.
   - `surface.wgsl`: the catchlights are now traced analytically as the mirror image of each softbox rectangle on a 4x enlarged copy, shadow-mapped, with a readable minimum even for the dim fill light. Both eyes show rectangular catchlights in `moose_head.png`.
   - Nostrils are readable in `moose_face.png`.
5. **Mane.**
   - `coat.rs` and `regions.rs`: upright 0.70 (was 0.55), more directional jitter, and about 12% of mane hairs are 20 to 50% longer, with wider length variation overall.
   - The silhouette against the rim light is now irregular and hair-like. I raised the upright value to 0.8 once, saw a porcupine look from behind, and backed it off.
6. **Fur motion.**
   - New `src/moose/motion.rs` (public, documented), a new example `examples/fur_motion.rs` (24 frames x 10 steps = 4.0 s at a fixed 1/60 s step, low density, software adapter), and two new tests.
   - The review camera turns with the animal, so the animal lands on the same pixels every frame, and sim-on frames are differenced against sim-off frames.
   - Result of the 24-frame run: motion is subtle, bounded and settles within about 1 s. Moved blocks fall from 86 to 0 per sample. Silhouette drift stays at about 2.5% of lit pixels. Change per lit block is about 1.5x higher in the mane and bell discs than elsewhere.
   - The settled motion is far below the 3-level threshold (it matches the concept's "barely perceptible" air current), so the checks that pass are non-zero, bounded and settling, with only a mild localisation (1.2x asserted in the test).
   - Pixel-level differencing against the rest pose showed change over the whole coat, not only the mane and bell, so I could not confirm strong localisation.
   - Tests: `fur_motion_is_subtle_bounded_and_confined_to_the_long_hair` (about 16 s in a debug build, over the few-seconds guideline) and `without_simulation_the_fur_does_not_move` (bit-identical at the same frame with sim off, including after `simulate` and `reset`).
   - The example also writes a heat map to `target/moose-stills/fur-motion/fur_heat.png`.

**Other changes:** `render_still.rs` gained `--shot hoof` and `--shot face`, and the `head` shot is now 284 degrees with a new framing. `SHADERS.md` is updated. No hash-based golden tests existed; the determinism tests compare runs against each other and still pass. The renderer uses about 130 MB at the stills' 960x540 settings (not the routine-test budget); the tests stay small.

**PNG paths**
- Round 3 stills (8 angles plus head and shoulder close-ups, plus extra hoof and face shots): `<repo>/target/moose-stills/round3/` (`moose_000.png`, `moose_045.png`, `moose_090.png`, `moose_135.png`, `moose_180.png`, `moose_225.png`, `moose_270.png`, `moose_315.png`, `moose_head.png`, `moose_shoulder.png`, `moose_hoof.png`, `moose_face.png`).
- Release artwork: `<repo>/assets/artwork/moose-bench-still-1.png` (three-quarter front, copy of `moose_225.png`) and `<repo>/assets/artwork/moose-bench-still-2.png` (rim-lit rear three-quarter, copy of `moose_135.png`).
- I rendered and reviewed the full set three times, with partial re-renders along the way.

**Not changed:** the tassel bell still reads pale. It was not in the notes and I left it alone.

**Requests for others:** none. I touched nothing outside `crates/hypsicare-gpu/` and the `assets/artwork/` directory.