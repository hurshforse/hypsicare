//! Double-read verification of a file or block device ([`hypsicare_core::TestKind::StorageRead`]).
//!
//! Data is read in windows. Each window is read twice (with the page cache bypassed via `O_DIRECT`
//! or dropped via `posix_fadvise` when direct I/O is unavailable) and the two reads are compared
//! byte for byte. A difference means the storage stack returned different data for the same
//! location, which is a verified error. The test is read-only by construction: the target is opened
//! `O_RDONLY` and nothing in this module can write.
//!
//! Honest limit: two identical reads prove the device is *consistent*, not that the content is
//! *correct*; verify contents with the data's own checksums for that.

use super::target::{AlignedBuf, OpenError, ReadOnlyTarget, Residency, hex_prefix};
use crate::common::{FaultGate, RunCtx, early_result, parse_params};
use hypsicare_core::testing::FaultKind;
use hypsicare_core::{CancelToken, Coverage, DiagnosticTest, Reading, Score, TestResult, TestSink, TestSpec, Verdict};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Granularity at which differences are counted and reported.
pub const DIFF_UNIT: usize = 4096;

/// Parameters of [`StorageVerify`] (`TestSpec::params`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageVerifyParams {
    /// File or block device to read (required).
    pub path: PathBuf,
    /// Prefer `O_DIRECT`.
    pub direct: bool,
    /// Read size in bytes (multiple of 4096, clamped to 4 KiB..64 MiB).
    pub block_bytes: usize,
    /// Window size: how much is read before the second read of it starts.
    pub window_bytes: usize,
    /// Start offset (rounded down to 4096).
    pub start_offset: u64,
    /// Limit on bytes examined from the start offset (`None` = to the end).
    pub max_bytes: Option<u64>,
    /// Progress interval in milliseconds.
    pub progress_interval_ms: u64,
}

impl Default for StorageVerifyParams {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            direct: true,
            block_bytes: 1 << 20,
            window_bytes: 16 << 20,
            start_offset: 0,
            max_bytes: None,
            progress_interval_ms: 250,
        }
    }
}

/// Hook invoked between the first and the second read of every window (`window_start`, `window_len`).
/// Production code never sets it; tests use it to corrupt data between the two reads.
pub type BetweenReadsHook = Box<dyn FnMut(u64, u64) + Send>;

/// Hook deciding per block read (`read_number` 1 or 2, absolute `offset`) whether that read fails
/// with `EIO`. Production code never sets it; tests use it to simulate a failing sector.
pub type ReadErrorHook = Box<dyn FnMut(u8, u64) -> bool + Send>;

/// The double-read verification engine.
pub struct StorageVerify {
    spec: TestSpec,
    gate: FaultGate,
    hook: Option<BetweenReadsHook>,
    error_hook: Option<ReadErrorHook>,
}

impl std::fmt::Debug for StorageVerify {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageVerify").field("spec", &self.spec).field("hook", &self.hook.is_some()).finish()
    }
}

impl StorageVerify {
    /// A verification test for `spec`.
    #[must_use]
    pub fn new(spec: TestSpec) -> Self {
        Self { spec, gate: FaultGate::default(), hook: None, error_hook: None }
    }

    /// Overrides the fault-injection gate.
    #[must_use]
    pub fn with_fault_gate(mut self, gate: FaultGate) -> Self {
        self.gate = gate;
        self
    }

    /// Installs the between-reads test hook.
    #[must_use]
    pub fn with_between_reads_hook(mut self, hook: BetweenReadsHook) -> Self {
        self.hook = Some(hook);
        self
    }

    /// Installs the simulated read-error test hook.
    #[must_use]
    pub fn with_read_error_hook(mut self, hook: ReadErrorHook) -> Self {
        self.error_hook = Some(hook);
        self
    }
}

/// What one block read returned.
#[derive(Debug)]
enum BlockOutcome {
    /// Bytes actually read (less than the block size only at end of file).
    Read(usize),
    /// The read failed; the block's buffer range is zero-filled and must not be compared.
    Failed(String),
}

/// One block of a window read.
#[derive(Debug)]
struct BlockRead {
    /// Offset of the block inside the window.
    pos: usize,
    /// Requested bytes.
    want: usize,
    outcome: BlockOutcome,
}

