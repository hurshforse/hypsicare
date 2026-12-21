//! Verified-arithmetic CPU kernels.
//!
//! Every kernel is deterministic: for a given `(kind, working-set size, seed)` it produces the same
//! 64-bit digest on every run, every thread and (apart from [`KernelKind::FpFft`], whose twiddle
//! factors come from the platform libm) every machine. Kernels additionally carry *intrinsic*
//! known-answer checks (Lucas-Lehmer residue of a Mersenne prime is zero, NTT polynomial products
//! satisfy evaluation identities, FFT round trips return the input), so for those three kernels a wrong
//! answer is detected even when the reference digest was computed on the same faulty core. The other
//! kernels (SHA-256, CRC, integer mix, matrix) have no runtime known answer: their digests are only as
//! trustworthy as the cores that computed the reference (the stress test computes it on two different
//! cores that must agree).
//!
//! All kernels poll a `stop` closure frequently (at least every few milliseconds of work) and return
//! `None` when asked to stop, so cancellation latency stays far below 100 ms.

use crate::hash::{self, Sha256, fold64};
use crate::rng::{XorShift64Star, unit_f64};
use serde::{Deserialize, Serialize};

/// The CPU kernels available to the benchmark and stress engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelKind {
    /// Lucas-Lehmer test on Mersenne exponents (large-integer modular squaring); prime exponents
    /// must leave residue zero, a composite exponent has a fixed known residue.
    MersenneLl,
    /// Exact polynomial multiplication with a number-theoretic transform over the Goldilocks prime.
    NttMul,
    /// Dense matrix multiplication with fused multiply-add (AVX2/FMA path when the CPU has it).
    FpMatrix,
    /// Complex floating-point FFT forward + inverse round trip.
    FpFft,
    /// SHA-256 of a pseudo-random buffer.
    Sha256,
    /// CRC-32 (IEEE) and CRC-32C of a pseudo-random buffer.
    Crc,
    /// Integer multiply/rotate mix with data-dependent read-modify-write accesses.
    IntMix,
}

impl KernelKind {
    /// Every kernel, in a fixed order.
    pub const ALL: [KernelKind; 7] =
        [Self::MersenneLl, Self::NttMul, Self::FpMatrix, Self::FpFft, Self::Sha256, Self::Crc, Self::IntMix];

    /// Stable snake_case name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::MersenneLl => "mersenne_ll",
            Self::NttMul => "ntt_mul",
            Self::FpMatrix => "fp_matrix",
            Self::FpFft => "fp_fft",
            Self::Sha256 => "sha256",
            Self::Crc => "crc",
            Self::IntMix => "int_mix",
        }
    }
}

/// A failed intrinsic known-answer check inside a kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntrinsicFailure {
    /// Expected value (formatted).
    pub expected: String,
    /// Actual value (formatted).
    pub actual: String,
    /// What was being checked.
    pub detail: String,
}

/// What one kernel invocation produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelOutput {
    /// 64-bit digest of everything the kernel computed.
    pub digest: u64,
    /// Deterministic operation count of this invocation (the unit of benchmark "work").
    pub ops: u64,
    /// `Some` when an intrinsic known-answer check failed.
    pub intrinsic: Option<IntrinsicFailure>,
}

/// Largest power of two `<= x` (`x >= 1`).
fn prev_pow2(x: usize) -> usize {
    if x <= 1 { 1 } else { 1usize << (usize::BITS - 1 - x.leading_zeros()) }
}

// ---------------------------------------------------------------------------------------------
// Mersenne / Lucas-Lehmer
// ---------------------------------------------------------------------------------------------

/// Mersenne prime exponents usable as Lucas-Lehmer known answers (residue 0).
pub const MERSENNE_PRIME_EXPONENTS: [u32; 12] = [3, 5, 7, 13, 17, 19, 31, 61, 89, 107, 127, 521];
/// Larger Mersenne prime exponents used by the stress kernel (residue 0).
pub const MERSENNE_STRESS_EXPONENTS: [u32; 6] = [607, 1279, 2203, 2281, 3217, 4423];
/// A composite exponent (2^1001 - 1 is not prime) whose Lucas-Lehmer residue is fixed and known.
pub const MERSENNE_COMPOSITE_EXPONENT: u32 = 1001;
/// `fold64` digest of the little-endian limbs of the LL residue for [`MERSENNE_COMPOSITE_EXPONENT`]
/// (computed independently with arbitrary-precision integers; checked again in the unit tests).
pub const MERSENNE_COMPOSITE_RESIDUE_DIGEST: u64 = 0xd808_e9b2_023f_2435;

/// Working buffers for squaring modulo `2^p - 1`.
#[derive(Debug, Clone)]
pub struct Mersenne {
    p: u32,
    limbs: usize,
    s: Vec<u64>,
    prod: Vec<u64>,
}

impl Mersenne {
    /// Buffers for exponent `p` (`p >= 3`).
    #[must_use]
    pub fn new(p: u32) -> Self {
        let p = p.max(3);
        let limbs = (p as usize).div_ceil(64);
        Self { p, limbs, s: vec![0; limbs], prod: vec![0; limbs * 2] }
    }

    /// Number of 64-bit limbs of a residue.
    #[must_use]
    pub fn limbs(&self) -> usize {
        self.limbs
    }

    fn top_mask(&self) -> u64 {
        let b = self.p % 64;
        if b == 0 { u64::MAX } else { (1u64 << b) - 1 }
    }

    fn square(&mut self) {
        let n = self.limbs;
        self.prod.fill(0);
        for i in 0..n {
            let ai = u128::from(self.s[i]);
            let mut carry: u128 = 0;
            for j in 0..n {
                let t = ai * u128::from(self.s[j]) + u128::from(self.prod[i + j]) + carry;
                self.prod[i + j] = t as u64;
                carry = t >> 64;
            }
            self.prod[i + n] = carry as u64;
        }
    }

