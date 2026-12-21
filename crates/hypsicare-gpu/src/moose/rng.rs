//! PCG32 and hashing helpers. Everything procedural in Moose Bench derives from [`MASTER_SEED`].

/// Master seed of every procedural element: ASCII "MOOSE".
pub const MASTER_SEED: u64 = 0x4D_4F_4F_53_45;

/// PCG32 (XSH RR 64/32, O'Neill 2014). Deterministic across platforms.
#[derive(Debug, Clone)]
pub struct Pcg32 {
    state: u64,
    inc: u64,
}

const MULT: u64 = 6_364_136_223_846_793_005;

/// SplitMix64 finaliser, used to derive independent per-item seeds.
#[must_use]
pub fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Pcg32 {
    /// Standard PCG32 seeding with an initial state and a stream selector.
    #[must_use]
    pub fn new(seed: u64, stream: u64) -> Self {
        let mut r = Self { state: 0, inc: (stream << 1) | 1 };
        r.next_u32();
        r.state = r.state.wrapping_add(seed);
        r.next_u32();
        r
    }

    /// An independent generator for item `index` of population `population` (strand ids, tines, ...).
    ///
    /// Seeding per item rather than sharing one stream is what makes parallel generation
    /// order-independent and therefore bit-reproducible.
    #[must_use]
    pub fn for_item(master: u64, population: u64, index: u64) -> Self {
        let s = splitmix64(master ^ splitmix64(population.wrapping_mul(0xA24B_AED4_963E_E407) ^ index));
        Self::new(s, splitmix64(s ^ population))
    }

    /// Next 32 random bits.
    pub fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(MULT).wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    /// Uniform float in `[0, 1)` with 24 random bits.
    pub fn next_f32(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 * (1.0 / 16_777_216.0)
    }

    /// Uniform float in `[lo, hi)`.
    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.next_f32()
    }

    /// Uniformly distributed unit vector.
    pub fn unit_vec3(&mut self) -> glam::Vec3 {
        let z = self.range(-1.0, 1.0);
        let a = self.range(0.0, std::f32::consts::TAU);
        let r = (1.0 - z * z).max(0.0).sqrt();
        glam::Vec3::new(r * a.cos(), r * a.sin(), z)
    }
}

/// 64-bit FNV-1a over bytes: a stable content hash for determinism tests.
#[must_use]
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcg32_matches_the_reference_vector() {
        // pcg32 demo: seed 42, stream 54.
        let mut r = Pcg32::new(42, 54);
        let got: Vec<u32> = (0..6).map(|_| r.next_u32()).collect();
        assert_eq!(got, vec![0xa15c_02b7, 0x7b47_f409, 0xba1d_3330, 0x83d2_f293, 0xbfa4_784b, 0xcbed_606e]);
    }

    #[test]
    fn per_item_generators_are_independent_and_stable() {
        let a = Pcg32::for_item(MASTER_SEED, 1, 5).next_u32();
        assert_eq!(a, Pcg32::for_item(MASTER_SEED, 1, 5).next_u32());
        assert_ne!(a, Pcg32::for_item(MASTER_SEED, 1, 6).next_u32());
        assert_ne!(a, Pcg32::for_item(MASTER_SEED, 2, 5).next_u32());
    }

    #[test]
    fn floats_are_in_range() {
        let mut r = Pcg32::new(1, 1);
        for _ in 0..10_000 {
            let f = r.next_f32();
            assert!((0.0..1.0).contains(&f));
        }
    }
}