/// Reads a window block by block into `buf`, recording per block what happened. Reading stops at the
/// first short read (end of file). `fail(offset)` can turn a read into an `EIO` (tests). `None` when
/// stopped.
fn read_window(
    target: &ReadOnlyTarget,
    buf: &mut [u8],
    off: u64,
    block: usize,
    stop: &dyn Fn() -> bool,
    fail: &mut dyn FnMut(u64) -> bool,
) -> Option<Vec<BlockRead>> {
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        if stop() {
            return None;
        }
        let end = (pos + block).min(buf.len());
        let abs = off + pos as u64;
        let res =
            if fail(abs) { Err(std::io::Error::from_raw_os_error(5)) } else { target.read_at(&mut buf[pos..end], abs) };
        match res {
            Ok(n) => {
                blocks.push(BlockRead { pos, want: end - pos, outcome: BlockOutcome::Read(n) });
                if n < end - pos {
                    break; // end of file inside the window: nothing further to read
                }
            }
            Err(e) => {
                buf[pos..end].fill(0);
                blocks.push(BlockRead { pos, want: end - pos, outcome: BlockOutcome::Failed(e.to_string()) });
            }
        }
        pos = end;
    }
    Some(blocks)
}

/// Result of comparing the two reads of one window.
#[derive(Debug, Default)]
struct WindowStats {
    /// Bytes read twice successfully and compared.
    covered: u64,
    /// Bytes of blocks that failed to read in at least one of the two reads (each block once).
    unreadable: u64,
    /// Bytes read from the target by both reads together (for throughput).
    read_bytes: u64,
    /// Both reads ended at the same offset inside the window although more was expected.
    shrunk_at: Option<usize>,
}

struct Compare<'a> {
    ctx: &'a RunCtx<'a>,
    target: &'a ReadOnlyTarget,
    off: u64,
    len: usize,
    injected: Option<FaultKind>,
}

impl Compare<'_> {
    fn read_error(&self, which: u8, pos: usize, msg: &str) {
        self.ctx.report(
            0,
            format!("offset {:#x}", self.off + pos as u64),
            "readable".into(),
            "read error".into(),
            format!("read {which} failed: {msg}{}", inj_note(self.injected)),
        );
    }

    /// Compares the blocks both reads returned; every block is judged on its own, so one failing
    /// block never shifts, truncates or poisons the comparison of its neighbours.
    fn run(
        &self,
        r1: &[BlockRead],
        r2: &[BlockRead],
        (b1, b2): (&[u8], &[u8]),
        third: &mut AlignedBuf,
        itemised: &mut usize,
    ) -> WindowStats {
        let mut st = WindowStats::default();
        for j in 0..r1.len().max(r2.len()) {
            let (x, y) = (r1.get(j), r2.get(j));
            let Some(first) = x.or(y) else { break };
            // Part of the block that belongs to the requested range (the buffer is rounded up).
            let real = first.want.min(self.len.saturating_sub(first.pos));
            for blk in [x, y] {
                if let Some(BlockRead { outcome: BlockOutcome::Read(n), .. }) = blk {
                    st.read_bytes += *n as u64;
                }
            }
            let failed = |b: Option<&BlockRead>| matches!(b, Some(BlockRead { outcome: BlockOutcome::Failed(_), .. }));
            if failed(x) || failed(y) {
                st.unreadable += real as u64;
                for (which, blk) in [(1u8, x), (2u8, y)] {
                    if let Some(BlockRead { outcome: BlockOutcome::Failed(msg), pos, .. }) = blk {
                        self.read_error(which, *pos, msg);
                    }
                }
                continue;
            }
            let (Some(BlockRead { outcome: BlockOutcome::Read(g1), pos, want, .. }), Some(b)) = (x, y) else {
                // Only one read reached this block: the length difference was reported at the block before.
                continue;
            };
            let BlockOutcome::Read(g2) = b.outcome else { continue };
            let (g1, pos, want) = (*g1, *pos, *want);
            if g1 != g2 {
                self.ctx.report(
                    0,
                    format!("offset {:#x}", self.off + (pos + g1.min(g2)) as u64),
                    format!("{g1} bytes"),
                    format!("{g2} bytes"),
                    format!(
                        "the two reads of this block returned different lengths (short read){}",
                        inj_note(self.injected)
                    ),
                );
            } else if g1 < want && st.shrunk_at.is_none() {
                st.shrunk_at = Some(pos + g1);
            }
            let cmp = g1.min(g2).min(real);
            st.covered += cmp as u64;
            self.diff(pos, (&b1[pos..pos + cmp], &b2[pos..pos + cmp]), third, itemised);
        }
        st
    }

    /// Reports every 4 KiB unit of `c1`/`c2` (data at window offset `pos`) that differs.
    fn diff(&self, pos: usize, (s1, s2): (&[u8], &[u8]), third: &mut AlignedBuf, itemised: &mut usize) {
        if s1 == s2 {
            return;
        }
        for (u, (c1, c2)) in s1.chunks(DIFF_UNIT).zip(s2.chunks(DIFF_UNIT)).enumerate() {
            if c1 == c2 {
                continue;
            }
            let first = c1.iter().zip(c2).position(|(a, b)| a != b).unwrap_or(0);
            let ndiff = c1.iter().zip(c2).filter(|(a, b)| a != b).count();
            let unit_off = self.off + (pos + u * DIFF_UNIT) as u64;
            let mut detail = format!(
                "first differing byte at offset {:#x}; {} in this 4 KiB unit between read 1 and read 2",
                unit_off + first as u64,
                crate::common::counted(ndiff, "byte differs", "bytes differ")
            );
            if *itemised < 32 {
                *itemised += 1;
                // A third read says which of the two was the odd one out. It uses a 4096-aligned,
                // 4096-long buffer so it is valid under O_DIRECT as well.
                match self.target.read_at(&mut third.as_mut_slice()[..DIFF_UNIT], unit_off) {
                    Ok(got) if got >= c1.len() => {
                        let t3 = &third.as_slice()[..c1.len()];
                        detail.push_str(if t3 == c1 {
                            "; a third read matched read 1 (read 2 was the odd one out)"
                        } else if t3 == c2 {
                            "; a third read matched read 2 (the data changed after read 1)"
                        } else {
                            "; a third read matched neither (unstable data)"
                        });
                    }
                    Ok(got) => detail.push_str(&format!(
                        "; the third read returned only {got} bytes, so it could not tell which read was right"
                    )),
                    Err(e) => detail
                        .push_str(&format!("; the third read failed ({e}), so it could not tell which read was right")),
                }
            }
            detail.push_str(&inj_note(self.injected));
            self.ctx.report(
                0,
                format!("offset {:#x}", unit_off + first as u64),
                hex_prefix(&c1[first..], 16),
                hex_prefix(&c2[first..], 16),
                detail,
            );
        }
    }
}

