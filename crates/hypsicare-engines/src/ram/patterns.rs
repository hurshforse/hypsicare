//! Memory test patterns executed over one region by one worker.
//!
//! Every pattern writes through a region, passes it through [`std::hint::black_box`] so the
//! compiler cannot assume the contents, then verifies word by word against a value that is
//! *recomputed* (never read back from a shadow copy). Mismatches carry the virtual address, the
//! expected and actual values, the flipped-bit mask, a best-effort physical address and whether an
//! immediate volatile re-read returned the expected value (transient) or not (persistent).

use super::region::{page_size, volatile_read};
use crate::common::RunCtx;
use crate::rng::{XorShift64Star, mix64};
use hypsicare_core::testing::FaultKind;
use hypsicare_core::{CancelToken, Missing, Reading};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Words processed between two cancellation checks (1 MiB).
pub const CHUNK_WORDS: usize = 128 * 1024;

/// The available RAM test patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatternKind {
    /// All bits 0.
    #[serde(rename = "solid_0")]
    Solid0,
    /// All bits 1.
    #[serde(rename = "solid_1")]
    Solid1,
    /// `0xAAAA...` then `0x5555...`.
    Checkerboard,
    /// A single 1 bit walking through each word, shifted per address and per step.
    WalkingOnes,
    /// A single 0 bit walking through each word.
    WalkingZeros,
    /// Each word holds its own virtual address.
    AddressInAddress,
    /// Each word holds the complement of its own virtual address.
    InverseAddress,
    /// Seeded pseudo-random stream, regenerated for verification.
    Random,
    /// Fill blocks, move them around with `memmove`, verify at the new places and move back.
    BlockMoves,
    /// Modulo-N stride writes: pattern at every N-th word, complement elsewhere, then verify.
    ModuloStride,
    /// Write, wait (`fade_ms`), verify: detects cells that cannot hold charge.
    BitFade,
}

impl PatternKind {
    /// Stable name used in locations and phases.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Solid0 => "solid_0",
            Self::Solid1 => "solid_1",
            Self::Checkerboard => "checkerboard",
            Self::WalkingOnes => "walking_ones",
            Self::WalkingZeros => "walking_zeros",
            Self::AddressInAddress => "address_in_address",
            Self::InverseAddress => "inverse_address",
            Self::Random => "random",
            Self::BlockMoves => "block_moves",
            Self::ModuloStride => "modulo_stride",
            Self::BitFade => "bit_fade",
        }
    }

    /// Every pattern except [`PatternKind::BitFade`] (which waits and is opt-in).
    #[must_use]
    pub fn standard_set() -> Vec<PatternKind> {
        vec![
            Self::Solid0,
            Self::Solid1,
            Self::Checkerboard,
            Self::WalkingOnes,
            Self::WalkingZeros,
            Self::AddressInAddress,
            Self::InverseAddress,
            Self::Random,
            Self::BlockMoves,
            Self::ModuloStride,
        ]
    }
}

/// Tunables forwarded to the patterns.
#[derive(Debug, Clone)]
pub struct PatternConfig {
    /// Base seed of the random stream.
    pub seed: u64,
    /// Number of walking-bit shifts (64 = every bit position).
    pub walking_steps: u32,
    /// `N` of the modulo-N stride pattern.
    pub modulo_n: usize,
    /// Bit-fade wait.
    pub fade: Duration,
}

/// Decodes a `/proc/self/pagemap` entry into a physical frame number.
///
/// Unprivileged readers see the present bit but a zeroed frame number, which is reported as
/// [`Unavailable::PermissionDenied`], never as frame 0.
#[must_use]
pub fn pagemap_frame(entry: u64) -> Reading<u64> {
    const PRESENT: u64 = 1 << 63;
    const SWAPPED: u64 = 1 << 62;
    const PFN_MASK: u64 = (1 << 55) - 1;
    if entry & SWAPPED != 0 {
        return Reading::Unavailable(Missing::not_present("page is swapped out"));
    }
    if entry & PRESENT == 0 {
        return Reading::Unavailable(Missing::not_present("page not resident"));
    }
    let pfn = entry & PFN_MASK;
    if pfn == 0 {
        return Reading::Unavailable(Missing::permission_denied(
            "the kernel hides page frame numbers from unprivileged readers of /proc/self/pagemap",
        ));
    }
    Reading::new(pfn)
}