    /// Reduces `prod` (a `2n`-limb value `< 2^(2p)`) into `s` modulo `2^p - 1`.
    fn reduce(&mut self) {
        let n = self.limbs;
        let ls = (self.p / 64) as usize;
        let bs = self.p % 64;
        let mut carry = 0u64;
        for i in 0..n {
            let lo = if i + 1 == n { self.prod[i] & self.top_mask() } else { self.prod[i] };
            let a = self.prod.get(i + ls).copied().unwrap_or(0);
            let hi = if bs == 0 {
                a
            } else {
                let b = self.prod.get(i + ls + 1).copied().unwrap_or(0);
                (a >> bs) | (b << (64 - bs))
            };
            let (t, c1) = lo.overflowing_add(hi);
            let (t, c2) = t.overflowing_add(carry);
            self.s[i] = t;
            carry = u64::from(c1) + u64::from(c2);
        }
        self.fold(carry);
    }

    /// Folds any overflow above bit `p` back in (`2^p == 1`) and canonicalises `M` to zero.
    fn fold(&mut self, carry_out: u64) {
        let n = self.limbs;
        let b = self.p % 64;
        let mut over = carry_out;
        loop {
            if b != 0 {
                over += self.s[n - 1] >> b;
            }
            if over == 0 {
                break;
            }
            self.s[n - 1] &= self.top_mask();
            let mut add = over;
            over = 0;
            for limb in &mut self.s {
                let (t, c) = limb.overflowing_add(add);
                *limb = t;
                add = u64::from(c);
                if add == 0 {
                    break;
                }
            }
            over += add;
        }
        let top = self.top_mask();
        if self.s[..n - 1].iter().all(|&l| l == u64::MAX) && self.s[n - 1] == top {
            self.s.fill(0);
        }
    }

    /// Runs the Lucas-Lehmer iteration (`s = 4; repeat p-2 times s = s^2 - 2`) and leaves the final
    /// residue in the internal buffer. Returns `false` if `stop` fired.
    pub fn lucas_lehmer(&mut self, stop: &dyn Fn() -> bool) -> bool {
        self.s.fill(0);
        self.s[0] = 4;
        for it in 0..self.p - 2 {
            if it % 64 == 0 && stop() {
                return false;
            }
            self.square();
            self.reduce();
            self.sub2();
        }
        true
    }

    fn sub2(&mut self) {
        // s - 2 mod M, with s in [0, M). Handle s in {0, 1} explicitly (result M-2 / M-1).
        let n = self.limbs;
        let small = self.s[1..].iter().all(|&l| l == 0) && self.s[0] < 2;
        if small {
            let old = self.s[0];
            self.s.fill(u64::MAX);
            self.s[n - 1] = self.top_mask();
            // M - (2 - old)
            self.sub_small_no_wrap(2 - old);
        } else {
            self.sub_small_no_wrap(2);
        }
    }

    fn sub_small_no_wrap(&mut self, v: u64) {
        let mut borrow = v;
        for limb in &mut self.s {
            let (t, b) = limb.overflowing_sub(borrow);
            *limb = t;
            borrow = u64::from(b);
            if borrow == 0 {
                break;
            }
        }
    }

    /// The current residue (little-endian limbs).
    #[must_use]
    pub fn residue(&self) -> &[u64] {
        &self.s
    }

    /// `true` if the current residue is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.s.iter().all(|&l| l == 0)
    }

    /// `fold64` digest of the residue limbs (little-endian bytes).
    #[must_use]
    pub fn digest(&self) -> u64 {
        limbs_digest(&self.s)
    }

    /// Test hook: flips the lowest residue bit (simulates a wrong result after the fact).
    #[cfg(test)]
    pub(crate) fn corrupt_residue(&mut self) {
        self.s[0] ^= 1;
    }
}

fn limbs_digest(limbs: &[u64]) -> u64 {
    let mut bytes = Vec::with_capacity(limbs.len() * 8);
    for l in limbs {
        bytes.extend_from_slice(&l.to_le_bytes());
    }
    fold64(&bytes)
}

fn mersenne_exponent_for(ws_bytes: usize) -> u32 {
    if ws_bytes < (1 << 20) {
        1279
    } else if ws_bytes < (32 << 20) {
        2281
    } else {
        4423
    }
}

// ---------------------------------------------------------------------------------------------
// Goldilocks NTT
// ---------------------------------------------------------------------------------------------

/// The Goldilocks prime `2^64 - 2^32 + 1`.
pub const GOLDILOCKS: u64 = 0xFFFF_FFFF_0000_0001;
const EPS: u64 = 0xFFFF_FFFF;

/// Modular addition in the Goldilocks field.
#[inline]
#[must_use]
pub fn gl_add(a: u64, b: u64) -> u64 {
    let (s, c) = a.overflowing_add(b);
    if c || s >= GOLDILOCKS { s.wrapping_sub(GOLDILOCKS) } else { s }
}

/// Modular subtraction in the Goldilocks field.
#[inline]
#[must_use]
pub fn gl_sub(a: u64, b: u64) -> u64 {
    let (d, borrow) = a.overflowing_sub(b);
    if borrow { d.wrapping_add(GOLDILOCKS) } else { d }
}