impl DiagnosticTest for StorageVerify {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let params: StorageVerifyParams = match parse_params(&self.spec) {
            Ok(p) => p,
            Err(e) => return early_result(&self.spec, Verdict::Failed { reason: e }, vec![]),
        };
        let fault = match self.gate.extract(&self.spec.params) {
            Ok(f) => f,
            Err(e) => {
                return early_result(
                    &self.spec,
                    Verdict::Unsupported { reason: format!("fault injection refused: {e}") },
                    vec![],
                );
            }
        };
        let ctx = RunCtx::new(&self.spec, sink, fault);
        if params.path.as_os_str().is_empty() {
            return ctx.failed("parameter `path` is required");
        }
        let (target, notes) = match ReadOnlyTarget::open(&params.path, params.direct) {
            Ok(t) => t,
            Err(OpenError::Unsupported(m)) => return ctx.unsupported(m.detail),
            Err(OpenError::Failed(e)) => return ctx.failed(e),
        };
        for n in notes {
            ctx.note(n);
        }
        let block = (params.block_bytes.clamp(4096, 64 << 20)) / 4096 * 4096;
        let window = (params.window_bytes.max(block) / block * block).max(block);
        let start = params.start_offset / 4096 * 4096;
        if start >= target.size() {
            return ctx.unsupported(format!(
                "start offset {start} is beyond the end of the target ({} bytes)",
                target.size()
            ));
        }
        let span = (target.size() - start).min(params.max_bytes.unwrap_or(u64::MAX));
        if span == 0 {
            return ctx.unsupported("nothing to read: the selected range is empty");
        }
        let (mut b1, mut b2, mut third) =
            match (AlignedBuf::new(window), AlignedBuf::new(window), AlignedBuf::new(DIFF_UNIT)) {
                (Ok(a), Ok(b), Ok(c)) => (a, b, c),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                    return ctx.failed(format!("could not allocate read windows: {e}"));
                }
            };
        ctx.note(format!(
            "double-read verification of {} ({} bytes, {} windows of {} KiB, {} reads)",
            target.path().display(),
            span,
            span.div_ceil(window as u64),
            window / 1024,
            if target.is_direct() { "O_DIRECT" } else { "buffered" }
        ));

        let stop = || ctx.should_stop(cancel);
        let mut done = 0u64;
        let mut covered = 0u64;
        let mut cache_unproven = 0u64;
        let mut unreadable = 0u64;
        let mut read_time = Duration::ZERO;
        let mut bytes_read = 0u64;
        let mut last = Instant::now();
        let every = Duration::from_millis(params.progress_interval_ms.max(10));
        let mut natural_end = true;
        let mut diffs_itemised = 0usize;
        let mut shrunk = false;
        while done < span {
            if stop() {
                natural_end = false;
                break;
            }
            let off = start + done;
            let len = (window as u64).min(span - done) as usize;
            let t = Instant::now();
            let rounded = len.next_multiple_of(4096);
            let mut fail1 = |o: u64| self.error_hook.as_mut().is_some_and(|h| h(1, o));
            let Some(r1) = read_window(&target, &mut b1.as_mut_slice()[..rounded], off, block, &stop, &mut fail1)
            else {
                natural_end = false;
                break;
            };
            read_time += t.elapsed();
            if let Some(h) = self.hook.as_mut() {
                h(off, len as u64);
            }
            let mut cache_served = false;
            if !target.is_direct() {
                target.drop_cache(off, len as u64);
                // The kernel never drops dirty or mapped pages, and some filesystems ignore the advice: a second
                // read of cached pages compares the cache with itself and says nothing about the device.
                cache_served = target.residency(off, len as u64) != Residency::Evicted;
            }
            let t = Instant::now();
            let mut fail2 = |o: u64| self.error_hook.as_mut().is_some_and(|h| h(2, o));
            let Some(mut r2) = read_window(&target, &mut b2.as_mut_slice()[..rounded], off, block, &stop, &mut fail2)
            else {
                natural_end = false;
                break;
            };
            read_time += t.elapsed();
            // Fault injection acts on the second read's data / length.
            let mut injected = None;
            if let Some(kind) = ctx.fault() {
                injected = Some(kind);
                match kind {
                    FaultKind::ShortRead => {
                        if let Some(BlockRead { outcome: BlockOutcome::Read(g), .. }) =
                            r2.iter_mut().rev().find(|b| matches!(b.outcome, BlockOutcome::Read(_)))
                        {
                            *g = g.saturating_sub(512);
                        }
                    }
                    FaultKind::BitFlip => {
                        if matches!(r2.first(), Some(BlockRead { outcome: BlockOutcome::Read(g), .. }) if *g > 17) {
                            b2.as_mut_slice()[17] ^= 1 << 3;
                        }
                    }
                    FaultKind::WrongResult | FaultKind::ShortWrite => {
                        if matches!(r2.first(), Some(BlockRead { outcome: BlockOutcome::Read(g), .. }) if *g > 17) {
                            let v = &mut b2.as_mut_slice()[17];
                            *v = !*v;
                        }
                    }
                }
            }
            let cmp = Compare { ctx: &ctx, target: &target, off, len, injected };
            let st = cmp.run(&r1, &r2, (b1.as_slice(), b2.as_slice()), &mut third, &mut diffs_itemised);
            if cache_served {
                cache_unproven += st.covered;
            } else {
                covered += st.covered;
            }
            unreadable += st.unreadable;
            bytes_read += st.read_bytes;
            if let Some(at) = st.shrunk_at.filter(|&at| at < len) {
                ctx.note(format!(
                    "target ended early at offset {:#x}: it is shorter than when the test started",
                    off + at as u64
                ));
                shrunk = true;
                natural_end = false;
                done += at as u64;
                break;
            }
            done += len as u64;
            if last.elapsed() >= every {
                last = Instant::now();
                ctx.progress(
                    "double-read verification",
                    Some((done as f64 / span as f64) as f32),
                    vec![
                        ("bytes_verified".into(), covered as f64),
                        ("read_mib_per_s".into(), bytes_read as f64 / 1_048_576.0 / read_time.as_secs_f64().max(1e-9)),
                    ],
                );
            }
        }
        if shrunk {
            ctx.request_stop("the target ended before the planned range was read (it shrank while being tested)");
        }
        if cache_unproven > 0 {
            let msg = format!(
                "{cache_unproven} of {span} bytes were compared twice but the second read could not be shown to come \
                 from the device: after posix_fadvise(DONTNEED) their pages were still in the page cache (dirty or \
                 mapped pages are never dropped, some filesystems ignore the advice) or their residency could not be \
                 checked. Those bytes are not counted as verified; use direct I/O (O_DIRECT) for a device-level check"
            );
            if covered == 0 {
                return ctx.unsupported(msg);
            }
            natural_end = false;
            ctx.request_stop(&msg);
        }
        ctx.result_note(
            "two identical reads show the device returned consistent data; they do not prove the content is correct (use the data's own checksums for that)",
        );
        let not_examined = span.saturating_sub(done);
        let coverage = Coverage {
            requested_bytes: span,
            covered_bytes: covered,
            inaccessible_bytes: Reading::new(unreadable),
            note: format!(
                "{covered} of {span} bytes read twice from the device and compared; {unreadable} bytes could not be read (inaccessible); {not_examined} bytes were not reached because the run ended early; range starts at offset {start}"
            ),
        };
        let scores = vec![Score {
            name: "storage_verify_read_throughput".into(),
            value: bytes_read as f64 / 1_000_000.0 / read_time.as_secs_f64().max(1e-9),
            unit: "MB/s".into(),
            higher_is_better: true,
        }];
        ctx.finish(cancel, natural_end, Some(coverage), scores)
    }
}

fn inj_note(k: Option<FaultKind>) -> String {
    k.map_or_else(String::new, |_| "; FAULT INJECTION ACTIVE".to_owned())
}
