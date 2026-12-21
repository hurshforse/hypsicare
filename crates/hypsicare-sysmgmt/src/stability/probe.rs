//! Controlled OS responsiveness probe ([`TestKind::OsResponsiveness`]).
//!
//! Three tiny, bounded measurements, run one after another on a single thread:
//!
//! 1. **Scheduler wake-up latency**: sleep for a short interval many times and record how much later than
//!    requested the thread actually woke up (timer overshoot).
//! 2. **fsync latency**: write a small block into a private directory on persistent storage, `fsync` it
//!    and read it back to verify it. The phase refuses to run on `tmpfs`/`ramfs` (where `fsync` does
//!    nothing, so the "latency" would be a plausible number for storage that was never touched) and
//!    says so in the notes. The filesystem type is always recorded in the notes.
//! 3. **Process spawn latency**: spawn and reap a trivial program (`true`).
//!
//! Each phase reports p50 / p99 / max as scores. The probe applies no pass/fail threshold: latency is
//! only meaningful relative to this machine's own baseline, so the verdict is `CompletedNoErrors` when
//! the measurements ran, never "responsive".

use hypsicare_core::{
    CancelToken, DiagnosticTest, FaultInjection, FaultInjector, FaultKind, Score, TestKind, TestMismatch, TestProgress,
    TestResult, TestRunId, TestSink, TestSpec, Timestamp, Verdict,
};
use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Hard ceiling on the data written by the fsync phase.
const MAX_FSYNC_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// Spawn candidates (absolute paths, no `PATH` lookup, no shell).
const TRUE_CANDIDATES: [&str; 3] = ["/usr/bin/true", "/bin/true", "/run/current-system/sw/bin/true"];

/// Parameters of the probe. Every field is bounded by [`ResponsivenessConfig::clamped`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponsivenessConfig {
    /// Number of timer wake-ups to measure.
    pub wake_samples: usize,
    /// Requested sleep per wake-up sample.
    pub wake_interval: Duration,
    /// Number of write+fsync samples.
    pub fsync_samples: usize,
    /// Bytes written before each fsync.
    pub fsync_block: usize,
    /// Number of process spawns.
    pub spawn_samples: usize,
    /// Wall-clock budget for the whole probe; phases stop early when it is exhausted.
    pub max_duration: Duration,
    /// Directory in which a private temp directory is created for the fsync phase. `None` = a `probe`
    /// directory under the Hypsicare state directory (persistent storage), then `/var/tmp`; the system
    /// temp directory is never a default because it is `tmpfs` on many distributions.
    pub scratch_dir: Option<PathBuf>,
    /// Measure even when the scratch directory is on a RAM-backed filesystem (`tmpfs`, `ramfs`). The
    /// scores are then labelled as not being storage latency. Off by default; meant for tests.
    pub allow_ram_filesystem: bool,
}

impl Default for ResponsivenessConfig {
    fn default() -> Self {
        Self {
            wake_samples: 200,
            wake_interval: Duration::from_millis(2),
            fsync_samples: 30,
            fsync_block: 4096,
            spawn_samples: 20,
            max_duration: Duration::from_secs(5),
            scratch_dir: None,
            allow_ram_filesystem: false,
        }
    }
}

impl ResponsivenessConfig {
    /// Returns a copy with every field forced into its safe range (at most 2000 wake samples, 1 ms to
    /// 100 ms interval, at most 8 MiB of fsync data, at most 200 spawns, at most 30 s).
    #[must_use]
    pub fn clamped(&self) -> Self {
        let block = self.fsync_block.clamp(1, 1024 * 1024);
        Self {
            wake_samples: self.wake_samples.min(2000),
            wake_interval: self.wake_interval.clamp(Duration::from_millis(1), Duration::from_millis(100)),
            fsync_samples: self.fsync_samples.min(MAX_FSYNC_TOTAL_BYTES / block).min(1000),
            fsync_block: block,
            spawn_samples: self.spawn_samples.min(200),
            max_duration: self.max_duration.min(Duration::from_secs(30)),
            scratch_dir: self.scratch_dir.clone(),
            allow_ram_filesystem: self.allow_ram_filesystem,
        }
    }
}

/// Distribution summary of one latency series, in microseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencyStats {
    /// Number of samples.
    pub n: usize,
    /// Median (nearest rank).
    pub p50_us: f64,
    /// 99th percentile (nearest rank).
    pub p99_us: f64,
    /// Largest sample.
    pub max_us: f64,
}