/// Modular multiplication in the Goldilocks field (fast reduction, canonical result).
#[inline]
#[must_use]
pub fn gl_mul(a: u64, b: u64) -> u64 {
    let x = u128::from(a) * u128::from(b);
    let x_lo = x as u64;
    let x_hi = (x >> 64) as u64;
    let x_hi_hi = x_hi >> 32;
    let x_hi_lo = x_hi & EPS;
    let (mut t0, borrow) = x_lo.overflowing_sub(x_hi_hi);
    if borrow {
        t0 = t0.wrapping_sub(EPS);
    }
    let t1 = x_hi_lo * EPS;
    let (r, carry) = t0.overflowing_add(t1);
    let r = r.wrapping_add(EPS * u64::from(carry));
    if r >= GOLDILOCKS { r - GOLDILOCKS } else { r }
}

/// Modular exponentiation in the Goldilocks field.
#[must_use]
pub fn gl_pow(mut base: u64, mut exp: u64) -> u64 {
    let mut acc = 1u64;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = gl_mul(acc, base);
        }
        base = gl_mul(base, base);
        exp >>= 1;
    }
    acc
}

/// A primitive `n`-th root of unity (`n` a power of two, `n <= 2^32`).
#[must_use]
pub fn gl_root(n: u64) -> u64 {
    gl_pow(7, (GOLDILOCKS - 1) / n)
}

/// In-place forward NTT of length `n = a.len()` (a power of two). `roots[k] = w^k` for `k < n/2`.
/// Returns `false` if `stop` fired.
pub fn ntt_forward(a: &mut [u64], roots: &[u64], stop: &dyn Fn() -> bool) -> bool {
    let n = a.len();
    debug_assert!(n.is_power_of_two() && roots.len() >= n / 2);
    if n < 2 {
        return true;
    }
    let shift = usize::BITS - n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> shift;
        if j > i {
            a.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        if stop() {
            return false;
        }
        let half = len / 2;
        let step = n / len;
        for chunk in a.chunks_exact_mut(len) {
            let (lo, hi) = chunk.split_at_mut(half);
            for k in 0..half {
                let w = roots[k * step];
                let u = lo[k];
                let v = gl_mul(hi[k], w);
                lo[k] = gl_add(u, v);
                hi[k] = gl_sub(u, v);
            }
        }
        len *= 2;
    }
    true
}

/// Inverse NTT (forward transform, reversal of elements `1..n`, scaling by `n^-1`).
pub fn ntt_inverse(a: &mut [u64], roots: &[u64], stop: &dyn Fn() -> bool) -> bool {
    if !ntt_forward(a, roots, stop) {
        return false;
    }
    let n = a.len();
    a[1..].reverse();
    let n_inv = gl_pow(n as u64, GOLDILOCKS - 2);
    for x in a.iter_mut() {
        *x = gl_mul(*x, n_inv);
    }
    true
}

/// Twiddle table `w^0 .. w^(n/2-1)` for a transform of length `n`.
#[must_use]
pub fn ntt_roots(n: usize) -> Vec<u64> {
    let w = gl_root(n as u64);
    let mut r = Vec::with_capacity(n / 2);
    let mut cur = 1u64;
    for _ in 0..n / 2 {
        r.push(cur);
        cur = gl_mul(cur, w);
    }
    r
}

/// Multiplies two coefficient vectors (each shorter than `n/2`, coefficients `< 2^16`) exactly via
/// NTT of length `n`. The result has length `n` (high entries zero).
pub fn ntt_multiply(a: &[u64], b: &[u64], n: usize, roots: &[u64], stop: &dyn Fn() -> bool) -> Option<Vec<u64>> {
    let mut fa = vec![0u64; n];
    let mut fb = vec![0u64; n];
    fa[..a.len()].copy_from_slice(a);
    fb[..b.len()].copy_from_slice(b);
    if !ntt_forward(&mut fa, roots, stop) || !ntt_forward(&mut fb, roots, stop) {
        return None;
    }
    for (x, y) in fa.iter_mut().zip(&fb) {
        *x = gl_mul(*x, *y);
    }
    ntt_inverse(&mut fa, roots, stop).then_some(fa)
}

/// Horner evaluation of `coeffs` at `x` modulo the Goldilocks prime.
#[must_use]
pub fn gl_eval(coeffs: &[u64], x: u64) -> u64 {
    coeffs.iter().rev().fold(0u64, |acc, &c| gl_add(gl_mul(acc, x), c % GOLDILOCKS))
}

#[derive(Debug)]
struct NttState {
    /// Test hook: damage the product after its digest was taken, so only the intrinsic check can see it.
    corrupt: bool,
    n: usize,
    roots: Vec<u64>,
    a: Vec<u64>,
    b: Vec<u64>,
    fa: Vec<u64>,
    fb: Vec<u64>,
}

impl NttState {
    fn new(ws_bytes: usize) -> Result<Self, String> {
        let n = prev_pow2(ws_bytes / 36).clamp(64, 1 << 24);
        Ok(Self {
            corrupt: false,
            n,
            roots: ntt_roots(n),
            a: crate::common::try_vec(n / 2, 0)?,
            b: crate::common::try_vec(n / 2, 0)?,
            fa: crate::common::try_vec(n, 0)?,
            fb: crate::common::try_vec(n, 0)?,
        })
    }