/// Best-effort physical address of virtual address `va` via the pagemap file at `pagemap`.
#[must_use]
pub fn physical_address(pagemap: &Path, va: usize) -> Reading<u64> {
    let ps = page_size();
    let f = match std::fs::File::open(pagemap) {
        Ok(f) => f,
        Err(e) => return Reading::Unavailable(Missing::from_io(&e, "/proc/self/pagemap")),
    };
    let mut buf = [0u8; 8];
    let off = (va / ps) as u64 * 8;
    if let Err(e) = f.read_exact_at(&mut buf, off) {
        return Reading::Unavailable(Missing::from_io(&e, "/proc/self/pagemap"));
    }
    pagemap_frame(u64::from_le_bytes(buf)).and_then(|pfn| {
        match pfn.checked_mul(ps as u64).and_then(|a| a.checked_add((va % ps) as u64)) {
            Some(addr) => Reading::new(addr),
            None => Reading::Unavailable(Missing::error("pagemap frame number is implausibly large")),
        }
    })
}

/// One worker's view of its region plus everything needed to report problems.
pub(crate) struct Sweeper<'a> {
    pub(crate) buf: &'a mut [u64],
    pub(crate) base: usize,
    pub(crate) worker: u32,
    pub(crate) ctx: &'a RunCtx<'a>,
    pub(crate) cancel: &'a CancelToken,
    pub(crate) pass: u32,
    pub(crate) pagemap: &'a Path,
    pub(crate) pfn_lookups: usize,
    pub(crate) verified_bytes: &'a AtomicU64,
    pub(crate) cfg: &'a PatternConfig,
}

const MAX_PFN_LOOKUPS: usize = 16;