impl LatencyStats {
    /// Summarises `samples` (microseconds). `None` for an empty series; NaN samples are ignored.
    #[must_use]
    pub fn from_samples(samples: &[f64]) -> Option<Self> {
        let mut v: Vec<f64> = samples.iter().copied().filter(|x| x.is_finite()).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f64::total_cmp);
        Some(Self {
            n: v.len(),
            p50_us: percentile_sorted(&v, 50.0)?,
            p99_us: percentile_sorted(&v, 99.0)?,
            max_us: *v.last()?,
        })
    }
}

/// Nearest-rank percentile of an ascending-sorted slice. `None` if the slice is empty or `p` is not in
/// `0..=100`.
#[must_use]
pub fn percentile_sorted(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() || !(0.0..=100.0).contains(&p) {
        return None;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len()) - 1).copied()
}

/// The responsiveness probe.
#[derive(Debug)]
pub struct ResponsivenessProbe {
    spec: TestSpec,
    config: ResponsivenessConfig,
    harness_flag: bool,
    /// `Some(value)` replaces the process environment for the fault-injection gate (tests).
    gate_env: Option<Option<String>>,
    /// Replaces `/proc/self/mountinfo` for the filesystem check (tests).
    mountinfo_override: Option<String>,
}

impl ResponsivenessProbe {
    /// A probe with the given (clamped) configuration.
    #[must_use]
    pub fn new(config: ResponsivenessConfig) -> Self {
        let config = config.clamped();
        let mut spec = TestSpec::new(TestKind::OsResponsiveness, "OS responsiveness");
        spec.duration_limit = Some(config.max_duration);
        spec.budget.workers = Some(1);
        spec.budget.memory_bytes = Some(1024 * 1024);
        spec.budget.disk_bytes = Some((config.fsync_samples * config.fsync_block) as u64);
        spec.budget.intensity = 0.05;
        Self { spec, config, harness_flag: false, gate_env: None, mountinfo_override: None }
    }

    /// Sets the engine parameters of the spec (the place where an optional `inject_fault` request lives).
    /// A request is refused unless the fault-injection gate is open (see [`ResponsivenessProbe::harness`]).
    #[must_use]
    pub fn with_params(mut self, params: serde_json::Value) -> Self {
        self.spec.params = params;
        self
    }

    /// Declares that the probe runs under the test harness, which opens the fault-injection gate (the
    /// other way to open it is `HYPSICARE_ALLOW_FAULT_INJECTION=1`).
    #[must_use]
    pub fn harness(mut self, yes: bool) -> Self {
        self.harness_flag = yes;
        self
    }

    #[cfg(test)]
    fn with_mountinfo(mut self, text: String) -> Self {
        self.mountinfo_override = Some(text);
        self
    }

    #[cfg(test)]
    fn with_gate_env(mut self, value: Option<&str>) -> Self {
        self.gate_env = Some(value.map(str::to_string));
        self
    }

    fn injection(&self) -> Result<Option<FaultInjection>, hypsicare_core::testing::FaultInjectionError> {
        match &self.gate_env {
            Some(env) => FaultInjection::from_params_with_env(&self.spec.params, env.as_deref(), self.harness_flag),
            None => FaultInjection::from_params(&self.spec.params, self.harness_flag),
        }
    }
}

impl Default for ResponsivenessProbe {
    fn default() -> Self {
        Self::new(ResponsivenessConfig::default())
    }
}

struct Phases {
    wake: Vec<f64>,
    fsync: Vec<f64>,
    spawn: Vec<f64>,
    notes: Vec<String>,
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

fn progress(sink: &dyn TestSink, run: &TestRunId, fraction: f32, phase: &str) {
    sink.progress(TestProgress {
        run: run.clone(),
        ts: Timestamp::now(),
        fraction: Some(fraction),
        phase: phase.to_string(),
        errors: 0,
        metrics: Vec::new(),
    });
}

fn out_of_time(cancel: &CancelToken, deadline: Instant) -> bool {
    cancel.is_cancelled() || Instant::now() >= deadline
}

fn wake_phase(cfg: &ResponsivenessConfig, cancel: &CancelToken, deadline: Instant) -> Vec<f64> {
    let mut v = Vec::with_capacity(cfg.wake_samples);
    for _ in 0..cfg.wake_samples {
        if out_of_time(cancel, deadline) {
            break;
        }
        let t0 = Instant::now();
        std::thread::sleep(cfg.wake_interval);
        v.push(us(t0.elapsed().saturating_sub(cfg.wake_interval)));
    }
    v
}

/// Filesystem types where `fsync` is a no-op because nothing is stored on a device.
const RAM_FILESYSTEMS: [&str; 4] = ["tmpfs", "ramfs", "devtmpfs", "rootfs"];

/// What backs a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsBacking {
    /// Filesystem type of the mount holding the directory (`ext4`, `tmpfs`, `overlay`, ...).
    pub fs_type: String,
    /// `true` when the data lives in RAM (`tmpfs`, `ramfs`, or an overlay whose upper layer does).
    pub ram_backed: bool,
    /// `true` when an overlay's upper directory could not be resolved, so the real backing is unknown.
    pub unresolved_overlay: bool,
}

fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = |d: &u8| (b'0'..=b'7').contains(d);
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1..i + 4].iter().all(octal) {
            let v = (u32::from(b[i + 1] - b'0') << 6) | (u32::from(b[i + 2] - b'0') << 3) | u32::from(b[i + 3] - b'0');
            out.push(u8::try_from(v & 0xff).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Finds the filesystem backing `dir` in `/proc/self/mountinfo` text: the mount with the longest mount
/// point that is a path prefix of `dir`. For an `overlay` mount the `upperdir=` option is resolved one more
/// level. `None` if `mountinfo` has no usable line. `dir` must be absolute and canonical.
#[must_use]
pub fn fs_backing(dir: &Path, mountinfo: &str) -> Option<FsBacking> {
    fn lookup(dir: &Path, mountinfo: &str) -> Option<(String, String)> {
        let mut best: Option<(usize, String, String)> = None;
        for line in mountinfo.lines() {
            let Some((head, tail)) = line.split_once(" - ") else { continue };
            let Some(raw_mp) = head.split(' ').nth(4) else { continue };
            let mount_point = unescape_mount(raw_mp);
            let mut t = tail.split(' ');
            let Some(fs_type) = t.next().map(str::to_string) else { continue };
            let _source = t.next();
            let super_opts = t.next().unwrap_or("").to_string();
            if dir.starts_with(&mount_point) {
                let len = mount_point.len();
                if best.as_ref().is_none_or(|(l, ..)| len >= *l) {
                    best = Some((len, fs_type, super_opts));
                }
            }
        }
        best.map(|(_, t, o)| (t, o))
    }
    let (fs_type, opts) = lookup(dir, mountinfo)?;
    if fs_type == "overlay" {
        let upper = opts.split(',').find_map(|o| o.strip_prefix("upperdir=")).map(unescape_mount);
        return Some(match upper.and_then(|u| lookup(Path::new(&u), mountinfo)) {
            Some((up_type, _)) if up_type != "overlay" => FsBacking {
                ram_backed: RAM_FILESYSTEMS.contains(&up_type.as_str()),
                fs_type: format!("overlay on {up_type}"),
                unresolved_overlay: false,
            },
            _ => FsBacking { fs_type, ram_backed: false, unresolved_overlay: true },
        });
    }
    Some(FsBacking { ram_backed: RAM_FILESYSTEMS.contains(&fs_type.as_str()), fs_type, unresolved_overlay: false })
}

/// Where the fsync phase writes by default: a `probe` directory under the Hypsicare state directory, else `/var/tmp`.
fn default_scratch_base() -> PathBuf {
    scratch_base_in(hypsicare_core::Paths::from_env().ok().as_ref())
}

/// [`default_scratch_base`] with the resolved paths passed in (`None` = they could not be resolved).
fn scratch_base_in(paths: Option<&hypsicare_core::Paths>) -> PathBuf {
    if let Some(paths) = paths {
        let p = paths.state_dir().join("probe");
        if std::fs::create_dir_all(&p).is_ok() {
            return p;
        }
    }
    PathBuf::from("/var/tmp")
}

/// Outcome of the verification read-back of one block.
fn verify_block(
    file: &std::fs::File,
    offset: u64,
    expected: &[u8],
    fault: Option<FaultKind>,
) -> Result<(), (String, String)> {
    let mut got = vec![0_u8; expected.len()];
    let n = file.read_at(&mut got, offset).map_err(|e| ("read error".to_string(), e.to_string()))?;
    got.truncate(n);
    match fault {
        Some(FaultKind::BitFlip) if !got.is_empty() => got[0] ^= 1,
        Some(FaultKind::ShortRead) => got.truncate(got.len() / 2),
        Some(FaultKind::WrongResult) if !got.is_empty() => {
            let last = got.len() - 1;
            got[last] = got[last].wrapping_add(1);
        }
        _ => {}
    }
    if got == expected {
        return Ok(());
    }
    let first_diff = got.iter().zip(expected).position(|(a, b)| a != b);
    Err((
        format!("{} bytes", expected.len()),
        match first_diff {
            Some(i) => format!("{} bytes, first difference at byte {i}", got.len()),
            None => format!("{} bytes (short read)", got.len()),
        },
    ))
}

struct FsyncOutcome {
    samples: Vec<f64>,
    /// Every read-back mismatch (at most one per fsync sample, so bounded by the sample cap).
    mismatches: Vec<TestMismatch>,
}

/// What every phase shares.
struct PhaseEnv<'a> {
    cancel: &'a CancelToken,
    deadline: Instant,
    sink: &'a dyn TestSink,
    /// Replacement for `/proc/self/mountinfo` (tests); `None` reads the real file.
    mountinfo: Option<&'a str>,
}

fn fsync_phase(
    cfg: &ResponsivenessConfig,
    env: &PhaseEnv<'_>,
    notes: &mut Vec<String>,
    injector: &mut Option<FaultInjector>,
) -> FsyncOutcome {
    let (cancel, deadline, sink) = (env.cancel, env.deadline, env.sink);
    let mut out = FsyncOutcome { samples: Vec::with_capacity(cfg.fsync_samples), mismatches: Vec::new() };
    if cfg.fsync_samples == 0 {
        return out;
    }
    let base = cfg.scratch_dir.clone().unwrap_or_else(default_scratch_base);
    // Resolve and classify the backing filesystem before writing anything.
    match std::fs::canonicalize(&base) {
        Ok(real) => match env
            .mountinfo
            .map(str::to_string)
            .or_else(|| std::fs::read_to_string("/proc/self/mountinfo").ok())
            .and_then(|m| fs_backing(&real, &m))
        {
            Some(b) if b.ram_backed && !cfg.allow_ram_filesystem => {
                notes.push(format!(
                    "fsync phase skipped: {} is on {} (RAM), where fsync does nothing, so no storage latency can \
                     be measured there. Set a scratch directory on a disk-backed filesystem.",
                    real.display(),
                    b.fs_type
                ));
                return out;
            }
            Some(b) => {
                notes.push(format!("fsync measured on filesystem type {} ({})", b.fs_type, real.display()));
                if b.ram_backed {
                    notes.push(
                        "the scratch directory is RAM-backed: the fsync figures are NOT storage latency (explicitly allowed)"
                            .into(),
                    );
                }
                if b.unresolved_overlay {
                    notes.push("overlay filesystem: the layer that holds the data could not be resolved".into());
                }
            }
            None => notes.push(format!(
                "fsync measured in {} but its filesystem type could not be determined (/proc/self/mountinfo unreadable); the figures may not be storage latency",
                real.display()
            )),
        },
        Err(e) => {
            notes.push(format!("fsync phase skipped: scratch directory {} is not usable: {e}", base.display()));
            return out;
        }
    }
    let dir = match tempfile::Builder::new().prefix("hypsicare-probe-").tempdir_in(&base) {
        Ok(d) => d,
        Err(e) => {
            notes.push(format!("fsync phase skipped: cannot create temp directory: {e}"));
            return out;
        }
    };
    let path = dir.path().join("probe.bin");
    let file = match OpenOptions::new().create_new(true).read(true).write(true).open(&path) {
        Ok(f) => f,
        Err(e) => {
            notes.push(format!("fsync phase skipped: cannot create probe file: {e}"));
            return out;
        }
    };
    // Non-constant content so a compressing filesystem cannot make the write free.
    let block: Vec<u8> = (0..cfg.fsync_block).map(|i| (i.wrapping_mul(131).wrapping_add(7) % 251) as u8).collect();
    let mut offset = 0_u64;
    for _ in 0..cfg.fsync_samples {
        if out_of_time(cancel, deadline) {
            break;
        }
        // The optional injected fault strikes exactly once, after `after_ops` clean operations.
        let inject = injector.as_mut().and_then(FaultInjector::on_op);
        let to_write: &[u8] = if inject == Some(FaultKind::ShortWrite) { &block[..block.len() / 2] } else { &block };
        let t0 = Instant::now();
        let r = file.write_all_at(to_write, offset).and_then(|()| file.sync_all());
        let dt = t0.elapsed();
        match r {
            Ok(()) => out.samples.push(us(dt)),
            Err(e) => {
                notes.push(format!("fsync phase stopped: {e}"));
                break;
            }
        }
        // Read the block back: a real mismatch here is data corruption, an injected one proves detection works.
        if let Err((expected, actual)) = verify_block(&file, offset, &block, inject) {
            let m = TestMismatch {
                ts: Timestamp::now(),
                worker: 0,
                location: format!("probe file offset {offset}"),
                expected,
                actual,
                detail: if inject.is_some() {
                    "injected fault".to_string()
                } else {
                    "fsync read-back verification".to_string()
                },
            };
            sink.mismatch(m.clone());
            out.mismatches.push(m);
        }
        offset += block.len() as u64;
    }
    // `dir` is removed on drop, also on early return/cancellation.
    out
}

fn spawn_phase(
    cfg: &ResponsivenessConfig,
    cancel: &CancelToken,
    deadline: Instant,
    notes: &mut Vec<String>,
) -> Vec<f64> {
    let mut v = Vec::with_capacity(cfg.spawn_samples);
    if cfg.spawn_samples == 0 {
        return v;
    }
    let Some(prog) = TRUE_CANDIDATES.iter().find(|p| std::path::Path::new(p).is_file()) else {
        notes.push("spawn phase skipped: no `true` binary found in the standard locations".into());
        return v;
    };
    for _ in 0..cfg.spawn_samples {
        if out_of_time(cancel, deadline) {
            break;
        }
        let t0 = Instant::now();
        let r = Command::new(prog)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .and_then(|mut c| c.wait());
        let dt = t0.elapsed();
        match r {
            Ok(_) => v.push(us(dt)),
            Err(e) => {
                notes.push(format!("spawn phase stopped: {e}"));
                break;
            }
        }
    }
    v
}

fn push_scores(scores: &mut Vec<Score>, prefix: &str, series: &[f64]) -> Option<LatencyStats> {
    let st = LatencyStats::from_samples(series)?;
    for (suffix, value) in [("p50", st.p50_us), ("p99", st.p99_us), ("max", st.max_us)] {
        scores.push(Score {
            name: format!("{prefix}_{suffix}"),
            value,
            unit: "\u{b5}s".to_string(),
            higher_is_better: false,
        });
    }
    Some(st)
}

impl DiagnosticTest for ResponsivenessProbe {
    fn spec(&self) -> &TestSpec {
        &self.spec
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let run = TestRunId::generate();
        let started = Timestamp::now();
        let fault = match self.injection() {
            Ok(f) => f,
            Err(e) => {
                // A refused or malformed fault request means the caller's intent was not carried out: no
                // measurement is made and the result says why.
                let reason = e.to_string();
                sink.note(reason.clone());
                let mut r = TestResult::with_verdict(
                    run,
                    self.spec.clone(),
                    started,
                    Timestamp::now(),
                    Verdict::Failed { reason },
                );
                r.notes.push("no measurement was made".into());
                return r;
            }
        };
        let t_start = Instant::now();
        let deadline = t_start.checked_add(self.config.max_duration).unwrap_or(t_start);
        let cfg = &self.config;
        let mut ph = Phases { wake: Vec::new(), fsync: Vec::new(), spawn: Vec::new(), notes: Vec::new() };

        progress(sink, &run, 0.0, "scheduler wake-up latency");
        ph.wake = wake_phase(cfg, cancel, deadline);
        progress(sink, &run, 1.0 / 3.0, "fsync latency");
        let mut injector = fault.map(FaultInjection::injector);
        let env = PhaseEnv { cancel, deadline, sink, mountinfo: self.mountinfo_override.as_deref() };
        let fs = fsync_phase(cfg, &env, &mut ph.notes, &mut injector);
        ph.fsync = fs.samples;
        let found = fs.mismatches;
        let mismatches = found.len() as u64;
        progress(sink, &run, 2.0 / 3.0, "process spawn latency");
        ph.spawn = spawn_phase(cfg, cancel, deadline, &mut ph.notes);
        progress(sink, &run, 1.0, "done");

        let mut scores = Vec::new();
        let mut notes = std::mem::take(&mut ph.notes);
        for (label, prefix, series, want) in [
            ("scheduler wake-up", "wakeup_overshoot", &ph.wake, cfg.wake_samples),
            ("fsync", "fsync", &ph.fsync, cfg.fsync_samples),
            ("process spawn", "spawn", &ph.spawn, cfg.spawn_samples),
        ] {
            match push_scores(&mut scores, prefix, series) {
                Some(st) => notes.push(format!("{label}: {} of {want} samples", st.n)),
                None if want > 0 => notes.push(format!("{label}: no samples collected")),
                None => {}
            }
        }
        let verdict = if cancel.is_cancelled() {
            Verdict::Interrupted { reason: "cancelled".to_string() }
        } else if mismatches > 0 {
            Verdict::VerifiedErrors { count: mismatches }
        } else if scores.is_empty() {
            Verdict::Failed { reason: "no latency sample could be collected".to_string() }
        } else {
            Verdict::CompletedNoErrors
        };
        if matches!(verdict, Verdict::CompletedNoErrors) && Instant::now() >= deadline {
            notes.push("time budget exhausted: some phases have fewer samples than requested".into());
        }
        notes.push(
            "Latencies are relative to this machine's own baseline; no pass/fail threshold is applied.".to_string(),
        );
        for n in &notes {
            sink.note(n.clone());
        }
        let mut result = TestResult::with_verdict(run, self.spec.clone(), started, Timestamp::now(), verdict);
        if mismatches > 0 {
            result.time_to_first_error = Some(t_start.elapsed());
        }
        result.scores = scores;
        result.notes = notes;
        // The mismatches are in the result as well as in the sink, as with every other engine.
        result.mismatches = found;
        if fault.is_some() {
            FaultInjection::mark_result(&mut result);
            sink.note(hypsicare_core::testing::FAULT_INJECTION_NOTE.to_string());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::CollectingSink;

    fn small(dir: &std::path::Path) -> ResponsivenessConfig {
        ResponsivenessConfig {
            wake_samples: 20,
            wake_interval: Duration::from_millis(1),
            fsync_samples: 4,
            fsync_block: 4096,
            spawn_samples: 3,
            max_duration: Duration::from_secs(2),
            scratch_dir: Some(dir.to_path_buf()),
            // Test fixtures live in a temp dir, which is tmpfs on many machines.
            allow_ram_filesystem: true,
        }
    }

    #[test]
    fn percentiles() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert_eq!(percentile_sorted(&v, 50.0), Some(5.0));
        assert_eq!(percentile_sorted(&v, 99.0), Some(10.0));
        assert_eq!(percentile_sorted(&v, 0.0), Some(1.0));
        assert_eq!(percentile_sorted(&[], 50.0), None);
        assert_eq!(percentile_sorted(&v, 101.0), None);
        let s = LatencyStats::from_samples(&[f64::NAN, 3.0, 1.0, 2.0]).unwrap();
        assert_eq!((s.n, s.p50_us, s.max_us), (3, 2.0, 3.0));
        assert!(LatencyStats::from_samples(&[]).is_none());
        assert!(LatencyStats::from_samples(&[f64::NAN]).is_none());
    }

    #[test]
    fn clamping_bounds_everything() {
        let c = ResponsivenessConfig {
            wake_samples: usize::MAX,
            wake_interval: Duration::ZERO,
            fsync_samples: usize::MAX,
            fsync_block: usize::MAX,
            spawn_samples: usize::MAX,
            max_duration: Duration::from_secs(3600),
            scratch_dir: None,
            allow_ram_filesystem: false,
        }
        .clamped();
        assert_eq!(c.wake_samples, 2000);
        assert_eq!(c.wake_interval, Duration::from_millis(1));
        assert!(c.fsync_samples * c.fsync_block <= MAX_FSYNC_TOTAL_BYTES);
        assert_eq!(c.spawn_samples, 200);
        assert_eq!(c.max_duration, Duration::from_secs(30));
    }

    #[test]
    fn runs_and_reports_scores() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ResponsivenessProbe::new(small(tmp.path()));
        assert_eq!(p.spec().kind, TestKind::OsResponsiveness);
        let sink = CollectingSink::new();
        let r = p.run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "{:?}", r.notes);
        for name in ["wakeup_overshoot_p50", "wakeup_overshoot_p99", "wakeup_overshoot_max", "fsync_p50", "fsync_max"] {
            let s = r.scores.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{name}"));
            assert!(s.value.is_finite() && s.value >= 0.0 && !s.higher_is_better);
        }
        let by = |n: &str| r.scores.iter().find(|s| s.name == n).map(|s| s.value);
        assert!(by("fsync_p50") <= by("fsync_p99") && by("fsync_p99") <= by("fsync_max"));
        assert!(!sink.progress_events().is_empty());
        // The private temp directory is gone.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancelled_before_start_is_interrupted_without_scores() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ResponsivenessProbe::new(small(tmp.path()));
        let c = CancelToken::new();
        c.cancel();
        let r = p.run(&c, &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Interrupted { .. }));
        assert!(r.scores.is_empty());
    }

    #[test]
    fn missing_scratch_dir_reports_note_not_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = small(tmp.path());
        cfg.scratch_dir = Some(tmp.path().join("does-not-exist"));
        let r = ResponsivenessProbe::new(cfg).run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.scores.iter().all(|s| !s.name.starts_with("fsync")));
        assert!(r.notes.iter().any(|n| n.contains("fsync phase skipped")));
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
    }

    #[test]
    fn nothing_requested_is_failed_not_passed() {
        let mut cfg =
            ResponsivenessConfig { wake_samples: 0, fsync_samples: 0, spawn_samples: 0, ..Default::default() };
        cfg.max_duration = Duration::from_secs(1);
        let r = ResponsivenessProbe::new(cfg).run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(matches!(r.verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn deadline_bounds_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = small(tmp.path());
        cfg.wake_samples = 2000;
        cfg.wake_interval = Duration::from_millis(100);
        cfg.max_duration = Duration::from_millis(300);
        let t = Instant::now();
        let r = ResponsivenessProbe::new(cfg).run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(r.notes.iter().any(|n| n.contains("time budget exhausted")));
    }

    const MOUNTINFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
23 22 0:21 / /tmp rw,nosuid,nodev shared:5 - tmpfs tmpfs rw,size=16G\n\
24 22 0:22 / /dev/shm rw shared:6 - tmpfs tmpfs rw\n\
25 22 259:3 / /home rw,relatime shared:7 - btrfs /dev/nvme0n1p3 rw,subvol=/home\n\
26 22 0:30 / /mnt/my\\040disk rw - xfs /dev/sdb1 rw\n\
27 22 0:40 / /var/lib/containers/merged rw - overlay overlay rw,lowerdir=/l,upperdir=/var/lib/containers/up,workdir=/w\n\
28 22 0:41 / /run/ovl rw - overlay overlay rw,lowerdir=/l,upperdir=/tmp/up,workdir=/tmp/w\n\
29 22 0:42 / /weird rw - overlay overlay rw,lowerdir=/l,upperdir=/weird/up,workdir=/w\n\
garbage line without separator\n";

    #[test]
    fn filesystem_backing_is_resolved_from_mountinfo() {
        let b = |p: &str| fs_backing(Path::new(p), MOUNTINFO).expect(p);
        assert_eq!((b("/home/robin/x").fs_type.as_str(), b("/home/robin/x").ram_backed), ("btrfs", false));
        assert_eq!((b("/var/tmp").fs_type.as_str(), b("/var/tmp").ram_backed), ("ext4", false));
        assert!(b("/tmp/hypsicare-probe-1").ram_backed && b("/tmp/x").fs_type == "tmpfs");
        assert!(b("/dev/shm/a").ram_backed);
        assert_eq!(b("/mnt/my disk/a").fs_type, "xfs", "octal escapes in mount points are decoded");
        // Overlay: the upper layer decides.
        let disk = b("/var/lib/containers/merged/x");
        assert_eq!((disk.fs_type.as_str(), disk.ram_backed), ("overlay on ext4", false));
        let ram = b("/run/ovl/x");
        assert_eq!((ram.fs_type.as_str(), ram.ram_backed), ("overlay on tmpfs", true));
        let unk = b("/weird/x");
        assert!(unk.unresolved_overlay && !unk.ram_backed);
        assert!(fs_backing(Path::new("/x"), "").is_none());
    }

    #[test]
    fn fsync_never_reports_ram_filesystem_as_storage() {
        let tmp = tempfile::tempdir().unwrap();
        let canon = std::fs::canonicalize(tmp.path()).unwrap();
        let disk = "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n".to_string();
        let ram = format!("{disk}2 1 0:2 / {} rw - tmpfs tmpfs rw\n", canon.display());
        let mut cfg = small(tmp.path());
        cfg.allow_ram_filesystem = false;

        // RAM-backed scratch directory, no opt-in: no fsync scores, a note that says why.
        let r = ResponsivenessProbe::new(cfg.clone())
            .with_mountinfo(ram.clone())
            .run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.scores.iter().all(|s| !s.name.starts_with("fsync")), "fsync scores reported for a RAM filesystem");
        assert!(r.notes.iter().any(|n| n.contains("fsync phase skipped") && n.contains("tmpfs")), "{:?}", r.notes);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors, "the other phases still ran");

        // Disk-backed: measured, and the filesystem type is recorded.
        let r = ResponsivenessProbe::new(cfg.clone())
            .with_mountinfo(disk)
            .run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.scores.iter().any(|s| s.name == "fsync_p50"));
        assert!(r.notes.iter().any(|n| n.contains("filesystem type ext4")), "{:?}", r.notes);

        // Explicit opt-in on RAM: measured, labelled as not storage latency.
        cfg.allow_ram_filesystem = true;
        let r = ResponsivenessProbe::new(cfg).with_mountinfo(ram).run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.scores.iter().any(|s| s.name == "fsync_p50"));
        assert!(r.notes.iter().any(|n| n.contains("NOT storage latency")), "{:?}", r.notes);

        // Unreadable mountinfo: measured, but the note says the type is unknown.
        let r = ResponsivenessProbe::new(small(tmp.path()))
            .with_mountinfo("garbage\n".into())
            .run(&CancelToken::new(), &hypsicare_core::NullSink);
        assert!(r.notes.iter().any(|n| n.contains("could not be determined")), "{:?}", r.notes);
    }

    #[test]
    fn default_scratch_is_persistent_state_never_the_system_temp_dir() {
        let home = tempfile::tempdir().unwrap();
        let paths = hypsicare_core::Paths::under(home.path());
        let base = scratch_base_in(Some(&paths));
        assert_eq!(base, paths.state_dir().join("probe"));
        assert!(base.is_dir());
        // Paths unresolvable: /var/tmp (persistent by convention), not $TMPDIR.
        assert_eq!(scratch_base_in(None), PathBuf::from("/var/tmp"));
    }

    fn injected(kind: &str) -> serde_json::Value {
        serde_json::json!({"inject_fault": {"after_ops": 1, "kind": kind}})
    }

    #[test]
    fn fault_injection_is_refused_when_the_gate_is_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = ResponsivenessProbe::new(small(tmp.path())).with_params(injected("BitFlip")).with_gate_env(None);
        let sink = CollectingSink::new();
        let r = p.run(&CancelToken::new(), &sink);
        assert!(
            matches!(r.verdict, Verdict::Failed { ref reason } if reason.contains("not allowed")),
            "{:?}",
            r.verdict
        );
        assert!(r.scores.is_empty(), "a refused request must not measure anything");
        // An env value other than exactly "1" does not open the gate either.
        let mut p =
            ResponsivenessProbe::new(small(tmp.path())).with_params(injected("BitFlip")).with_gate_env(Some("yes"));
        assert!(matches!(p.run(&CancelToken::new(), &hypsicare_core::NullSink).verdict, Verdict::Failed { .. }));
        // Malformed parameters are rejected too.
        let mut p = ResponsivenessProbe::new(small(tmp.path())).with_params(injected("Nope")).harness(true);
        assert!(matches!(p.run(&CancelToken::new(), &hypsicare_core::NullSink).verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn injected_faults_are_detected_and_marked() {
        for kind in ["BitFlip", "WrongResult", "ShortRead", "ShortWrite"] {
            let tmp = tempfile::tempdir().unwrap();
            let mut p =
                ResponsivenessProbe::new(small(tmp.path())).with_params(injected(kind)).with_gate_env(Some("1"));
            let sink = CollectingSink::new();
            let r = p.run(&CancelToken::new(), &sink);
            assert_eq!(r.verdict, Verdict::VerifiedErrors { count: 1 }, "{kind}: {:?}", r.notes);
            assert!(r.notes.iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE), "{kind}");
            assert!(sink.notes().iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE));
            assert_eq!(sink.mismatches().len(), 1, "{kind}");
            assert!(sink.mismatches()[0].detail.contains("injected"));
            assert!(r.time_to_first_error.is_some());
            // Regression: the mismatch is in the returned result too, with its location.
            assert_eq!(r.mismatches.len(), 1, "{kind}");
            assert_eq!(r.mismatches, sink.mismatches(), "{kind}");
            assert!(r.mismatches[0].location.starts_with("probe file offset"), "{kind}");
            // The other phases still produced their scores.
            assert!(r.scores.iter().any(|s| s.name.starts_with("wakeup")));
        }
    }

    #[test]
    fn clean_run_verifies_every_block_without_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let sink = CollectingSink::new();
        let r = ResponsivenessProbe::new(small(tmp.path())).run(&CancelToken::new(), &sink);
        assert_eq!(r.verdict, Verdict::CompletedNoErrors);
        assert!(sink.mismatches().is_empty() && r.mismatches.is_empty());
        assert!(!r.notes.iter().any(|n| n == hypsicare_core::testing::FAULT_INJECTION_NOTE));
    }
}
