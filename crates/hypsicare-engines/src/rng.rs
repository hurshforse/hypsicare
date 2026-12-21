//! Small deterministic pseudo-random generators used for test data (not for security).
//!
//! All generators are fully specified here so that patterns can be regenerated bit-for-bit
//! during verification and so that benchmark checksums are reproducible across machines.

/// SplitMix64: used to derive well-mixed seeds from small integers.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// A generator starting at `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64-bit value.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix64(self.state)
    }
}

/// The SplitMix64 finaliser: a strong 64-bit bijective mixer.
#[inline]
#[must_use]
pub fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// xorshift64* generator (fast; used to fill and regenerate large memory regions).
#[derive(Debug, Clone)]
pub struct XorShift64Star {
    state: u64,
}

impl XorShift64Star {
    /// A generator from `seed`; the seed is mixed and a zero state is impossible.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let s = mix64(seed ^ 0xA076_1D64_78BD_642F);
        Self { state: if s == 0 { 0x2545_F491_4F6C_DD1D } else { s } }
    }

    /// Next 64-bit value.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Fills `out` with the stream.
    pub fn fill_u64(&mut self, out: &mut [u64]) {
        for w in out {
            *w = self.next_u64();
        }
    }

    /// Fills `out` with bytes of the stream (little-endian words).
    pub fn fill_bytes(&mut self, out: &mut [u8]) {
        let (words, rem) = out.as_chunks_mut::<8>();
        for c in words {
            *c = self.next_u64().to_le_bytes();
        }
        if !rem.is_empty() {
            let b = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&b[..rem.len()]);
        }
    }

    /// A uniform-ish value in `0..bound` (`bound` must be non-zero; zero yields 0).
    #[inline]
    pub fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            return 0;
        }
        // 128-bit multiply-shift: unbiased enough for test data.
        ((u128::from(self.next_u64()) * u128::from(bound)) >> 64) as u64
    }
}

/// PCG-XSH-RR 64/32 generator (O'Neill), the second generator family offered for RAM patterns.
#[derive(Debug, Clone)]
pub struct Pcg32 {
    state: u64,
    inc: u64,
}

impl Pcg32 {
    const MULT: u64 = 6_364_136_223_846_793_005;

    /// A generator for `seed` on stream `stream`.
    #[must_use]
    pub fn new(seed: u64, stream: u64) -> Self {
        let mut g = Self { state: 0, inc: (stream << 1) | 1 };
        let _ = g.next_u32();
        g.state = g.state.wrapping_add(seed);
        let _ = g.next_u32();
        g
    }

    /// Next 32-bit value.
    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(Self::MULT).wrapping_add(self.inc);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    /// Next 64-bit value (two draws).
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        (u64::from(self.next_u32()) << 32) | u64::from(self.next_u32())
    }
}

/// Maps 53 random bits to an `f64` in `[-1, 1)`.
#[inline]
#[must_use]
pub fn unit_f64(x: u64) -> f64 {
    ((x >> 11) as f64) * (1.0 / 4_503_599_627_370_496.0) - 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix_known_answer() {
        // Reference values of SplitMix64 with seed 1234567 (published test vector).
        let mut g = SplitMix64::new(1_234_567);
        assert_eq!(g.next_u64(), 6_457_827_717_110_365_317);
        assert_eq!(g.next_u64(), 3_203_168_211_198_807_973);
        assert_eq!(g.next_u64(), 9_817_491_932_198_370_423);
    }

    #[test]
    fn pcg32_known_answer() {
        // pcg32_srandom(42, 54) demo vector from the PCG reference implementation.
        let mut g = Pcg32::new(42, 54);
        let got: Vec<u32> = (0..6).map(|_| g.next_u32()).collect();
        assert_eq!(got, [0xa15c_02b7, 0x7b47_f409, 0xba1d_3330, 0x83d2_f293, 0xbfa4_784b, 0xcbed_606e]);
    }

    #[test]
    fn xorshift_is_deterministic_and_nonconstant() {
        let mut a = XorShift64Star::new(7);
        let mut b = XorShift64Star::new(7);
        let mut c = XorShift64Star::new(8);
        let (x, y, z) = (a.next_u64(), b.next_u64(), c.next_u64());
        assert_eq!(x, y);
        assert_ne!(x, z);
        let mut buf = [0u8; 13];
        XorShift64Star::new(1).fill_bytes(&mut buf);
        assert!(buf.iter().any(|&v| v != 0));
    }

    #[test]
    fn below_is_in_range() {
        let mut g = XorShift64Star::new(3);
        for _ in 0..1000 {
            assert!(g.below(17) < 17);
        }
        assert_eq!(g.below(0), 0);
    }

    #[test]
    fn unit_f64_range() {
        assert!(unit_f64(0) >= -1.0);
        assert!(unit_f64(u64::MAX) < 1.0);
    }
}
