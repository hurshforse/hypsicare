//! Bounded temporary-file write test ([`hypsicare_core::TestKind::StorageWrite`]).
//!
//! Data preservation by construction:
//!
//! * the engine only ever *creates* a new file (`create_new`, mode 0600) inside a user-chosen
//!   directory; it never opens an existing file or a device for writing and takes no device path;
//! * the file size is capped by `ResourceBudget::disk_bytes` (or [`DEFAULT_CAP_BYTES`]) and the test
//!   refuses to run when free space would drop below a reserve;
//! * the file is removed by an RAII guard on every exit path: completion, cancellation, error or panic.
//!
//! Each pass writes a pattern, `fsync`s, drops the page cache, reads the file back (direct when
//! possible) and compares against the regenerated pattern.

use super::target::{AlignedBuf, ReadOnlyTarget, hex_prefix};
use crate::common::{FaultGate, RunCtx, early_result, parse_params};
use crate::rng::XorShift64Star;
use hypsicare_core::testing::FaultKind;
use hypsicare_core::{CancelToken, Coverage, DiagnosticTest, Reading, Score, TestResult, TestSink, TestSpec, Verdict};
use serde::{Deserialize, Serialize};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// File size cap used when the budget gives no `disk_bytes`.
pub const DEFAULT_CAP_BYTES: u64 = 64 << 20;
/// Default free space that must remain after the test file exists.
pub const DEFAULT_FREE_RESERVE_BYTES: u64 = 1 << 30;

/// Content written to the temporary file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WritePattern {
    /// Seeded pseudo-random data (different for every block).
    Random,
    /// All zero bytes.
    Zeros,
    /// All `0xFF` bytes.
    Ones,
    /// `0xAA` and `0x55` blocks alternating.
    Alternating,
}

impl WritePattern {
    /// Stable name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::Zeros => "zeros",
            Self::Ones => "ones",
            Self::Alternating => "alternating",
        }
    }

    /// Fills `out` with the content of block number `index` for `seed`.
    pub fn fill(self, seed: u64, index: u64, out: &mut [u8]) {
        match self {
            Self::Random => XorShift64Star::new(seed ^ index.wrapping_mul(0x9E37_79B9_7F4A_7C15)).fill_bytes(out),
            Self::Zeros => out.fill(0),
            Self::Ones => out.fill(0xFF),
            Self::Alternating => out.fill(if index.is_multiple_of(2) { 0xAA } else { 0x55 }),
        }
    }
}

/// Parameters of [`StorageWriteTest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageWriteParams {
    /// Directory in which the temporary file is created (required).
    pub dir: PathBuf,
    /// Requested file size; clamped to the disk budget.
    pub size_bytes: Option<u64>,
    /// Write/read block size (multiple of 4096).
    pub block_bytes: usize,
    /// Patterns, one write + read-back pass each.
    pub patterns: Vec<WritePattern>,
    /// Seed for the random pattern.
    pub seed: u64,
    /// Free space that must remain after allocation.
    pub free_reserve_bytes: u64,
    /// Try `O_DIRECT` for the read-back.
    pub direct_readback: bool,
}

impl Default for StorageWriteParams {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            size_bytes: None,
            block_bytes: 1 << 20,
            patterns: vec![WritePattern::Random, WritePattern::Alternating],
            seed: 0x57_51_7E,
            free_reserve_bytes: DEFAULT_FREE_RESERVE_BYTES,
            direct_readback: true,
        }
    }
}

/// Test hook: called with the file path after `fsync`, before the read-back of each pass.
pub type AfterWriteHook = Box<dyn FnMut(&Path) + Send>;

/// Removes the temporary file when dropped.
#[derive(Debug)]
struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Free bytes available to unprivileged users on the filesystem of `dir`.
///
/// # Errors
/// The OS error from `statvfs`.
pub fn free_space(dir: &Path) -> io::Result<u64> {
    let v = rustix::fs::statvfs(dir).map_err(io::Error::from)?;
    Ok(v.f_bavail.saturating_mul(v.f_frsize))
}

/// The bounded write test engine.
pub struct StorageWriteTest {
    spec: TestSpec,
    gate: FaultGate,
    after_write: Option<AfterWriteHook>,
    free_space_override: Option<u64>,
    enospc_after_bytes: Option<u64>,
}