impl Sweeper<'_> {
    fn stop(&self) -> bool {
        self.ctx.should_stop(self.cancel)
    }

    /// Writes `f(index)` to every word. `false` when stopped.
    fn fill(&mut self, f: impl Fn(usize) -> u64) -> bool {
        for (ci, chunk) in self.buf.chunks_mut(CHUNK_WORDS).enumerate() {
            if self.ctx.should_stop(self.cancel) {
                return false;
            }
            let off = ci * CHUNK_WORDS;
            for (k, w) in chunk.iter_mut().enumerate() {
                *w = f(off + k);
            }
        }
        std::hint::black_box(&mut *self.buf);
        true
    }

    /// Verifies words in `range` against `f(index)`. `false` when stopped.
    fn verify_range(&mut self, range: std::ops::Range<usize>, name: &str, f: impl Fn(usize) -> u64) -> bool {
        let mut start = range.start;
        while start < range.end {
            if self.stop() {
                return false;
            }
            let end = (start + CHUNK_WORDS).min(range.end);
            if let Some(kind) = self.ctx.fault() {
                // Fault injection: really corrupt a word of memory so the engine has to find it.
                let idx = start + 7.min(end - start - 1);
                let mask = match kind {
                    FaultKind::BitFlip => 1u64 << 5,
                    _ => u64::MAX,
                };
                self.buf[idx] ^= mask;
                std::hint::black_box(&mut *self.buf);
            }
            for i in start..end {
                let want = f(i);
                let got = self.buf[i];
                if got != want {
                    self.mismatch(i, want, got, name);
                }
            }
            self.verified_bytes.fetch_add(((end - start) * 8) as u64, Ordering::Relaxed);
            start = end;
        }
        true
    }

    fn verify(&mut self, name: &str, f: impl Fn(usize) -> u64) -> bool {
        let n = self.buf.len();
        self.verify_range(0..n, name, f)
    }

    fn mismatch(&mut self, idx: usize, want: u64, got: u64, name: &str) {
        let va = self.base + idx * 8;
        let again = volatile_read(self.buf, idx);
        let do_lookup = self.pfn_lookups < MAX_PFN_LOOKUPS && (self.ctx.errors() as usize) < MAX_PFN_LOOKUPS;
        if do_lookup {
            self.pfn_lookups += 1;
        }
        let (pagemap, pass, worker) = (self.pagemap, self.pass, self.worker);
        self.ctx.report_lazy(worker, || {
            let mask = want ^ got;
            let phys = if do_lookup {
                match physical_address(pagemap, va) {
                    Reading::Value(p) => format!("{p:#x}"),
                    Reading::Unavailable(m) => format!("unavailable ({}: {})", m.kind.label(), m.detail),
                }
            } else {
                "not looked up".to_owned()
            };
            let reread = if again == want {
                "transient (an immediate volatile re-read returned the expected value)"
            } else if again == got {
                "persistent (an immediate re-read returned the same wrong value)"
            } else {
                "unstable (an immediate re-read returned yet another value)"
            };
            (
                format!("{va:#018x}"),
                format!("{want:#018x}"),
                format!("{got:#018x}"),
                format!(
                    "pattern {name}, pass {pass}; flipped bits {mask:#018x} ({} bits); physical address {phys}; {reread}",
                    mask.count_ones()
                ),
            )
        });
    }

    /// Runs one pattern end to end. `false` when stopped before completion.
    pub(crate) fn run(&mut self, kind: PatternKind) -> bool {
        let base = self.base;
        let name = kind.name();
        match kind {
            PatternKind::Solid0 => self.fill(|_| 0) && self.verify(name, |_| 0),
            PatternKind::Solid1 => self.fill(|_| u64::MAX) && self.verify(name, |_| u64::MAX),
            PatternKind::Checkerboard => {
                self.fill(|_| 0xAAAA_AAAA_AAAA_AAAA)
                    && self.verify(name, |_| 0xAAAA_AAAA_AAAA_AAAA)
                    && self.fill(|_| 0x5555_5555_5555_5555)
                    && self.verify(name, |_| 0x5555_5555_5555_5555)
            }
            PatternKind::WalkingOnes | PatternKind::WalkingZeros => {
                let invert = kind == PatternKind::WalkingZeros;
                for step in 0..self.cfg.walking_steps.max(1) as usize {
                    let f = move |i: usize| {
                        let v = 1u64 << ((i + step) % 64);
                        if invert { !v } else { v }
                    };
                    if !(self.fill(f) && self.verify(name, f)) {
                        return false;
                    }
                }
                true
            }
            PatternKind::AddressInAddress => {
                let f = move |i: usize| (base + i * 8) as u64;
                self.fill(f) && self.verify(name, f)
            }
            PatternKind::InverseAddress => {
                let f = move |i: usize| !((base + i * 8) as u64);
                self.fill(f) && self.verify(name, f)
            }
            PatternKind::Random => self.random(name, false),
            PatternKind::BitFade => self.random(name, true),
            PatternKind::BlockMoves => self.block_moves(name),
            PatternKind::ModuloStride => self.modulo_stride(name),
        }
    }

    fn stream_seed(&self) -> u64 {
        mix64(self.cfg.seed ^ (u64::from(self.worker) << 32) ^ u64::from(self.pass))
    }

    /// Seeded random fill, optional wait, then verification by regenerating the stream.
    fn random(&mut self, name: &str, fade: bool) -> bool {
        let seed = self.stream_seed();
        let mut rng = XorShift64Star::new(seed);
        for chunk in self.buf.chunks_mut(CHUNK_WORDS) {
            if self.ctx.should_stop(self.cancel) {
                return false;
            }
            rng.fill_u64(chunk);
        }
        std::hint::black_box(&mut *self.buf);
        if fade {
            let end = std::time::Instant::now() + self.cfg.fade;
            while std::time::Instant::now() < end {
                if self.stop() {
                    return false;
                }
                let left = end.saturating_duration_since(std::time::Instant::now());
                if self.cancel.sleep(left.min(Duration::from_millis(25))) {
                    return false;
                }
            }
        }
        let mut rng = XorShift64Star::new(seed);
        let mut start = 0usize;
        let n = self.buf.len();
        let mut expect = vec![0u64; CHUNK_WORDS.min(n)];
        while start < n {
            let end = (start + CHUNK_WORDS).min(n);
            let e = &mut expect[..end - start];
            rng.fill_u64(e);
            let snapshot: &[u64] = e;
            let ok = self.verify_range(start..end, name, |i| snapshot[i - start]);
            if !ok {
                return false;
            }
            start = end;
        }
        true
    }

    fn block_stream(&self, j: usize, out: &mut [u64]) {
        XorShift64Star::new(self.stream_seed() ^ mix64(j as u64 + 1)).fill_u64(out);
    }

    /// Fill blocks with distinct streams, rotate them one slot up with `memmove`, verify, rotate back, verify.
    fn block_moves(&mut self, name: &str) -> bool {
        let n_words = self.buf.len();
        let bw = (n_words / 4).clamp(1, 8192);
        let nblocks = n_words / bw;
        if nblocks < 3 {
            // Too small to move blocks around: fall back to the address pattern.
            let base = self.base;
            let f = move |i: usize| (base + i * 8) as u64;
            return self.fill(f) && self.verify(name, f);
        }
        let data_blocks = nblocks - 1;
        let mut exp = vec![0u64; bw];
        for j in 0..data_blocks {
            if self.stop() {
                return false;
            }
            self.block_stream(j, &mut exp);
            self.buf[j * bw..(j + 1) * bw].copy_from_slice(&exp);
        }
        std::hint::black_box(&mut *self.buf);
        // Move every block one slot up (descending so nothing is overwritten before it is copied).
        for j in (0..data_blocks).rev() {
            if self.stop() {
                return false;
            }
            self.buf.copy_within(j * bw..(j + 1) * bw, (j + 1) * bw);
        }
        std::hint::black_box(&mut *self.buf);
        for j in 0..data_blocks {
            self.block_stream(j, &mut exp);
            let off = (j + 1) * bw;
            let e = exp.clone();
            if !self.verify_range(off..off + bw, name, |i| e[i - off]) {
                return false;
            }
        }
        // Move them back down.
        for j in 0..data_blocks {
            if self.stop() {
                return false;
            }
            self.buf.copy_within((j + 1) * bw..(j + 2) * bw, j * bw);
        }
        std::hint::black_box(&mut *self.buf);
        for j in 0..data_blocks {
            self.block_stream(j, &mut exp);
            let off = j * bw;
            let e = exp.clone();
            if !self.verify_range(off..off + bw, name, |i| e[i - off]) {
                return false;
            }
        }
        // Words beyond the block grid get the address pattern so every word is covered.
        let tail = nblocks * bw..n_words;
        if !tail.is_empty() {
            let base = self.base;
            let f = move |i: usize| (base + i * 8) as u64;
            for i in tail.clone() {
                self.buf[i] = f(i);
            }
            std::hint::black_box(&mut *self.buf);
            return self.verify_range(tail, name, f);
        }
        true
    }

    /// Writes `p` at every `n`-th word starting at `r`, polling the stop condition about once per
    /// [`CHUNK_WORDS`] words written. `false` when stopped.
    fn stride_write(&mut self, n: usize, r: usize, p: u64) -> bool {
        let len = self.buf.len();
        let span = CHUNK_WORDS.saturating_mul(n);
        let mut i = r;
        while i < len {
            if self.stop() {
                return false;
            }
            let end = i.saturating_add(span).min(len);
            while i < end {
                self.buf[i] = p;
                i = i.saturating_add(n);
            }
        }
        true
    }

    /// Writes `!p` at every word whose index is not `r` modulo `n`, in chunks with a stop check
    /// before each. `false` when stopped.
    fn complement_fill(&mut self, n: usize, r: usize, p: u64) -> bool {
        for (ci, chunk) in self.buf.chunks_mut(CHUNK_WORDS).enumerate() {
            if self.ctx.should_stop(self.cancel) {
                return false;
            }
            let off = ci * CHUNK_WORDS;
            for (k, w) in chunk.iter_mut().enumerate() {
                if (off + k) % n != r {
                    *w = !p;
                }
            }
        }
        true
    }

    /// Modulo-N: for each offset `r`, write `P` at `i % n == r`, then `!P` everywhere else, then verify all.
    /// Every phase polls the stop condition at least once per [`CHUNK_WORDS`] words.
    fn modulo_stride(&mut self, name: &str) -> bool {
        let n = self.cfg.modulo_n.max(2);
        for r in 0..n {
            let p = mix64(self.stream_seed() ^ r as u64);
            if !(self.stride_write(n, r, p) && self.complement_fill(n, r, p)) {
                return false;
            }
            std::hint::black_box(&mut *self.buf);
            if !self.verify(name, |i| if i % n == r { p } else { !p }) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{CollectingSink, TestKind, TestSpec, Unavailable};

    const WORDS: usize = 3 * 4096 + 123; // deliberately not a multiple of any block size

    fn cfg() -> PatternConfig {
        PatternConfig { seed: 99, walking_steps: 5, modulo_n: 4, fade: Duration::from_millis(30) }
    }

    /// Runs `body` with a sweeper over a fresh buffer; returns the buffer, the context errors and mismatches.
    fn with_sweeper<R>(
        spec: &TestSpec,
        words: usize,
        body: impl FnOnce(&mut Sweeper<'_>) -> R,
    ) -> (Vec<u64>, R, CollectingSink, u64) {
        let sink = CollectingSink::new();
        let ctx = RunCtx::new(spec, &sink, None);
        let cancel = CancelToken::new();
        let verified = AtomicU64::new(0);
        let cfg = cfg();
        let mut buf = vec![0u64; words];
        let base = buf.as_ptr() as usize;
        let r = {
            let mut sw = Sweeper {
                buf: &mut buf,
                base,
                worker: 3,
                ctx: &ctx,
                cancel: &cancel,
                pass: 2,
                pagemap: Path::new("/nonexistent/pagemap"),
                pfn_lookups: 0,
                verified_bytes: &verified,
                cfg: &cfg,
            };
            body(&mut sw)
        };
        let errors = ctx.errors();
        (buf, r, sink, errors)
    }

    fn spec() -> TestSpec {
        TestSpec::new(TestKind::Ram, "t")
    }

    #[test]
    fn every_pattern_runs_clean_and_leaves_its_known_final_state() {
        for kind in [
            PatternKind::Solid0,
            PatternKind::Solid1,
            PatternKind::Checkerboard,
            PatternKind::WalkingOnes,
            PatternKind::WalkingZeros,
            PatternKind::AddressInAddress,
            PatternKind::InverseAddress,
            PatternKind::Random,
            PatternKind::BlockMoves,
            PatternKind::ModuloStride,
            PatternKind::BitFade,
        ] {
            let (buf, ok, _sink, errors) = with_sweeper(&spec(), WORDS, |sw| (sw.run(kind), sw.base, sw.stream_seed()));
            let (done, base, seed) = ok;
            assert!(done, "{kind:?}");
            assert_eq!(errors, 0, "{kind:?}");
            let steps = 5usize;
            match kind {
                PatternKind::Solid0 => assert!(buf.iter().all(|&w| w == 0)),
                PatternKind::Solid1 => assert!(buf.iter().all(|&w| w == u64::MAX)),
                PatternKind::Checkerboard => assert!(buf.iter().all(|&w| w == 0x5555_5555_5555_5555)),
                PatternKind::WalkingOnes => {
                    for (i, &w) in buf.iter().enumerate() {
                        assert_eq!(w, 1u64 << ((i + steps - 1) % 64));
                    }
                }
                PatternKind::WalkingZeros => {
                    for (i, &w) in buf.iter().enumerate() {
                        assert_eq!(w, !(1u64 << ((i + steps - 1) % 64)));
                    }
                }
                PatternKind::AddressInAddress => {
                    for (i, &w) in buf.iter().enumerate() {
                        assert_eq!(w, (base + i * 8) as u64);
                    }
                }
                PatternKind::InverseAddress => {
                    for (i, &w) in buf.iter().enumerate() {
                        assert_eq!(w, !((base + i * 8) as u64));
                    }
                }
                PatternKind::Random | PatternKind::BitFade => {
                    let mut rng = XorShift64Star::new(seed);
                    for &w in &buf {
                        assert_eq!(w, rng.next_u64());
                    }
                }
                PatternKind::ModuloStride => {
                    let r = 3;
                    let p = mix64(seed ^ r as u64);
                    for (i, &w) in buf.iter().enumerate() {
                        assert_eq!(w, if i % 4 == r { p } else { !p });
                    }
                }
                PatternKind::BlockMoves => {
                    let bw = (WORDS / 4).clamp(1, 8192);
                    let nblocks = WORDS / bw;
                    let mut exp = vec![0u64; bw];
                    for j in 0..nblocks - 1 {
                        XorShift64Star::new(seed ^ mix64(j as u64 + 1)).fill_u64(&mut exp);
                        assert_eq!(&buf[j * bw..(j + 1) * bw], &exp[..], "block {j}");
                    }
                    for (i, &w) in buf.iter().enumerate().skip(nblocks * bw) {
                        assert_eq!(w, (base + i * 8) as u64, "tail word {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn real_memory_corruption_is_found_with_exact_address_and_mask() {
        for kind in
            [PatternKind::Solid0, PatternKind::Solid1, PatternKind::AddressInAddress, PatternKind::InverseAddress]
        {
            let sp = spec();
            let (_buf, (base, _), sink, errors) = with_sweeper(&sp, WORDS, |sw| {
                let base = sw.base;
                let ok = match kind {
                    PatternKind::Solid0 => sw.fill(|_| 0),
                    PatternKind::Solid1 => sw.fill(|_| u64::MAX),
                    PatternKind::AddressInAddress => sw.fill(move |i| (base + i * 8) as u64),
                    _ => sw.fill(move |i| !((base + i * 8) as u64)),
                };
                assert!(ok);
                // Hardware fault stand-in: flip bit 9 of one word and bit 63 of another.
                sw.buf[1000] ^= 1 << 9;
                sw.buf[WORDS - 1] ^= 1 << 63;
                let f: Box<dyn Fn(usize) -> u64> = match kind {
                    PatternKind::Solid0 => Box::new(|_| 0),
                    PatternKind::Solid1 => Box::new(|_| u64::MAX),
                    PatternKind::AddressInAddress => Box::new(move |i| (base + i * 8) as u64),
                    _ => Box::new(move |i| !((base + i * 8) as u64)),
                };
                (base, sw.verify(kind.name(), f))
            });
            assert_eq!(errors, 2, "{kind:?}");
            let ms = sink.mismatches();
            assert_eq!(ms[0].location, format!("{:#018x}", base + 1000 * 8));
            assert_eq!(ms[1].location, format!("{:#018x}", base + (WORDS - 1) * 8));
            assert!(ms[0].detail.contains("flipped bits 0x0000000000000200 (1 bits)"), "{}", ms[0].detail);
            assert!(
                ms[0].detail.contains("persistent") && ms[0].detail.contains("physical address"),
                "{}",
                ms[0].detail
            );
            assert!(ms[0].detail.contains(&format!("pattern {}", kind.name())) && ms[0].detail.contains("pass 2"));
            assert_eq!(ms[0].worker, 3);
            assert_ne!(ms[0].expected, ms[0].actual);
        }
    }

    #[test]
    fn injected_fault_lands_in_the_expected_chunk() {
        use hypsicare_core::testing::{FaultInjection, FaultKind};
        let sp = spec();
        let sink = CollectingSink::new();
        let fault = FaultInjection { after_ops: 2, kind: FaultKind::BitFlip };
        let ctx = RunCtx::new(&sp, &sink, Some(fault));
        let cancel = CancelToken::new();
        let verified = AtomicU64::new(0);
        let cfg = cfg();
        let words = 4 * CHUNK_WORDS;
        let mut buf = vec![0u64; words];
        let base = buf.as_ptr() as usize;
        let mut sw = Sweeper {
            buf: &mut buf,
            base,
            worker: 0,
            ctx: &ctx,
            cancel: &cancel,
            pass: 1,
            pagemap: Path::new("/nonexistent"),
            pfn_lookups: 0,
            verified_bytes: &verified,
            cfg: &cfg,
        };
        assert!(sw.run(PatternKind::Solid0));
        assert_eq!(ctx.errors(), 1);
        let m = &sink.mismatches()[0];
        assert_eq!(m.location, format!("{:#018x}", base + (2 * CHUNK_WORDS + 7) * 8));
        assert_eq!(m.actual, "0x0000000000000020");
        assert_eq!(verified.load(Ordering::Relaxed), (words * 8) as u64);
    }

    #[test]
    fn modulo_stride_and_random_detect_corruption() {
        let (_b, _r, sink, errors) = with_sweeper(&spec(), 5000, |sw| {
            let seed = sw.stream_seed();
            let mut rng = XorShift64Star::new(seed);
            let mut exp = vec![0u64; 5000];
            rng.fill_u64(&mut exp);
            sw.buf.copy_from_slice(&exp);
            sw.buf[4321] = !sw.buf[4321];
            sw.verify_range(0..5000, "random", |i| exp[i])
        });
        assert_eq!(errors, 1);
        assert!(sink.mismatches()[0].detail.contains("flipped bits 0xffffffffffffffff (64 bits)"));
    }

    /// Regression: the complement loop of the modulo pattern used to walk the whole region without
    /// polling the cancel token (about 54 ms per 64 MiB in release, several times that in debug).
    #[test]
    fn modulo_stride_stops_within_100ms_of_cancellation() {
        let words = 6 * 1024 * 1024; // 48 MiB
        let sp = spec();
        let ctx = RunCtx::new(&sp, &hypsicare_core::NullSink, None);
        let cancel = CancelToken::new();
        let verified = AtomicU64::new(0);
        let cfg = PatternConfig { modulo_n: 20, ..cfg() };
        let mut buf = vec![0u64; words];
        let base = buf.as_ptr() as usize;
        let c2 = cancel.clone();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let t = std::time::Instant::now();
            c2.cancel();
            t
        });
        let mut sw = Sweeper {
            buf: &mut buf,
            base,
            worker: 0,
            ctx: &ctx,
            cancel: &cancel,
            pass: 1,
            pagemap: Path::new("/nonexistent"),
            pfn_lookups: 0,
            verified_bytes: &verified,
            cfg: &cfg,
        };
        let finished = sw.run(PatternKind::ModuloStride);
        let latency = canceller.join().unwrap().elapsed();
        assert!(!finished, "the pattern must have been cut short");
        assert!(latency < Duration::from_millis(100), "stop took {latency:?}");
    }

    /// Deterministic form of the cancellation regression: with the token already cancelled, neither
    /// phase of the modulo pattern may touch more than its first chunk.
    #[test]
    fn modulo_phases_poll_the_stop_condition_per_chunk() {
        let sp = spec();
        let words = 4 * CHUNK_WORDS;
        let (buf, results, _sink, _errors) = with_sweeper(&sp, words, |sw| {
            // The sweeper's own token is private to `with_sweeper`; cancel through a fresh one.
            let token = CancelToken::new();
            token.cancel();
            let mut sw2 = Sweeper {
                buf: &mut *sw.buf,
                base: sw.base,
                worker: 0,
                ctx: sw.ctx,
                cancel: &token,
                pass: 1,
                pagemap: Path::new("/nonexistent"),
                pfn_lookups: 0,
                verified_bytes: sw.verified_bytes,
                cfg: sw.cfg,
            };
            let a = sw2.stride_write(3, 0, 0xDEAD);
            let b = sw2.complement_fill(3, 0, 0xDEAD);
            (a, b)
        });
        assert_eq!(results, (false, false), "both phases must observe the cancellation");
        assert!(buf.iter().all(|&w| w == 0), "nothing may be written once the run is cancelled");
    }

    #[test]
    fn pagemap_entries() {
        assert_eq!(pagemap_frame((1 << 63) | 0x1234), Reading::new(0x1234));
        assert!(matches!(
            pagemap_frame(1 << 63),
            Reading::Unavailable(m) if m.kind == Unavailable::PermissionDenied
        ));
        assert!(matches!(pagemap_frame(0), Reading::Unavailable(m) if m.kind == Unavailable::NotPresent));
        assert!(matches!(pagemap_frame(1 << 62), Reading::Unavailable(m) if m.kind == Unavailable::NotPresent));
    }

    #[test]
    fn physical_address_from_synthetic_pagemap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pagemap");
        let ps = page_size();
        let mut data = vec![0u8; 8 * 4];
        data[16..24].copy_from_slice(&((1u64 << 63) | 0x42).to_le_bytes());
        std::fs::write(&path, data).unwrap();
        let va = 2 * ps + 100;
        assert_eq!(physical_address(&path, va), Reading::new(0x42 * ps as u64 + 100));
        // Entry for page 1 is zero: not present.
        assert!(physical_address(&path, ps + 1).is_unavailable());
        // Beyond the file end and a missing file are unavailable, never zero.
        assert!(physical_address(&path, 100 * ps).is_unavailable());
        assert!(physical_address(&dir.path().join("nope"), 0).is_unavailable());
    }

    #[test]
    fn real_pagemap_never_yields_a_fake_zero() {
        let x = 5u64;
        let va = std::ptr::addr_of!(x) as usize;
        match physical_address(Path::new("/proc/self/pagemap"), va) {
            Reading::Value(p) => assert!(p != 0),
            Reading::Unavailable(_) => {}
        }
    }

    proptest::proptest! {
        #[test]
        fn pagemap_frame_never_invents_a_frame(entry in proptest::prelude::any::<u64>()) {
            match pagemap_frame(entry) {
                Reading::Value(pfn) => {
                    proptest::prop_assert!(entry >> 63 == 1 && (entry >> 62) & 1 == 0);
                    proptest::prop_assert!(pfn != 0 && pfn == entry & ((1 << 55) - 1));
                }
                Reading::Unavailable(_) => {}
            }
        }

        #[test]
        fn physical_address_survives_garbage_pagemap_files(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64), va in 0usize..1_000_000) {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("pm");
            std::fs::write(&p, bytes).unwrap();
            let _ = physical_address(&p, va);
        }
    }
}