    fn run(&mut self, seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
        let mut rng = XorShift64Star::new(seed ^ 0x4E54_5400);
        for x in self.a.iter_mut().chain(self.b.iter_mut()) {
            *x = rng.next_u64() & 0xFFFF;
        }
        let n = self.n;
        self.fa.fill(0);
        self.fb.fill(0);
        self.fa[..n / 2].copy_from_slice(&self.a);
        self.fb[..n / 2].copy_from_slice(&self.b);
        if !ntt_forward(&mut self.fa, &self.roots, stop) || !ntt_forward(&mut self.fb, &self.roots, stop) {
            return None;
        }
        for (x, y) in self.fa.iter_mut().zip(&self.fb) {
            *x = gl_mul(*x, *y);
        }
        if !ntt_inverse(&mut self.fa, &self.roots, stop) {
            return None;
        }
        let digest = limbs_digest(&self.fa);
        if self.corrupt {
            self.fa[1] ^= 1;
        }
        // The product of two polynomials must evaluate to the product of the evaluations.
        let mut intrinsic = None;
        for x in [1u64, 3, 0x1234_5678_9ABC] {
            let lhs = gl_eval(&self.fa, x);
            let rhs = gl_mul(gl_eval(&self.a, x), gl_eval(&self.b, x));
            if lhs != rhs {
                intrinsic = Some(IntrinsicFailure {
                    expected: format!("{rhs:#018x}"),
                    actual: format!("{lhs:#018x}"),
                    detail: format!("NTT product evaluated at x={x:#x} differs from A(x)*B(x) mod p (n={n})"),
                });
                break;
            }
        }
        let logn = u64::from(n.trailing_zeros());
        Some(KernelOutput { digest, ops: 3 * (n as u64) * logn / 2 + 3 * n as u64, intrinsic })
    }
}

// ---------------------------------------------------------------------------------------------
// Floating point: matrix multiplication with FMA
// ---------------------------------------------------------------------------------------------