impl std::fmt::Debug for StorageWriteTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageWriteTest").field("spec", &self.spec).finish_non_exhaustive()
    }
}

impl StorageWriteTest {
    /// A write test for `spec`.
    #[must_use]
    pub fn new(spec: TestSpec) -> Self {
        Self {
            spec,
            gate: FaultGate::default(),
            after_write: None,
            free_space_override: None,
            enospc_after_bytes: None,
        }
    }

    /// Overrides the fault-injection gate.
    #[must_use]
    pub fn with_fault_gate(mut self, gate: FaultGate) -> Self {
        self.gate = gate;
        self
    }

    /// Installs the after-write test hook.
    #[must_use]
    pub fn with_after_write_hook(mut self, hook: AfterWriteHook) -> Self {
        self.after_write = Some(hook);
        self
    }

    /// Test hook: pretend the filesystem has this many free bytes.
    #[must_use]
    pub fn with_free_space_override(mut self, bytes: u64) -> Self {
        self.free_space_override = Some(bytes);
        self
    }

    /// Test hook: make writes fail with `ENOSPC` once this many bytes were written.
    #[must_use]
    pub fn with_simulated_enospc_after(mut self, bytes: u64) -> Self {
        self.enospc_after_bytes = Some(bytes);
        self
    }
}

fn forbidden_dir(dir: &Path) -> bool {
    ["/dev", "/proc", "/sys"].iter().any(|p| dir.starts_with(p))
}

impl DiagnosticTest for StorageWriteTest {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    #[allow(clippy::too_many_lines)]
    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let params: StorageWriteParams = match parse_params(&self.spec) {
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
        if params.dir.as_os_str().is_empty() {
            return ctx.failed("parameter `dir` is required");
        }
        if params.patterns.is_empty() {
            return ctx.failed("no patterns selected");
        }
        let dir = match std::fs::canonicalize(&params.dir) {
            Ok(d) => d,
            Err(e) => return ctx.unsupported(format!("directory {} is not usable: {e}", params.dir.display())),
        };
        if !dir.is_dir() || forbidden_dir(&dir) {
            return ctx.unsupported(format!("{} is not a suitable directory for a temporary test file", dir.display()));
        }
        // Size: requested, capped by the disk budget (never exceeded).
        let cap = self.spec.budget.disk_bytes.unwrap_or(DEFAULT_CAP_BYTES);
        if self.spec.budget.disk_bytes.is_none() {
            ctx.result_note(format!(
                "no disk budget given; file size capped at the default {} MiB",
                DEFAULT_CAP_BYTES >> 20
            ));
        }
        let requested = params.size_bytes.unwrap_or(cap);
        let block = params.block_bytes.clamp(4096, 64 << 20) / 4096 * 4096;
        let size = requested.min(cap) / block as u64 * block as u64;
        if size == 0 {
            return ctx.unsupported(format!("the disk budget ({cap} bytes) is smaller than one {block}-byte block"));
        }
        if requested > cap {
            ctx.result_note(format!(
                "requested {requested} bytes reduced to the disk budget cap of {cap} bytes (file size {size})"
            ));
        }
        let free = match self.free_space_override.map_or_else(|| free_space(&dir), Ok) {
            Ok(f) => f,
            Err(e) => return ctx.unsupported(format!("cannot determine free space of {}: {e}", dir.display())),
        };
        if free < size.saturating_add(params.free_reserve_bytes) {
            return ctx.unsupported(format!(
                "low free space: {} MiB available, the test needs {} MiB plus a {} MiB reserve; nothing was written",
                free >> 20,
                size >> 20,
                params.free_reserve_bytes >> 20
            ));
        }

        let path = dir.join(format!(".hypsicare-write-test-{}.tmp", ctx.run.as_str()));
        let file = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return ctx.unsupported(format!("cannot create a file in {}: permission denied", dir.display()));
            }
            Err(e) => return ctx.failed(format!("cannot create the test file in {}: {e}", dir.display())),
        };
        let guard = TempFileGuard { path: path.clone() };
        match file.metadata() {
            Ok(m) if m.is_file() => {}
            _ => return ctx.failed("the created test file is not a regular file"),
        }
        ctx.note(format!(
            "temporary test file {} ({} MiB), removed on completion, cancel or failure",
            path.display(),
            size >> 20
        ));

        let mut wbuf = match AlignedBuf::new(block) {
            Ok(b) => b,
            Err(e) => return ctx.failed(e),
        };
        let mut rbuf = match AlignedBuf::new(block) {
            Ok(b) => b,
            Err(e) => return ctx.failed(e),
        };
        let mut hook = self.after_write.take();
        let nblocks = size / block as u64;
        let total_steps = params.patterns.len() as f32 * 2.0;
        let mut step = 0f32;
        let mut written_total = 0u64;
        let mut write_time = Duration::ZERO;
        let mut read_time = Duration::ZERO;
        let mut fsync_time = Duration::ZERO;
        let mut read_total = 0u64;
        // Bytes of the file read back and compared in the most complete pass, and bytes whose
        // read-back failed: coverage is what was verified, not what was written.
        let mut verified_bytes = 0u64;
        let mut unreadable = 0u64;
        let mut natural_end = true;
        let mut direct_used = false;
        let mut notes_direct = Vec::new();

        'patterns: for &pattern in &params.patterns {
            // ---- write phase
            let mut last = Instant::now();
            for bi in 0..nblocks {
                if ctx.should_stop(cancel) {
                    natural_end = false;
                    break 'patterns;
                }
                let off = bi * block as u64;
                assert!(off + block as u64 <= size, "write beyond the capped file size");
                let data = &mut wbuf.as_mut_slice()[..block];
                pattern.fill(params.seed, bi, data);
                let write_fault = if ctx.fault_kind() == Some(FaultKind::ShortRead) { None } else { ctx.fault() };
                match write_fault {
                    Some(FaultKind::BitFlip) => data[17] ^= 1 << 2,
                    Some(FaultKind::WrongResult) => data[17] = !data[17],
                    Some(FaultKind::ShortWrite) => {
                        // A torn write: the tail of the block is replaced by filler.
                        let tail = &mut data[block - 512..];
                        let filler = if tail[0] == 0xA5 { 0x5A } else { 0xA5 };
                        tail.fill(filler);
                    }
                    Some(FaultKind::ShortRead) | None => {}
                }
                if let Some(limit) = self.enospc_after_bytes
                    && written_total + block as u64 > limit
                {
                    ctx.note("simulated ENOSPC (test hook)".to_owned());
                    return ctx.failed(format!("no space left on device after {written_total} bytes (simulated)"));
                }
                let t = Instant::now();
                let r = file.write_all_at(&data[..block], off);
                write_time += t.elapsed();
                if let Err(e) = r {
                    let reason = if e.raw_os_error() == Some(28) {
                        format!("no space left on device after {written_total} bytes")
                    } else {
                        format!("write failed at offset {off:#x}: {e}")
                    };
                    return ctx.failed(reason);
                }
                written_total += block as u64;
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    ctx.progress(
                        format!("writing {} pattern", pattern.name()),
                        Some((step + bi as f32 / nblocks as f32) / total_steps),
                        vec![("bytes_written".into(), written_total as f64)],
                    );
                }
            }
            let t = Instant::now();
            if let Err(e) = file.sync_all() {
                return ctx.failed(format!("fsync failed: {e}"));
            }
            fsync_time += t.elapsed();
            step += 1.0;
            if let Some(h) = hook.as_mut() {
                h(&path);
            }
            // ---- read-back phase
            let (reader, rnotes) = match ReadOnlyTarget::open(&path, params.direct_readback) {
                Ok(t) => t,
                Err(e) => return ctx.failed(format!("cannot reopen the test file for read-back: {e:?}")),
            };
            direct_used = reader.is_direct();
            notes_direct = rnotes;
            reader.drop_cache(0, size);
            let mut expected = vec![0u8; block];
            let mut pass_verified = 0u64;
            let mut last = Instant::now();
            for bi in 0..nblocks {
                if ctx.should_stop(cancel) {
                    natural_end = false;
                    break 'patterns;
                }
                let off = bi * block as u64;
                pattern.fill(params.seed, bi, &mut expected);
                let t = Instant::now();
                let got = reader.read_at(&mut rbuf.as_mut_slice()[..block], off);
                read_time += t.elapsed();
                let mut got = match got {
                    Ok(n) => n,
                    Err(e) => {
                        unreadable += block as u64;
                        ctx.report(
                            0,
                            format!("offset {off:#x}"),
                            "readable".into(),
                            "read error".into(),
                            format!("read-back failed ({} pattern): {e}", pattern.name()),
                        );
                        continue;
                    }
                };
                read_total += got as u64;
                if ctx.fault_kind() == Some(FaultKind::ShortRead) && ctx.fault().is_some() {
                    got = got.saturating_sub(512);
                }
                let data = &rbuf.as_slice()[..got.min(block)];
                if got < block {
                    ctx.report(
                        0,
                        format!("offset {:#x}", off + got as u64),
                        format!("{block} bytes"),
                        format!("{got} bytes"),
                        format!("read-back returned fewer bytes than were written ({} pattern)", pattern.name()),
                    );
                }
                let cmp = data.len().min(expected.len());
                pass_verified += cmp as u64;
                if data[..cmp] != expected[..cmp] {
                    for (u, (a, b)) in data[..cmp].chunks(4096).zip(expected[..cmp].chunks(4096)).enumerate() {
                        if a == b {
                            continue;
                        }
                        let first = a.iter().zip(b).position(|(x, y)| x != y).unwrap_or(0);
                        ctx.report(
                            0,
                            format!("offset {:#x}", off + (u * 4096 + first) as u64),
                            hex_prefix(&b[first..], 16),
                            hex_prefix(&a[first..], 16),
                            format!(
                                "read-back differs from the data written ({} pattern, {} bytes differ in this 4 KiB unit)",
                                pattern.name(),
                                a.iter().zip(b).filter(|(x, y)| x != y).count()
                            ),
                        );
                    }
                }
                if last.elapsed() > Duration::from_millis(200) {
                    last = Instant::now();
                    ctx.progress(
                        format!("reading back {} pattern", pattern.name()),
                        Some((step + bi as f32 / nblocks as f32) / total_steps),
                        vec![("bytes_read".into(), read_total as f64)],
                    );
                }
            }
            verified_bytes = verified_bytes.max(pass_verified);
            step += 1.0;
        }
        for n in notes_direct {
            ctx.result_note(n);
        }
        ctx.result_note(if direct_used {
            "read-back used O_DIRECT, so it came from the device, not the page cache"
        } else {
            "read-back was buffered; the page cache was dropped with posix_fadvise(DONTNEED) first, which is best-effort"
        });
        ctx.result_note(format!(
            "wrote {written_total} bytes in {} to a {size}-byte file inside a {cap}-byte budget; the file was removed; storage_write_throughput includes fsync, storage_write_cached_throughput is the page-cache copy rate only",
            crate::common::counted(params.patterns.len(), "pass", "passes")
        ));
        let scores = vec![
            // The device rate: bytes written over the time to hand them to the kernel AND flush them
            // (fsync). Writes alone only measure copies into the page cache.
            Score {
                name: "storage_write_throughput".into(),
                value: written_total as f64 / 1_000_000.0 / (write_time + fsync_time).as_secs_f64().max(1e-9),
                unit: "MB/s".into(),
                higher_is_better: true,
            },
            Score {
                name: "storage_write_cached_throughput".into(),
                value: written_total as f64 / 1_000_000.0 / write_time.as_secs_f64().max(1e-9),
                unit: "MB/s".into(),
                higher_is_better: true,
            },
            Score {
                name: "storage_fsync_time".into(),
                value: fsync_time.as_secs_f64() * 1000.0,
                unit: "ms".into(),
                higher_is_better: false,
            },
            Score {
                name: "storage_readback_throughput".into(),
                value: read_total as f64 / 1_000_000.0 / read_time.as_secs_f64().max(1e-9),
                unit: "MB/s".into(),
                higher_is_better: true,
            },
        ];
        let coverage = Coverage {
            requested_bytes: requested,
            covered_bytes: verified_bytes.min(size),
            inaccessible_bytes: Reading::new(unreadable),
            note: format!(
                "{verified_bytes} of the {size}-byte temporary file were read back and compared ({} bytes failed to read back); {} requested bytes exceeded the budget cap; other data on the disk was neither touched nor tested",
                unreadable,
                requested.saturating_sub(size)
            ),
        };
        let res = ctx.finish(cancel, natural_end, Some(coverage), scores);
        drop(guard);
        res
    }
}