fn matmul_rows_generic(a: &[f64], b: &[f64], c: &mut [f64], n: usize, rows: usize) {
    for i in 0..rows {
        let crow = &mut c[i * n..(i + 1) * n];
        crow.fill(0.0);
        for k in 0..n {
            let aik = a[i * n + k];
            let brow = &b[k * n..(k + 1) * n];
            for (cj, bj) in crow.iter_mut().zip(brow) {
                *cj = aik.mul_add(*bj, *cj);
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
mod simd {
    /// Same algorithm as the generic version, compiled with AVX2 and hardware FMA. `fma` is
    /// correctly rounded in hardware and in the libm fallback, so results are bit-identical.
    #[target_feature(enable = "avx2,fma")]
    fn matmul_rows_avx2(a: &[f64], b: &[f64], c: &mut [f64], n: usize, rows: usize) {
        super::matmul_rows_generic(a, b, c, n, rows);
    }

    pub(super) fn matmul_rows(a: &[f64], b: &[f64], c: &mut [f64], n: usize, rows: usize) -> bool {
        if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
            // SAFETY: the required CPU features (avx2, fma) were just verified at runtime.
            unsafe { matmul_rows_avx2(a, b, c, n, rows) };
            true
        } else {
            false
        }
    }
}

/// `c[..rows*n] = a[..rows*n] * b` (row-major `n x n`), every element accumulated with `mul_add` in
/// ascending `k` order, so the result does not depend on vectorisation. Uses AVX2+FMA when available.
pub fn matmul_rows(a: &[f64], b: &[f64], c: &mut [f64], n: usize, rows: usize) {
    #[cfg(target_arch = "x86_64")]
    if simd::matmul_rows(a, b, c, n, rows) {
        return;
    }
    matmul_rows_generic(a, b, c, n, rows);
}

/// `true` when [`matmul_rows`] will use the AVX2+FMA code path on this CPU.
#[must_use]
pub fn fma_path_available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

fn f64_digest(vals: &[f64]) -> u64 {
    let mut acc = 0x243F_6A88_85A3_08D3u64;
    for v in vals {
        acc = (acc ^ v.to_bits()).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    }
    acc
}

#[derive(Debug)]
struct MatrixState {
    n: usize,
    rows: usize,
    reps: usize,
    a: Vec<f64>,
    b: Vec<f64>,
    c: Vec<f64>,
}

impl MatrixState {
    fn new(ws_bytes: usize) -> Result<Self, String> {
        let n = (((ws_bytes / 24) as f64).sqrt() as usize / 4 * 4).clamp(16, 4096);
        let target: usize = 4_000_000;
        let rows = if n * n * n <= target { n } else { (target / (n * n)).max(1) };
        let reps = (target / (rows * n * n)).max(1);
        Ok(Self {
            n,
            rows,
            reps,
            a: crate::common::try_vec(n * n, 0.0)?,
            b: crate::common::try_vec(n * n, 0.0)?,
            c: crate::common::try_vec(n * n, 0.0)?,
        })
    }

    /// `scalar` forces the portable code path (no AVX2/FMA dispatch): the independent reference.
    fn run(&mut self, seed: u64, stop: &dyn Fn() -> bool, scalar: bool) -> Option<KernelOutput> {
        let mut rng = XorShift64Star::new(seed ^ 0x4D41_5452);
        for v in self.a.iter_mut().chain(self.b.iter_mut()) {
            *v = unit_f64(rng.next_u64());
        }
        let n = self.n;
        // Poll the stop condition about every 256 K multiply-adds, not once per repetition.
        let rows_per_block = (262_144 / (n * n)).max(1);
        for _ in 0..self.reps {
            let mut r0 = 0;
            while r0 < self.rows {
                if stop() {
                    return None;
                }
                let k = rows_per_block.min(self.rows - r0);
                let (a, c) = (&self.a[r0 * n..(r0 + k) * n], &mut self.c[r0 * n..(r0 + k) * n]);
                if scalar {
                    matmul_rows_generic(a, &self.b, c, n, k);
                } else {
                    matmul_rows(a, &self.b, c, n, k);
                }
                r0 += k;
            }
        }
        let digest = f64_digest(&self.c[..self.rows * self.n]);
        Some(KernelOutput { digest, ops: (self.reps * self.rows * self.n * self.n) as u64, intrinsic: None })
    }
}

// ---------------------------------------------------------------------------------------------
// Floating point: FFT
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
struct FftState {
    /// Test hook: damage the spectrum after its digest was taken (see `NttState::corrupt`).
    corrupt: bool,
    n: usize,
    re: Vec<f64>,
    im: Vec<f64>,
    re0: Vec<f64>,
    im0: Vec<f64>,
    tw_re: Vec<f64>,
    tw_im: Vec<f64>,
}

/// In-place iterative radix-2 FFT. `inverse` conjugates the twiddles (no scaling).
fn fft_inplace(
    re: &mut [f64],
    im: &mut [f64],
    tw_re: &[f64],
    tw_im: &[f64],
    inverse: bool,
    stop: &dyn Fn() -> bool,
) -> bool {
    let n = re.len();
    if n < 2 {
        return true;
    }
    let shift = usize::BITS - n.trailing_zeros();
    for i in 0..n {
        let j = i.reverse_bits() >> shift;
        if j > i {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let sign = if inverse { -1.0 } else { 1.0 };
    let mut len = 2;
    while len <= n {
        if stop() {
            return false;
        }
        let half = len / 2;
        let step = n / len;
        for start in (0..n).step_by(len) {
            for k in 0..half {
                let wr = tw_re[k * step];
                let wi = sign * tw_im[k * step];
                let (i, j) = (start + k, start + k + half);
                let xr = re[j] * wr - im[j] * wi;
                let xi = re[j] * wi + im[j] * wr;
                re[j] = re[i] - xr;
                im[j] = im[i] - xi;
                re[i] += xr;
                im[i] += xi;
            }
        }
        len *= 2;
    }
    true
}

impl FftState {
    fn new(ws_bytes: usize) -> Result<Self, String> {
        let n = prev_pow2(ws_bytes / 48).clamp(64, 1 << 22);
        let mut tw_re = crate::common::try_vec(n / 2, 0.0)?;
        let mut tw_im = crate::common::try_vec(n / 2, 0.0)?;
        for k in 0..n / 2 {
            let ang = -2.0 * std::f64::consts::PI * k as f64 / n as f64;
            tw_re[k] = ang.cos();
            tw_im[k] = ang.sin();
        }
        Ok(Self {
            corrupt: false,
            n,
            re: crate::common::try_vec(n, 0.0)?,
            im: crate::common::try_vec(n, 0.0)?,
            re0: crate::common::try_vec(n, 0.0)?,
            im0: crate::common::try_vec(n, 0.0)?,
            tw_re,
            tw_im,
        })
    }

    fn run(&mut self, seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
        let mut rng = XorShift64Star::new(seed ^ 0x4646_5400);
        for i in 0..self.n {
            self.re0[i] = unit_f64(rng.next_u64());
            self.im0[i] = unit_f64(rng.next_u64());
        }
        self.re.copy_from_slice(&self.re0);
        self.im.copy_from_slice(&self.im0);
        if !fft_inplace(&mut self.re, &mut self.im, &self.tw_re, &self.tw_im, false, stop) {
            return None;
        }
        let digest = f64_digest(&self.re) ^ f64_digest(&self.im).rotate_left(1);
        if self.corrupt {
            self.re[3] += 1.0;
        }
        if !fft_inplace(&mut self.re, &mut self.im, &self.tw_re, &self.tw_im, true, stop) {
            return None;
        }
        let inv_n = 1.0 / self.n as f64;
        let mut max_err = 0.0f64;
        for i in 0..self.n {
            let er = (self.re[i] * inv_n - self.re0[i]).abs();
            let ei = (self.im[i] * inv_n - self.im0[i]).abs();
            // NaN compares false, so test explicitly: a NaN error must count as a failure.
            let e = er.max(ei);
            if e.is_nan() || e > max_err {
                max_err = if e.is_nan() { f64::INFINITY } else { e };
            }
        }
        let tol = 1e-9;
        let intrinsic = (max_err > tol).then(|| IntrinsicFailure {
            expected: format!("round-trip error <= {tol:e}"),
            actual: format!("{max_err:e}"),
            detail: format!("FFT forward+inverse round trip did not return the input (n={})", self.n),
        });
        let logn = u64::from(self.n.trailing_zeros());
        Some(KernelOutput { digest, ops: 5 * (self.n as u64) * logn, intrinsic })
    }
}

// ---------------------------------------------------------------------------------------------
// Hash / CRC / integer mix
// ---------------------------------------------------------------------------------------------

fn run_sha(buf: &mut [u8], seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
    XorShift64Star::new(seed ^ 0x5348_4132).fill_bytes(buf);
    let mut h = Sha256::new();
    for piece in buf.chunks(64 * 1024) {
        if stop() {
            return None;
        }
        h.update(piece);
    }
    let d = h.finalize();
    Some(KernelOutput {
        digest: u64::from_be_bytes(d[..8].try_into().expect("8 bytes")),
        ops: (buf.len() / 64) as u64,
        intrinsic: None,
    })
}

fn run_crc(buf: &mut [u8], seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
    XorShift64Star::new(seed ^ 0x4352_4300).fill_bytes(buf);
    let mut c1 = hash::CRC32_INIT;
    let mut c2 = 0u32;
    for piece in buf.chunks(64 * 1024) {
        if stop() {
            return None;
        }
        c1 = hash::crc32_update(c1, piece);
        c2 = crc32c::crc32c_append(c2, piece);
    }
    let digest = (u64::from(hash::crc32_finish(c1)) << 32) | u64::from(c2);
    Some(KernelOutput { digest, ops: (buf.len() / 8) as u64, intrinsic: None })
}

fn run_intmix(buf: &mut [u64], seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
    let len = buf.len();
    debug_assert!(len.is_power_of_two());
    XorShift64Star::new(seed ^ 0x494D_4958).fill_u64(buf);
    let ops = len.clamp(1 << 18, 1 << 22);
    let mask = len - 1;
    let mut acc = seed ^ 0xD6E8_FEB8_6659_FD93;
    let mut done = 0usize;
    while done < ops {
        if stop() {
            return None;
        }
        let end = (done + (1 << 16)).min(ops);
        for i in done..end {
            let x = buf[i & mask];
            acc = (acc ^ x).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27) ^ (acc >> 29);
            let j = ((acc >> 20) as usize) & mask;
            buf[j] = buf[j].wrapping_add(acc ^ x);
        }
        done = end;
    }
    let mut sum = 0u64;
    for (i, &v) in buf.iter().enumerate() {
        sum = sum.wrapping_add(crate::rng::mix64(v ^ i as u64));
    }
    Some(KernelOutput { digest: acc ^ sum.rotate_left(17), ops: ops as u64, intrinsic: None })
}

// ---------------------------------------------------------------------------------------------
// Kernel facade
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
enum State {
    Mersenne(Mersenne, Mersenne),
    Ntt(Box<NttState>),
    Matrix(Box<MatrixState>),
    Fft(Box<FftState>),
    Bytes(Vec<u8>),
    Words(Vec<u64>),
}

/// A kernel together with its (reusable) working buffers.
#[derive(Debug)]
pub struct Kernel {
    kind: KernelKind,
    ws_bytes: usize,
    state: State,
    /// Test hook for the Lucas-Lehmer residue (see `NttState::corrupt`).
    corrupt: bool,
}

impl Kernel {
    /// Allocates the buffers of `kind` for a working set of about `ws_bytes` bytes.
    ///
    /// # Errors
    /// A message when the allocation fails.
    pub fn new(kind: KernelKind, ws_bytes: usize) -> Result<Self, String> {
        let ws_bytes = ws_bytes.max(4096);
        let state = match kind {
            KernelKind::MersenneLl => State::Mersenne(
                Mersenne::new(mersenne_exponent_for(ws_bytes)),
                Mersenne::new(MERSENNE_COMPOSITE_EXPONENT),
            ),
            KernelKind::NttMul => State::Ntt(Box::new(NttState::new(ws_bytes)?)),
            KernelKind::FpMatrix => State::Matrix(Box::new(MatrixState::new(ws_bytes)?)),
            KernelKind::FpFft => State::Fft(Box::new(FftState::new(ws_bytes)?)),
            KernelKind::Sha256 | KernelKind::Crc => State::Bytes(crate::common::try_vec(ws_bytes, 0u8)?),
            KernelKind::IntMix => State::Words(crate::common::try_vec(prev_pow2(ws_bytes / 8).max(512), 0u64)?),
        };
        Ok(Self { kind, ws_bytes, state, corrupt: false })
    }

    /// Test hook: makes the next runs damage their intermediate state *after* the digest is taken,
    /// so only the kernel's intrinsic known-answer check can notice (hardware-fault stand-in).
    #[cfg(test)]
    pub(crate) fn corrupt_internals(&mut self) {
        self.corrupt = true;
        match &mut self.state {
            State::Ntt(s) => s.corrupt = true,
            State::Fft(s) => s.corrupt = true,
            _ => {}
        }
    }

    /// Which kernel this is.
    #[must_use]
    pub fn kind(&self) -> KernelKind {
        self.kind
    }

    /// The requested working-set size.
    #[must_use]
    pub fn ws_bytes(&self) -> usize {
        self.ws_bytes
    }

    /// Approximate bytes held by the buffers.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        match &self.state {
            State::Mersenne(a, b) => (a.limbs() * 3 + b.limbs() * 3) * 8,
            State::Ntt(s) => s.n * 36,
            State::Matrix(s) => s.n * s.n * 24,
            State::Fft(s) => s.n * 48,
            State::Bytes(v) => v.len(),
            State::Words(v) => v.len() * 8,
        }
    }

    /// Runs the kernel once. Returns `None` if `stop` fired before it finished.
    pub fn run(&mut self, seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
        self.run_inner(seed, stop, false)
    }

    /// Like [`Kernel::run`] but on the portable scalar code path (no AVX2/FMA dispatch). The digest
    /// is bit-identical to [`Kernel::run`] on a healthy CPU; the stress test uses this as the
    /// independent reference that every worker is compared against.
    pub fn run_scalar(&mut self, seed: u64, stop: &dyn Fn() -> bool) -> Option<KernelOutput> {
        self.run_inner(seed, stop, true)
    }

    fn run_inner(&mut self, seed: u64, stop: &dyn Fn() -> bool, scalar: bool) -> Option<KernelOutput> {
        let corrupt = self.corrupt;
        match (&mut self.state, self.kind) {
            (State::Mersenne(prime, comp), _) => {
                if !prime.lucas_lehmer(stop) {
                    return None;
                }
                let prime_digest = prime.digest();
                #[cfg(test)]
                if corrupt {
                    prime.corrupt_residue();
                }
                let _ = corrupt;
                let mut intrinsic = None;
                if !prime.is_zero() {
                    intrinsic = Some(IntrinsicFailure {
                        expected: "0x0 (Mersenne prime residue)".into(),
                        actual: format!("{:#018x}", prime.digest()),
                        detail: format!("Lucas-Lehmer residue for exponent {} is not zero", prime.p),
                    });
                }
                if !comp.lucas_lehmer(stop) {
                    return None;
                }
                let cd = comp.digest();
                if intrinsic.is_none() && cd != MERSENNE_COMPOSITE_RESIDUE_DIGEST {
                    intrinsic = Some(IntrinsicFailure {
                        expected: format!("{MERSENNE_COMPOSITE_RESIDUE_DIGEST:#018x}"),
                        actual: format!("{cd:#018x}"),
                        detail: format!("Lucas-Lehmer residue digest for composite exponent {}", comp.p),
                    });
                }
                let ops =
                    (prime.p as u64) * (prime.limbs() as u64).pow(2) + (comp.p as u64) * (comp.limbs() as u64).pow(2);
                Some(KernelOutput { digest: prime_digest ^ cd.rotate_left(32), ops, intrinsic })
            }
            (State::Ntt(s), _) => s.run(seed, stop),
            (State::Matrix(s), _) => s.run(seed, stop, scalar),
            (State::Fft(s), _) => s.run(seed, stop),
            (State::Bytes(buf), KernelKind::Sha256) => run_sha(buf, seed, stop),
            (State::Bytes(buf), _) => run_crc(buf, seed, stop),
            (State::Words(buf), _) => run_intmix(buf, seed, stop),
        }
    }
}

/// Lucas-Lehmer residue limbs for exponent `p` (convenience for tests and tools).
#[must_use]
pub fn lucas_lehmer_residue(p: u32) -> Vec<u64> {
    let mut m = Mersenne::new(p);
    let completed = m.lucas_lehmer(&|| false);
    debug_assert!(completed);
    m.residue().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_bigint::BigUint;
    use proptest::prelude::*;

    fn never() -> bool {
        false
    }

    fn big_ll(p: u32) -> BigUint {
        let m = (BigUint::from(1u8) << p) - 1u8;
        let mut s = BigUint::from(4u8);
        for _ in 0..p - 2 {
            s = (&s * &s + &m - 2u8) % &m;
        }
        s
    }

    fn to_big(limbs: &[u64]) -> BigUint {
        let mut b = Vec::new();
        for l in limbs {
            b.extend_from_slice(&l.to_le_bytes());
        }
        BigUint::from_bytes_le(&b)
    }

    #[test]
    fn lucas_lehmer_primes_give_zero() {
        for p in MERSENNE_PRIME_EXPONENTS.iter().chain(&MERSENNE_STRESS_EXPONENTS) {
            assert!(lucas_lehmer_residue(*p).iter().all(|&l| l == 0), "p={p}");
        }
    }

    #[test]
    fn lucas_lehmer_composites_match_bigint() {
        // 11, 23, 29, 37, 41 ... are prime exponents of composite Mersenne numbers; 9, 15, 21, 25 composite.
        for p in [9u32, 11, 15, 21, 23, 25, 29, 37, 41, 64, 65, 67, 128, 129, 257, 1001] {
            let mine = to_big(&lucas_lehmer_residue(p));
            assert_eq!(mine, big_ll(p), "p={p}");
        }
    }

    #[test]
    fn composite_residue_digest_constant_is_right() {
        let limbs = lucas_lehmer_residue(MERSENNE_COMPOSITE_EXPONENT);
        assert!(limbs.iter().any(|&l| l != 0));
        assert_eq!(limbs_digest(&limbs), MERSENNE_COMPOSITE_RESIDUE_DIGEST);
        let mut bytes = to_big(&limbs).to_bytes_le();
        bytes.resize(limbs.len() * 8, 0);
        assert_eq!(fold64(&bytes), MERSENNE_COMPOSITE_RESIDUE_DIGEST);
        assert_eq!(to_big(&limbs), big_ll(MERSENNE_COMPOSITE_EXPONENT));
    }

    #[test]
    fn mersenne_modular_squaring_matches_bigint() {
        for p in [61u32, 64, 127, 128, 521, 607] {
            let m_big = (BigUint::from(1u8) << p) - 1u8;
            let mut m = Mersenne::new(p);
            let mut rng = XorShift64Star::new(u64::from(p));
            for _ in 0..20 {
                // Random value below M.
                for l in &mut m.s {
                    *l = rng.next_u64();
                }
                let top = m.top_mask();
                let n = m.limbs;
                m.s[n - 1] &= top;
                let before = to_big(&m.s);
                if before >= m_big {
                    continue;
                }
                m.square();
                m.reduce();
                assert_eq!(to_big(&m.s), (&before * &before) % &m_big, "p={p}");
            }
        }
    }

    #[test]
    fn goldilocks_reduction_matches_u128() {
        let p = u128::from(GOLDILOCKS);
        for (a, b) in
            [(0u64, 0u64), (1, 1), (GOLDILOCKS - 1, GOLDILOCKS - 1), (u64::MAX % GOLDILOCKS, 12345), (EPS, EPS)]
        {
            assert_eq!(u128::from(gl_mul(a, b)), u128::from(a) * u128::from(b) % p);
        }
        assert_eq!(gl_pow(7, GOLDILOCKS - 1), 1);
        let w = gl_root(1 << 10);
        assert_eq!(gl_pow(w, 1 << 10), 1);
        assert_ne!(gl_pow(w, 1 << 9), 1);
    }

    proptest! {
        #[test]
        fn goldilocks_ops_match_u128(a in 0..GOLDILOCKS, b in 0..GOLDILOCKS) {
            let p = u128::from(GOLDILOCKS);
            prop_assert_eq!(u128::from(gl_mul(a, b)), u128::from(a) * u128::from(b) % p);
            prop_assert_eq!(u128::from(gl_add(a, b)), (u128::from(a) + u128::from(b)) % p);
            prop_assert_eq!(u128::from(gl_sub(a, b)), (u128::from(a) + p - u128::from(b)) % p);
        }
    }

    #[test]
    fn ntt_multiply_matches_schoolbook() {
        let n = 64usize;
        let mut rng = XorShift64Star::new(99);
        let a: Vec<u64> = (0..n / 2).map(|_| rng.next_u64() & 0xFFFF).collect();
        let b: Vec<u64> = (0..n / 2).map(|_| rng.next_u64() & 0xFFFF).collect();
        let mut want = vec![0u64; n];
        for (i, x) in a.iter().enumerate() {
            for (j, y) in b.iter().enumerate() {
                want[i + j] += x * y;
            }
        }
        let roots = ntt_roots(n);
        let got = ntt_multiply(&a, &b, n, &roots, &never).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn ntt_round_trip_is_identity() {
        let n = 1024;
        let roots = ntt_roots(n);
        let mut rng = XorShift64Star::new(5);
        let orig: Vec<u64> = (0..n).map(|_| rng.next_u64() % GOLDILOCKS).collect();
        let mut a = orig.clone();
        assert!(ntt_forward(&mut a, &roots, &never));
        assert_ne!(a, orig);
        assert!(ntt_inverse(&mut a, &roots, &never));
        assert_eq!(a, orig);
    }

    #[test]
    fn fft_matches_naive_dft() {
        let n = 64;
        let mut st = FftState::new(n * 48).unwrap();
        assert_eq!(st.n, n);
        let mut rng = XorShift64Star::new(3);
        let xr: Vec<f64> = (0..n).map(|_| unit_f64(rng.next_u64())).collect();
        let xi: Vec<f64> = (0..n).map(|_| unit_f64(rng.next_u64())).collect();
        st.re.copy_from_slice(&xr);
        st.im.copy_from_slice(&xi);
        assert!(fft_inplace(&mut st.re, &mut st.im, &st.tw_re, &st.tw_im, false, &never));
        for k in 0..n {
            let (mut sr, mut si) = (0.0, 0.0);
            for t in 0..n {
                let ang = -2.0 * std::f64::consts::PI * (k * t) as f64 / n as f64;
                sr += xr[t] * ang.cos() - xi[t] * ang.sin();
                si += xr[t] * ang.sin() + xi[t] * ang.cos();
            }
            assert!((st.re[k] - sr).abs() < 1e-9 && (st.im[k] - si).abs() < 1e-9, "bin {k}");
        }
    }

    #[test]
    fn matmul_matches_naive_and_paths_agree() {
        let n = 24;
        let mut rng = XorShift64Star::new(11);
        let a: Vec<f64> = (0..n * n).map(|_| unit_f64(rng.next_u64())).collect();
        let b: Vec<f64> = (0..n * n).map(|_| unit_f64(rng.next_u64())).collect();
        let mut c1 = vec![0.0; n * n];
        let mut c2 = vec![0.0; n * n];
        matmul_rows(&a, &b, &mut c1, n, n);
        matmul_rows_generic(&a, &b, &mut c2, n, n);
        assert_eq!(
            c1.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            c2.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        for i in 0..n {
            for j in 0..n {
                let mut acc = 0.0f64;
                for k in 0..n {
                    acc = a[i * n + k].mul_add(b[k * n + j], acc);
                }
                assert_eq!(c1[i * n + j].to_bits(), acc.to_bits());
            }
        }
    }

    #[test]
    fn every_kernel_is_deterministic_and_clean() {
        for kind in KernelKind::ALL {
            let mut k1 = Kernel::new(kind, 64 * 1024).unwrap();
            let mut k2 = Kernel::new(kind, 64 * 1024).unwrap();
            let a = k1.run(7, &never).unwrap();
            let b = k1.run(7, &never).unwrap();
            let c = k2.run(7, &never).unwrap();
            let d = k2.run(8, &never).unwrap();
            assert_eq!(a, b, "{kind:?} second run on the same buffers");
            assert_eq!(a, c, "{kind:?} fresh buffers");
            assert!(a.intrinsic.is_none(), "{kind:?}: {:?}", a.intrinsic);
            assert!(a.ops > 0);
            if kind != KernelKind::MersenneLl {
                assert_ne!(a.digest, d.digest, "{kind:?} must depend on the seed");
            }
        }
    }

    #[test]
    fn kernels_honour_stop() {
        for kind in KernelKind::ALL {
            let mut k = Kernel::new(kind, 1 << 20).unwrap();
            assert!(k.run(1, &|| true).is_none(), "{kind:?}");
        }
    }

    /// Regression digests of the deterministic kernels (the data generators are verified above:
    /// SHA-256 and CRC vs published vectors, NTT vs schoolbook, matrix vs naive, LL vs big integers).
    #[test]
    fn kernel_known_answer_digests() {
        let digest = |kind, ws, seed| Kernel::new(kind, ws).unwrap().run(seed, &never).unwrap().digest;
        assert_eq!(digest(KernelKind::Sha256, 4096, 1), KAT_SHA256_4K);
        assert_eq!(digest(KernelKind::Crc, 4096, 1), KAT_CRC_4K);
        assert_eq!(digest(KernelKind::IntMix, 4096, 1), KAT_INTMIX_4K);
        assert_eq!(digest(KernelKind::FpMatrix, 4096, 1), KAT_MATRIX_4K);
        assert_eq!(digest(KernelKind::NttMul, 4096, 1), KAT_NTT_4K);
        assert_eq!(digest(KernelKind::MersenneLl, 4096, 1), KAT_MERSENNE);
    }

    const KAT_SHA256_4K: u64 = 0xe423bb27890ecc5e;
    const KAT_CRC_4K: u64 = 0x8723c6090cbb3b64;
    const KAT_INTMIX_4K: u64 = 0x5a599478989aa068;
    const KAT_MATRIX_4K: u64 = 0xdd1ed5f15d03520e;
    const KAT_NTT_4K: u64 = 0x836b97b67e0b9c7a;
    const KAT_MERSENNE: u64 = 0x8464fedf4f45e42c;
}
