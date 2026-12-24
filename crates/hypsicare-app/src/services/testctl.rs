//! Test runner handle: [`TestControl`] (real: `hypsicare-engines`; demo: synthetic) and [`TestsClient`],
//! the UI-owned list of running tests for the top-bar chip with per-test stop and *Stop all*.

use super::demo::Clock;
use super::jobs::{Async, Jobs};
use hypsicare_core::{
    DiagnosticTest, GPU_LIMIT_NOT_ENFORCED, Missing, Reading, TestKind, TestMismatch, TestProgress, TestResult,
    TestRunId, TestSink, TestSpec, Timestamp, Unavailable, Verdict,
};
use hypsicare_engines::{HostFacts, MetricProbe, RecordSink, RunnerConfig, RunnerEvent, RunnerEvents, TestRunner};
use hypsicare_gpu::bench::TempWatch;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

/// Starts, stops and observes tests. Methods may block briefly; the UI calls them through
/// [`TestsClient`], which uses jobs for starts.
pub trait TestControl: Send + Sync {
    /// Starts a test.
    ///
    /// # Errors
    /// The test could not be started (over budget, unsupported, shut down).
    fn start(&self, spec: TestSpec) -> Result<TestRunId, Missing>;
    /// Starts an already built test (an engine that needs live handles, such as the GPU benchmark on the
    /// window's graphics device). The run joins the same list, events and record stream as a spec start.
    ///
    /// # Errors
    /// The runner cannot start prebuilt tests (the default), is over budget or is shut down.
    fn start_test(&self, _test: Box<dyn DiagnosticTest>) -> Result<TestRunId, Missing> {
        Err(Missing::unsupported("this test runner cannot start a prebuilt test"))
    }
    /// Stops one run.
    fn stop(&self, run: &TestRunId);
    /// Stops every run.
    fn stop_all(&self);
    /// Takes the events produced since the last call.
    fn drain(&self) -> Vec<RunnerEvent>;
    /// Stops everything and refuses new tests.
    fn shutdown(&self);
    /// Whether this control already hands the `TestStarted` and `TestFinished` records of every run to the
    /// recorder itself (from the runner thread, before the load begins). A decorator that forwards events
    /// must then leave those two out, or the recording would hold them twice.
    fn direct_records(&self) -> bool {
        false
    }
}

/// The real engines.
pub struct EngineTests {
    runner: TestRunner,
    events: Mutex<RunnerEvents>,
    gpu: Arc<dyn GpuLauncher>,
    gpu_runs: Mutex<Vec<GpuRun>>,
    sink: Option<RecordSink>,
    gpu_temperature: Option<MetricProbe>,
    gpu_guard_interval: std::time::Duration,
}

impl std::fmt::Debug for EngineTests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineTests").finish_non_exhaustive()
    }
}

impl EngineTests {
    /// A runner for a host with the given facts (use [`HostFacts::probe`] on the real system).
    ///
    /// CPU, RAM and storage tests run on the engine runner with a temperature probe that reads the CPU
    /// sensor under `/sys/class/hwmon` (so a test's temperature limit is enforced when a sensor exists);
    /// GPU tests are launched through [`HardwareGpu`].
    #[must_use]
    pub fn new(host: HostFacts) -> Self {
        let probe: MetricProbe = Arc::new(|| hwmon_cpu_temperature(Path::new("/sys/class/hwmon")));
        Self::with_parts(host, Some(probe), Arc::new(HardwareGpu))
            .with_gpu_temperature(real_gpu_temperature_probe(), std::time::Duration::from_millis(500))
    }

    /// Like [`EngineTests::new`] with an explicit temperature probe and GPU launcher (tests inject fakes).
    #[must_use]
    pub fn with_parts(host: HostFacts, probe: Option<MetricProbe>, gpu: Arc<dyn GpuLauncher>) -> Self {
        Self::with_parts_and_sink(host, probe, gpu, None)
    }

    /// Like [`EngineTests::with_parts`], with a `sink` that receives the `TestStarted` and `TestFinished`
    /// records of every run. For runner tests the runner calls it from its own thread, `TestStarted`
    /// before any worker starts, so the recording has it even if the window stops drawing; GPU tests call
    /// it as they are launched and when they end.
    #[must_use]
    pub fn with_parts_and_sink(
        host: HostFacts,
        probe: Option<MetricProbe>,
        gpu: Arc<dyn GpuLauncher>,
        sink: Option<RecordSink>,
    ) -> Self {
        let cfg = RunnerConfig {
            host,
            temperature_probe: probe,
            record_sink: sink.clone(),
            ..RunnerConfig::default_with_host_placeholder()
        };
        let (runner, events) = TestRunner::new(cfg);
        Self {
            runner,
            events: Mutex::new(events),
            gpu,
            gpu_runs: Mutex::new(Vec::new()),
            sink,
            gpu_temperature: None,
            gpu_guard_interval: std::time::Duration::from_millis(500),
        }
    }

    /// Uses `probe` as the GPU temperature (degrees Celsius) for the temperature limit of GPU compute and
    /// VRAM tests, read about every `interval` while such a test runs.
    #[must_use]
    pub fn with_gpu_temperature(mut self, probe: MetricProbe, interval: std::time::Duration) -> Self {
        self.gpu_temperature = Some(probe);
        self.gpu_guard_interval = interval.max(std::time::Duration::from_millis(5));
        self
    }

    /// [`EngineTests::new`] with a record sink (see [`EngineTests::with_parts_and_sink`]).
    #[must_use]
    pub fn new_with_sink(host: HostFacts, sink: RecordSink) -> Self {
        let probe: MetricProbe = Arc::new(|| hwmon_cpu_temperature(Path::new("/sys/class/hwmon")));
        Self::with_parts_and_sink(host, Some(probe), Arc::new(HardwareGpu), Some(sink))
            .with_gpu_temperature(real_gpu_temperature_probe(), std::time::Duration::from_millis(500))
    }
}

/// The hottest CPU temperature sensor under `root` (a `hwmon` directory), in degrees Celsius.
///
/// Only chips named `coretemp`, `k10temp`, `zenpower` or `cpu_thermal` count. No such chip is
/// [`Unavailable::NotPresent`]; a chip whose files cannot be read is [`Unavailable::Error`].
#[must_use]
pub fn hwmon_cpu_temperature(root: &Path) -> Reading<f64> {
    const CPU_CHIPS: [&str; 4] = ["coretemp", "k10temp", "zenpower", "cpu_thermal"];
    let Ok(dir) = std::fs::read_dir(root) else {
        return Reading::missing_with(Unavailable::NotPresent, "no hwmon directory");
    };
    let mut best: Option<f64> = None;
    let mut chips = 0;
    for chip in dir.flatten() {
        let path = chip.path();
        let Ok(name) = std::fs::read_to_string(path.join("name")) else { continue };
        if !CPU_CHIPS.contains(&name.trim()) {
            continue;
        }
        chips += 1;
        let Ok(files) = std::fs::read_dir(&path) else { continue };
        for f in files.flatten() {
            let fname = f.file_name();
            let fname = fname.to_string_lossy();
            if !(fname.starts_with("temp") && fname.ends_with("_input")) {
                continue;
            }
            if let Some(milli) = std::fs::read_to_string(f.path()).ok().and_then(|t| t.trim().parse::<f64>().ok())
                && milli.is_finite()
            {
                let c = milli / 1000.0;
                best = Some(best.map_or(c, |b| b.max(c)));
            }
        }
    }
    match (best, chips) {
        (Some(c), _) => Reading::new(c),
        (None, 0) => Reading::missing_with(Unavailable::NotPresent, "no CPU temperature sensor under hwmon"),
        (None, _) => Reading::missing_with(Unavailable::Error, "the CPU temperature sensor could not be read"),
    }
}

/// The hottest GPU core temperature (`gpu.N.temp`: NVML for NVIDIA, hwmon for AMD and Intel) read the way the
/// monitor reads it. The collector is created on first use (it loads NVML) and kept; a machine without a GPU
/// sensor gives an unavailable reading, never a number.
#[must_use]
pub fn real_gpu_temperature_probe() -> MetricProbe {
    let collector: Mutex<Option<hypsicare_collect::GpuCollector>> = Mutex::new(None);
    Arc::new(move || {
        use hypsicare_collect::Collector;
        let mut guard = collector.lock();
        let c = guard.get_or_insert_with(|| hypsicare_collect::GpuCollector::new(&hypsicare_core::SysRoot::real()));
        hottest_gpu_core_temperature(&c.sample())
    })
}

/// The highest `gpu.<n>.temp` reading among `samples`; a missing reading never counts as a temperature.
fn hottest_gpu_core_temperature(samples: &[hypsicare_core::Sample]) -> Reading<f64> {
    let mut best: Option<f64> = None;
    let mut seen = false;
    for s in samples {
        let id = s.metric.0.as_str();
        if id.starts_with("gpu.") && id.ends_with(".temp") {
            seen = true;
            if let Some(v) = s.value.value().copied().filter(|v| v.is_finite()) {
                best = Some(best.map_or(v, |b| b.max(v)));
            }
        }
    }
    match (best, seen) {
        (Some(v), _) => Reading::new(v),
        (None, true) => Reading::missing_with(Unavailable::Error, "the GPU temperature sensor gave no value"),
        (None, false) => Reading::missing_with(Unavailable::NotPresent, "no GPU temperature sensor"),
    }
}

/// A GPU test in flight; see [`GpuLauncher`].
pub trait GpuJob: Send {
    /// Asks the test to stop (it ends as interrupted).
    fn cancel(&self);
    /// The test thread has ended.
    fn is_finished(&self) -> bool;
    /// Waits for the result.
    fn join(self: Box<Self>) -> TestResult;
}

/// Starts GPU tests ([`TestKind::Vram`], [`TestKind::GpuCompute`]). May block while the device is opened,
/// so it is only called from a job.
pub trait GpuLauncher: Send + Sync {
    /// Starts `spec`; progress, mismatches and notes go to `sink`.
    ///
    /// # Errors
    /// No usable GPU, or the kind cannot be launched here.
    fn spawn(&self, spec: TestSpec, sink: Arc<dyn TestSink>) -> Result<Box<dyn GpuJob>, Missing>;
}

/// The real launcher: opens the best hardware adapter without a window and runs the `hypsicare-gpu`
/// test on a dedicated thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct HardwareGpu;

struct RealGpuJob(hypsicare_gpu::runner::TestJob);

impl GpuJob for RealGpuJob {
    fn cancel(&self) {
        self.0.cancel();
    }
    fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
    fn join(self: Box<Self>) -> TestResult {
        self.0.join()
    }
}

impl GpuLauncher for HardwareGpu {
    fn spawn(&self, spec: TestSpec, sink: Arc<dyn TestSink>) -> Result<Box<dyn GpuJob>, Missing> {
        use hypsicare_gpu::compute::GpuComputeTest;
        use hypsicare_gpu::device::{AdapterSelect, GpuHandle, create_headless_device};
        use hypsicare_gpu::runner::spawn_test;
        use hypsicare_gpu::vram::VramTest;
        if !matches!(spec.kind, TestKind::Vram | TestKind::GpuCompute) {
            return Err(Missing::unsupported(format!(
                "{} cannot be started from here; use its own view",
                spec.kind.name()
            )));
        }
        let ctx = create_headless_device(&AdapterSelect::Hardware)
            .map_err(|e| Missing::not_present(format!("no usable GPU: {e}")))?;
        let handle = GpuHandle::from_context(&ctx);
        let job = match spec.kind {
            TestKind::Vram => spawn_test(VramTest::new(handle, spec, false), sink),
            _ => spawn_test(GpuComputeTest::new(handle, spec, false), sink),
        }
        .map_err(|e| Missing::error(format!("the GPU test could not start: {e}")))?;
        Ok(Box::new(RealGpuJob(job)))
    }
}

/// Collects what a GPU test thread reports, to be turned into runner events on the UI side.
#[derive(Default)]
struct GpuSink {
    inner: Mutex<GpuSinkInner>,
}

#[derive(Default)]
struct GpuSinkInner {
    progress: Option<TestProgress>,
    mismatches: Vec<TestMismatch>,
    notes: Vec<String>,
    errors: u64,
}

impl TestSink for GpuSink {
    fn progress(&self, p: TestProgress) {
        self.inner.lock().progress = Some(p);
    }
    fn mismatch(&self, m: TestMismatch) {
        let mut g = self.inner.lock();
        if g.mismatches.len() < 64 {
            g.mismatches.push(m);
        }
    }
    fn note(&self, s: String) {
        let mut g = self.inner.lock();
        if g.notes.len() < 64 {
            g.notes.push(s);
        }
    }
    fn errors_total(&self, n: u64) {
        self.inner.lock().errors = n;
    }
}

/// The job slot shared with the thermal guard thread; empty once the result was taken.
type JobSlot = Arc<Mutex<Option<Box<dyn GpuJob>>>>;

struct GpuRun {
    id: TestRunId,
    spec: TestSpec,
    job: JobSlot,
    sink: Arc<GpuSink>,
    announced: bool,
    /// Set by the thermal guard with the reason when it stopped the run.
    thermal_stop: Arc<Mutex<Option<String>>>,
    /// Whether the temperature limit held over the run, when it has one.
    limit: Option<Arc<Mutex<LimitRecord>>>,
}

/// Where the temperature limit of one GPU run could not be checked, for the note on its result.
struct LimitRecord {
    limit_c: f64,
    start: std::time::Instant,
    /// Why no guard runs at all.
    no_guard: Option<&'static str>,
    answered: bool,
    failed: bool,
    /// How long the test ran before the first reading, when that took longer than a cached reading may be old.
    late_first: Option<std::time::Duration>,
    watch: TempWatch,
}

impl LimitRecord {
    fn new(limit_c: f64) -> Self {
        Self {
            limit_c,
            start: std::time::Instant::now(),
            no_guard: None,
            answered: false,
            failed: false,
            late_first: None,
            watch: TempWatch::default(),
        }
    }

    fn observe(&mut self, has_temp: bool) {
        let waited = self.start.elapsed();
        if has_temp && !self.answered && waited >= std::time::Duration::from_secs(3) {
            self.late_first = Some(waited);
        }
        self.answered |= has_temp;
        self.failed |= !has_temp;
        self.watch.observe(std::time::Instant::now(), has_temp);
    }

    /// The notes for the finished result, if the run was not guarded throughout.
    fn notes(&self) -> Vec<String> {
        let limit = self.limit_c;
        let lead = format!("The {limit:.0} \u{b0}C {GPU_LIMIT_NOT_ENFORCED}");
        if let Some(why) = self.no_guard {
            return vec![format!("{lead}: {why}.")];
        }
        if !self.answered {
            // A test over before the sensor had answered either way had nothing to guard.
            let never = format!("{lead}: no GPU temperature sensor was readable during this run.");
            return self.failed.then_some(never).into_iter().collect();
        }
        let late = self.late_first.map(|t| {
            format!("{lead} for the first {:.0} s: no GPU temperature reading was available yet.", t.as_secs_f64())
        });
        late.into_iter().chain(self.watch.note(limit, self.start)).collect()
    }
}

/// Watches the GPU temperature for one run and cancels the job above `limit_c`. It reads `probe` about every
/// half second on its own thread (so the limit holds whatever the window does), says once through the sink
/// when there is no usable reading (the limit is then not enforced) and ends with the job.
fn spawn_gpu_thermal_guard(
    job: JobSlot,
    sink: Arc<GpuSink>,
    stop: Arc<Mutex<Option<String>>>,
    record: Arc<Mutex<LimitRecord>>,
    probe: MetricProbe,
    limit_c: f64,
    interval: std::time::Duration,
) {
    let failed_record = Arc::clone(&record);
    let note_sink = Arc::clone(&sink);
    let spawned = std::thread::Builder::new().name("hyp-gpu-thermal".into()).spawn(move || {
        let mut warned = false;
        loop {
            match job.lock().as_ref() {
                Some(j) if !j.is_finished() => {}
                _ => return,
            }
            let reading = probe();
            record.lock().observe(matches!(reading, Reading::Value(t) if t.is_finite()));
            match reading {
                Reading::Value(t) if t.is_finite() => {
                    if t > limit_c {
                        *stop.lock() =
                            Some(format!("temperature limit exceeded: the GPU is at {t:.1} \u{b0}C, above {limit_c:.1} \u{b0}C"));
                        if let Some(j) = job.lock().as_ref() {
                            j.cancel();
                        }
                        return;
                    }
                }
                _ if !warned => {
                    warned = true;
                    sink.note(
                        "no GPU temperature reading is available: the temperature limit is NOT being enforced for this GPU test"
                            .to_owned(),
                    );
                }
                _ => {}
            }
            std::thread::sleep(interval);
        }
    });
    if spawned.is_err() {
        failed_record.lock().no_guard = Some("the temperature monitor could not start");
        note_sink.note(
            "the GPU temperature monitor could not start: the temperature limit is NOT being enforced".to_owned(),
        );
    }
}

impl GpuRun {
    fn cancel(&self) {
        if let Some(j) = self.job.lock().as_ref() {
            j.cancel();
        }
    }

    fn events(&mut self, out: &mut Vec<RunnerEvent>) {
        if !self.announced {
            self.announced = true;
            out.push(RunnerEvent::Started { run: self.id.clone(), spec: Box::new(self.spec.clone()) });
        }
        let (progress, mismatches, notes, errors) = {
            let mut g = self.sink.inner.lock();
            (g.progress.take(), std::mem::take(&mut g.mismatches), std::mem::take(&mut g.notes), g.errors)
        };
        for m in mismatches {
            out.push(RunnerEvent::Mismatch { run: self.id.clone(), m });
        }
        for text in notes {
            out.push(RunnerEvent::Note { run: self.id.clone(), text });
        }
        if let Some(mut p) = progress {
            p.run = self.id.clone();
            p.errors = p.errors.max(errors);
            out.push(RunnerEvent::Progress(p));
        }
    }
}

/// `RunnerConfig::default()` probes the real host; this builds the same defaults without touching it, so
/// callers always supply the host facts explicitly.
trait RunnerConfigExt {
    fn default_with_host_placeholder() -> RunnerConfig;
}

impl RunnerConfigExt for RunnerConfig {
    fn default_with_host_placeholder() -> RunnerConfig {
        RunnerConfig {
            progress_capacity: 256,
            event_capacity: 4096,
            record_sink: None,
            temperature_probe: None,
            probe_interval: std::time::Duration::from_secs(1),
            global_stop: hypsicare_core::StopConditions::none(),
            max_total_workers: None,
            harness_fault_injection: false,
            host: HostFacts { logical_cpus: 1, mem_total: None, mem_available: None },
        }
    }
}

impl TestControl for EngineTests {
    fn start(&self, spec: TestSpec) -> Result<TestRunId, Missing> {
        if matches!(spec.kind, TestKind::Vram | TestKind::GpuCompute | TestKind::GpuStress) {
            let sink = Arc::new(GpuSink::default());
            let job = self.gpu.spawn(spec.clone(), Arc::clone(&sink) as Arc<dyn TestSink>)?;
            let id = TestRunId::generate();
            if let Some(sink) = &self.sink {
                sink(hypsicare_core::Record::TestStarted { run: id.clone(), spec: spec.clone(), ts: Timestamp::now() });
            }
            let spec_limit = spec.stop.max_temp_c.filter(|t| t.is_finite());
            let run = GpuRun {
                id: id.clone(),
                spec,
                job: Arc::new(Mutex::new(Some(job))),
                sink: Arc::clone(&sink),
                announced: false,
                thermal_stop: Arc::new(Mutex::new(None)),
                limit: spec_limit.map(|l| Arc::new(Mutex::new(LimitRecord::new(l)))),
            };
            if let Some(limit) = spec_limit
                && let Some(record) = &run.limit
            {
                match &self.gpu_temperature {
                    Some(probe) => spawn_gpu_thermal_guard(
                        Arc::clone(&run.job),
                        sink,
                        Arc::clone(&run.thermal_stop),
                        Arc::clone(record),
                        Arc::clone(probe),
                        limit,
                        self.gpu_guard_interval,
                    ),
                    None => {
                        record.lock().no_guard = Some("this build has no GPU temperature probe");
                        sink.note(
                            "this build has no GPU temperature probe: the temperature limit is NOT being enforced for this GPU test"
                                .to_owned(),
                        );
                    }
                }
            }
            self.gpu_runs.lock().push(run);
            return Ok(id);
        }
        self.runner
            .start_spec(spec)
            .map(|h| h.id().clone())
            .map_err(|e| Missing::unsupported(format!("the test could not be started: {e}")))
    }

    fn start_test(&self, test: Box<dyn DiagnosticTest>) -> Result<TestRunId, Missing> {
        self.runner
            .start(test)
            .map(|h| h.id().clone())
            .map_err(|e| Missing::unsupported(format!("the test could not be started: {e}")))
    }

    fn stop(&self, run: &TestRunId) {
        self.runner.stop(run);
        for r in self.gpu_runs.lock().iter().filter(|r| &r.id == run) {
            r.cancel();
        }
    }

    fn stop_all(&self) {
        self.runner.stop_all();
        for r in self.gpu_runs.lock().iter() {
            r.cancel();
        }
    }

    fn drain(&self) -> Vec<RunnerEvent> {
        let mut out = self.events.lock().drain();
        let mut runs = self.gpu_runs.lock();
        for r in runs.iter_mut() {
            r.events(&mut out);
            let finished = r.job.lock().as_ref().is_some_and(|j| j.is_finished());
            let taken = if finished { r.job.lock().take() } else { None };
            if let Some(job) = taken {
                let mut res = job.join();
                res.run = r.id.clone();
                if let Some(limit) = &r.limit {
                    res.notes.extend(limit.lock().notes());
                }
                if let (Some(why), Verdict::Interrupted { reason }) = (r.thermal_stop.lock().clone(), &mut res.verdict)
                {
                    *reason = why;
                }
                // anything reported between the last drain and the end of the thread
                r.events(&mut out);
                if let Some(sink) = &self.sink {
                    sink(hypsicare_core::Record::TestFinished(res.clone()));
                }
                out.push(RunnerEvent::Finished(Box::new(res)));
            }
        }
        runs.retain(|r| r.job.lock().is_some());
        out
    }

    fn direct_records(&self) -> bool {
        self.sink.is_some()
    }

    fn shutdown(&self) {
        self.runner.shutdown();
        for r in self.gpu_runs.lock().iter() {
            r.cancel();
        }
    }
}

/// Synthetic tests for `--demo`: two tests that "run" on the demo clock, so the top-bar chip and the stop
/// buttons can be exercised without load.
pub struct DemoTests {
    clock: Clock,
    state: Mutex<DemoState>,
    /// Prebuilt tests (see [`TestControl::start_test`]) run on a real engines runner, created on first use,
    /// so a demo run goes through exactly the runner, event and record path of a real one.
    real: std::sync::OnceLock<(TestRunner, Mutex<RunnerEvents>)>,
}

struct DemoRun {
    id: TestRunId,
    spec: TestSpec,
    started_ms: i64,
    duration_ms: i64,
    announced: bool,
    stopped: bool,
}

#[derive(Default)]
struct DemoState {
    runs: Vec<DemoRun>,
    seq: u64,
}

impl std::fmt::Debug for DemoTests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemoTests").finish_non_exhaustive()
    }
}

impl DemoTests {
    /// Demo tests on `clock`. With `running` two synthetic tests are already in progress.
    #[must_use]
    pub fn new(clock: Clock, running: bool) -> Self {
        let me = Self { clock, state: Mutex::new(DemoState::default()), real: std::sync::OnceLock::new() };
        if running {
            let now = (me.clock)();
            let mut st = me.state.lock();
            for (kind, name, ago_s, dur_s) in
                [(TestKind::CpuStress, "CPU stress (demo)", 140, 300), (TestKind::Ram, "RAM test (demo)", 55, 600)]
            {
                st.seq += 1;
                let id = TestRunId(format!("demo-run-{}", st.seq));
                st.runs.push(DemoRun {
                    id,
                    spec: TestSpec::new(kind, name),
                    started_ms: now - ago_s * 1000,
                    duration_ms: dur_s * 1000,
                    announced: false,
                    stopped: false,
                });
            }
        }
        me
    }
}

/// Synthetic live metrics of a demo run, named like the engines' (`iterations_per_s`, `covered_mib`, ...).
fn demo_metrics(kind: TestKind, frac: f32) -> Vec<(String, f64)> {
    let f = f64::from(frac);
    match kind {
        TestKind::CpuStress | TestKind::CpuBench => vec![
            ("iterations".into(), 1840.0 * f * 100.0),
            ("iterations_per_s".into(), 1840.0 + 60.0 * (f * 20.0).sin()),
            ("workers".into(), 16.0),
        ],
        TestKind::Ram => vec![
            ("verified_mib".into(), 9_000.0 * f * 4.0),
            ("verify_mib_per_s".into(), 5_200.0),
            ("covered_mib".into(), 8_192.0 * (f * 4.0).min(1.0)),
        ],
        _ => Vec::new(),
    }
}

impl DemoTests {
    fn real_runner(&self) -> &(TestRunner, Mutex<RunnerEvents>) {
        self.real.get_or_init(|| {
            let cfg = RunnerConfig {
                host: HostFacts { logical_cpus: 2, mem_total: None, mem_available: None },
                ..RunnerConfig::default_with_host_placeholder()
            };
            let (runner, events) = TestRunner::new(cfg);
            (runner, Mutex::new(events))
        })
    }
}

impl TestControl for DemoTests {
    fn start_test(&self, test: Box<dyn DiagnosticTest>) -> Result<TestRunId, Missing> {
        self.real_runner()
            .0
            .start(test)
            .map(|h| h.id().clone())
            .map_err(|e| Missing::unsupported(format!("the test could not be started: {e}")))
    }

    fn start(&self, spec: TestSpec) -> Result<TestRunId, Missing> {
        let mut st = self.state.lock();
        st.seq += 1;
        let id = TestRunId(format!("demo-run-{}", st.seq));
        st.runs.push(DemoRun {
            id: id.clone(),
            spec,
            started_ms: (self.clock)(),
            duration_ms: 60_000,
            announced: false,
            stopped: false,
        });
        Ok(id)
    }

    fn stop(&self, run: &TestRunId) {
        if let Some(r) = self.state.lock().runs.iter_mut().find(|r| &r.id == run) {
            r.stopped = true;
        }
        if let Some((runner, _)) = self.real.get() {
            runner.stop(run);
        }
    }

    fn stop_all(&self) {
        for r in &mut self.state.lock().runs {
            r.stopped = true;
        }
        if let Some((runner, _)) = self.real.get() {
            runner.stop_all();
        }
    }

    fn drain(&self) -> Vec<RunnerEvent> {
        let now = (self.clock)();
        let mut st = self.state.lock();
        let mut out = Vec::new();
        for r in &mut st.runs {
            if !r.announced {
                r.announced = true;
                out.push(RunnerEvent::Started { run: r.id.clone(), spec: Box::new(r.spec.clone()) });
            }
            let ts = Timestamp::new(now, 0);
            let frac = ((now - r.started_ms) as f32 / r.duration_ms as f32).clamp(0.0, 1.0);
            if !r.stopped && frac < 1.0 {
                out.push(RunnerEvent::Progress(TestProgress {
                    run: r.id.clone(),
                    ts,
                    fraction: Some(frac),
                    phase: "pattern pass (demo)".to_string(),
                    errors: 0,
                    metrics: demo_metrics(r.spec.kind, frac),
                }));
            }
        }
        let (done, keep): (Vec<DemoRun>, Vec<DemoRun>) =
            std::mem::take(&mut st.runs).into_iter().partition(|r| r.stopped || (now - r.started_ms) >= r.duration_ms);
        st.runs = keep;
        for r in done {
            let verdict = if r.stopped {
                Verdict::Interrupted { reason: "stopped by user".into() }
            } else {
                Verdict::CompletedNoErrors
            };
            let res = TestResult::with_verdict(
                r.id,
                r.spec,
                Timestamp::new(r.started_ms, 0),
                Timestamp::new(now, 0),
                verdict,
            );
            out.push(RunnerEvent::Finished(Box::new(res)));
        }
        if let Some((_, events)) = self.real.get() {
            out.extend(events.lock().drain());
        }
        out
    }

    fn shutdown(&self) {
        self.stop_all();
        if let Some((runner, _)) = self.real.get() {
            runner.shutdown();
        }
    }
}

/// A test the chip lists.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningTest {
    /// The run id.
    pub run: TestRunId,
    /// The test's name.
    pub name: String,
    /// Its kind.
    pub kind: TestKind,
    /// Progress, if the test reports one.
    pub fraction: Option<f32>,
    /// Current phase text.
    pub phase: String,
    /// Errors so far.
    pub errors: u64,
    /// Stop was requested and the run has not ended yet.
    pub stopping: bool,
    /// The spec the run was started with (planned duration, parameters).
    pub spec: TestSpec,
    /// Time of the first event of the run (unix ms, the runner's clock).
    pub since_ms: Option<i64>,
    /// Time of the first error (unix ms), from the first mismatch or the first progress with errors.
    pub first_error_ms: Option<i64>,
    /// Verified mismatches seen so far.
    pub mismatches: u64,
    /// Location text of the newest mismatch.
    pub last_mismatch: Option<String>,
    /// The metrics of the newest progress event (`iterations_per_s`, `covered_mib`, ...).
    pub metrics: Vec<(String, f64)>,
    /// Time of the newest progress event (unix ms).
    pub updated_ms: Option<i64>,
}

impl RunningTest {
    /// The newest value of metric `name`.
    #[must_use]
    pub fn metric(&self, name: &str) -> Option<f64> {
        self.metrics.iter().find(|(n, _)| n == name).map(|(_, v)| *v)
    }
}

/// What [`TestsClient::pump`] learned this frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TestUpdates {
    /// Runs that finished (their results are also kept in [`TestsClient::finished`]).
    pub finished: Vec<TestResult>,
    /// Starts that failed.
    pub start_errors: Vec<Missing>,
}

/// UI-side state of the test runner.
pub struct TestsClient {
    ctrl: Arc<dyn TestControl>,
    running: Vec<RunningTest>,
    finished: VecDeque<TestResult>,
    pending: Vec<(String, Async<TestRunId>)>,
    /// Results of tests that did not run on the shared runner ([`TestsClient::adopt`]), reported by the next pump.
    adopted: Vec<TestResult>,
    /// The clock the lanes' elapsed time is shown against ([`TestsClient::set_now`]); `None` until set.
    now_ms: Option<i64>,
    /// Counts *Stop all* requests; a start job that began before the latest one must not hand its test to the runner.
    stop_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Start jobs that hold a [`StartGuard`] and have not ended yet.
    inflight: Arc<std::sync::atomic::AtomicUsize>,
}

/// Held by a job that hands a test to the runner. It tells the job whether *Stop all* was pressed after the
/// job was created (then the test must not start, or, if it already did, must be stopped at once) and keeps
/// [`TestsClient::starting`] true until the job drops it.
#[derive(Debug)]
pub struct StartGuard {
    epoch: Arc<std::sync::atomic::AtomicU64>,
    at: u64,
    inflight: Arc<std::sync::atomic::AtomicUsize>,
}

impl StartGuard {
    /// Whether *Stop all* was requested after this guard was taken.
    #[must_use]
    pub fn cancelled(&self) -> bool {
        self.epoch.load(std::sync::atomic::Ordering::SeqCst) != self.at
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        self.inflight.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

const MAX_FINISHED: usize = 200;

impl std::fmt::Debug for TestsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestsClient").field("running", &self.running.len()).finish_non_exhaustive()
    }
}

impl TestsClient {
    /// A client on `ctrl`.
    #[must_use]
    pub fn new(ctrl: Arc<dyn TestControl>) -> Self {
        Self {
            ctrl,
            running: Vec::new(),
            finished: VecDeque::new(),
            pending: Vec::new(),
            adopted: Vec::new(),
            now_ms: None,
            stop_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    /// A guard for a start job the caller runs itself (see [`StartGuard`]); take it when the job is created.
    #[must_use]
    pub fn start_guard(&self) -> StartGuard {
        self.inflight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        StartGuard {
            epoch: Arc::clone(&self.stop_epoch),
            at: self.stop_epoch.load(std::sync::atomic::Ordering::SeqCst),
            inflight: Arc::clone(&self.inflight),
        }
    }

    /// Tells the client what time it is on the clock the UI shows elapsed times against. A run that is
    /// announced while this is set counts from that moment (the run start), not from its first progress
    /// event, which can come seconds later.
    pub fn set_now(&mut self, now_ms: i64) {
        self.now_ms = Some(now_ms);
    }

    /// Reads new events from the runner. Cheap; call once per frame.
    pub fn pump(&mut self) -> TestUpdates {
        let mut up = TestUpdates::default();
        for ev in self.ctrl.drain() {
            match ev {
                RunnerEvent::Started { run, spec } => {
                    if !self.running.iter().any(|r| r.run == run) {
                        self.running.push(RunningTest {
                            run,
                            name: spec.name.clone(),
                            kind: spec.kind,
                            fraction: None,
                            phase: "starting".into(),
                            errors: 0,
                            stopping: false,
                            spec: *spec,
                            since_ms: self.now_ms,
                            first_error_ms: None,
                            mismatches: 0,
                            last_mismatch: None,
                            metrics: Vec::new(),
                            updated_ms: None,
                        });
                    }
                }
                RunnerEvent::Progress(p) => {
                    if let Some(r) = self.running.iter_mut().find(|r| r.run == p.run) {
                        r.fraction = p.fraction;
                        r.phase = p.phase;
                        r.errors = p.errors;
                        // the run began no later than its earliest event
                        r.since_ms = Some(r.since_ms.map_or(p.ts.wall_ms, |s| s.min(p.ts.wall_ms)));
                        if p.errors > 0 {
                            r.first_error_ms.get_or_insert(p.ts.wall_ms);
                        }
                        r.metrics = p.metrics;
                        r.updated_ms = Some(p.ts.wall_ms);
                    }
                }
                RunnerEvent::Finished(res) => {
                    self.running.retain(|r| r.run != res.run);
                    up.finished.push((*res).clone());
                    self.finished.push_back(*res);
                    while self.finished.len() > MAX_FINISHED {
                        self.finished.pop_front();
                    }
                }
                RunnerEvent::Mismatch { run, m } => {
                    if let Some(r) = self.running.iter_mut().find(|r| r.run == run) {
                        r.mismatches += 1;
                        r.first_error_ms.get_or_insert(m.ts.wall_ms);
                        r.last_mismatch = Some(m.location);
                    }
                }
                RunnerEvent::Note { .. } => {}
            }
        }
        for res in std::mem::take(&mut self.adopted) {
            up.finished.push(res.clone());
            self.finished.push_back(res);
            while self.finished.len() > MAX_FINISHED {
                self.finished.pop_front();
            }
        }
        self.pending.retain_mut(|(_, a)| {
            if a.poll()
                && let Some(e) = a.error()
            {
                up.start_errors.push(e.clone());
            }
            a.is_loading()
        });
        up
    }

    /// Takes in the result of a test that ran outside the shared runner (the network probes, which their view
    /// runs itself): it joins the finished list, raises the rail badge and the "Test finished" toast with
    /// the next [`TestsClient::pump`], and is what Results and the Stability list show. Use
    /// [`crate::services::Services::adopt_test_result`], which also hands it to the recorder.
    pub fn adopt(&mut self, result: TestResult) {
        self.adopted.push(result);
    }

    /// The runner behind this client, for views that start prebuilt tests themselves
    /// ([`TestControl::start_test`]) and need the run id. Calls may block briefly: use a job.
    #[must_use]
    pub fn control(&self) -> Arc<dyn TestControl> {
        Arc::clone(&self.ctrl)
    }

    /// Starts a test in the background; failures arrive through [`TestsClient::pump`].
    pub fn start(&mut self, jobs: &Jobs, spec: TestSpec) {
        self.start_all(jobs, vec![spec]);
    }

    /// Starts a prebuilt test (see [`TestControl::start_test`]) in the background; a failure arrives through
    /// [`TestsClient::pump`] like that of [`TestsClient::start`].
    pub fn start_prebuilt(&mut self, jobs: &Jobs, test: Box<dyn DiagnosticTest>) {
        let ctrl = Arc::clone(&self.ctrl);
        let name = test.spec().name.clone();
        let guard = self.start_guard();
        let mut a = Async::default();
        a.start(jobs, "start-prebuilt-test", move |_| {
            if guard.cancelled() {
                return Err(Missing::error("stopped before the test started"));
            }
            let id = ctrl.start_test(test)?;
            if guard.cancelled() {
                ctrl.stop(&id);
            }
            Ok(id)
        });
        self.pending.push((name, a));
    }

    /// Starts several tests in the background, one after the other in the order given (in one job, so
    /// the order they reach the runner and the running list does not depend on which worker was quicker).
    /// A test that cannot start is reported through [`TestsClient::pump`] and does not stop the others.
    pub fn start_all(&mut self, jobs: &Jobs, specs: Vec<TestSpec>) {
        if specs.is_empty() {
            return;
        }
        let ctrl = Arc::clone(&self.ctrl);
        let name = specs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ");
        let guard = self.start_guard();
        let mut a = Async::default();
        a.start(jobs, "start-tests", move |_| {
            let mut first_error = None;
            let mut first_id = None;
            for spec in specs {
                if guard.cancelled() {
                    first_error.get_or_insert(Missing::error("stopped before the test started"));
                    break;
                }
                match ctrl.start(spec) {
                    Ok(id) => {
                        if guard.cancelled() {
                            ctrl.stop(&id);
                        }
                        first_id.get_or_insert(id);
                    }
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            match (first_error, first_id) {
                (Some(e), _) => Err(e),
                (None, Some(id)) => Ok(id),
                (None, None) => Err(Missing::error("no test was started")),
            }
        });
        self.pending.push((name, a));
    }

    /// Stops one test.
    pub fn stop(&mut self, run: &TestRunId) {
        if let Some(r) = self.running.iter_mut().find(|r| &r.run == run) {
            r.stopping = true;
        }
        self.ctrl.stop(run);
    }

    /// Stops every test.
    pub fn stop_all(&mut self) {
        self.stop_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for r in &mut self.running {
            r.stopping = true;
        }
        self.ctrl.stop_all();
    }

    /// Whether a start (a job that hands a test to the runner) is still under way.
    #[must_use]
    pub fn starting(&self) -> bool {
        !self.pending.is_empty() || self.inflight.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// Tests in progress.
    #[must_use]
    pub fn running(&self) -> &[RunningTest] {
        &self.running
    }

    /// Finished results, oldest first.
    pub fn finished(&self) -> impl Iterator<Item = &TestResult> {
        self.finished.iter()
    }

    /// `true` while a CPU or RAM test runs (the repaint policy drops to 4 Hz).
    #[must_use]
    pub fn cpu_or_ram_running(&self) -> bool {
        self.running
            .iter()
            .any(|r| matches!(r.kind, TestKind::CpuBench | TestKind::CpuStress | TestKind::Ram | TestKind::Combined))
    }

    /// Stops everything at exit.
    pub fn shutdown(&self) {
        self.ctrl.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::demo::ManualClock;

    #[test]
    fn demo_tests_run_progress_and_finish() {
        let clock = ManualClock::new(1_000_000);
        let mut c = TestsClient::new(Arc::new(DemoTests::new(clock.as_clock(), true)));
        c.pump();
        assert_eq!(c.running().len(), 2);
        assert!(c.cpu_or_ram_running());
        assert!(c.running().iter().all(|r| r.fraction.is_some()));
        clock.advance(200_000);
        let up = c.pump();
        assert_eq!(up.finished.len(), 1, "the 300 s CPU test ends after 140+200 s");
        assert_eq!(up.finished[0].verdict, Verdict::CompletedNoErrors);
        assert_eq!(c.running().len(), 1);
    }

    #[test]
    fn stop_and_stop_all_interrupt_the_runs() {
        let clock = ManualClock::new(1_000_000);
        let mut c = TestsClient::new(Arc::new(DemoTests::new(clock.as_clock(), true)));
        c.pump();
        let first = c.running()[0].run.clone();
        c.stop(&first);
        assert!(c.running()[0].stopping);
        let up = c.pump();
        assert_eq!(up.finished.len(), 1);
        assert!(matches!(up.finished[0].verdict, Verdict::Interrupted { .. }));
        c.stop_all();
        let up = c.pump();
        assert_eq!(up.finished.len(), 1);
        assert!(c.running().is_empty());
        assert_eq!(c.finished().count(), 2);
    }

    /// A control whose `start` waits for a gate, so a test can press Stop all while a start is in flight.
    struct GatedControl {
        gate: Arc<(Mutex<bool>, parking_lot::Condvar)>,
        started: Mutex<Vec<String>>,
        stopped: Mutex<Vec<String>>,
        entered: std::sync::atomic::AtomicBool,
    }

    impl GatedControl {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                gate: Arc::new((Mutex::new(false), parking_lot::Condvar::new())),
                started: Mutex::new(Vec::new()),
                stopped: Mutex::new(Vec::new()),
                entered: std::sync::atomic::AtomicBool::new(false),
            })
        }
        fn open(&self) {
            *self.gate.0.lock() = true;
            self.gate.1.notify_all();
        }
    }

    impl TestControl for GatedControl {
        fn start(&self, spec: TestSpec) -> Result<TestRunId, Missing> {
            let mut open = self.gate.0.lock();
            self.entered.store(true, std::sync::atomic::Ordering::SeqCst);
            while !*open {
                self.gate.1.wait(&mut open);
            }
            self.started.lock().push(spec.name.clone());
            Ok(TestRunId(format!("run-{}", spec.name)))
        }
        fn stop(&self, run: &TestRunId) {
            self.stopped.lock().push(run.0.clone());
        }
        fn stop_all(&self) {}
        fn drain(&self) -> Vec<RunnerEvent> {
            Vec::new()
        }
        fn shutdown(&self) {}
    }

    fn wait_until_not_starting(c: &mut TestsClient) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while c.starting() && std::time::Instant::now() < end {
            c.pump();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!c.starting(), "the start job must end");
    }

    #[test]
    fn stop_all_cancels_tests_whose_start_is_pending() {
        let ctrl = GatedControl::new();
        let jobs = Jobs::new(1);
        let mut c = TestsClient::new(ctrl.clone());
        c.start_all(
            &jobs,
            vec![TestSpec::new(TestKind::CpuBench, "first"), TestSpec::new(TestKind::CpuBench, "second")],
        );
        assert!(c.starting());
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ctrl.entered.load(std::sync::atomic::Ordering::SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(ctrl.entered.load(std::sync::atomic::Ordering::SeqCst), "the job is inside the runner's start");
        c.stop_all();
        assert!(c.starting(), "the start is still under way, so the top bar must still offer Stop all");
        ctrl.open();
        wait_until_not_starting(&mut c);
        // The first test was already inside the runner when the gate opened: it is stopped at once.
        assert_eq!(*ctrl.stopped.lock(), vec!["run-first".to_string()]);
        // The second never reaches the runner.
        assert_eq!(*ctrl.started.lock(), vec!["first".to_string()]);
    }

    #[test]
    fn a_start_after_stop_all_is_not_cancelled() {
        let ctrl = GatedControl::new();
        ctrl.open();
        let jobs = Jobs::new(1);
        let mut c = TestsClient::new(ctrl.clone());
        c.stop_all();
        c.start(&jobs, TestSpec::new(TestKind::CpuBench, "later"));
        wait_until_not_starting(&mut c);
        assert_eq!(*ctrl.started.lock(), vec!["later".to_string()]);
        assert!(ctrl.stopped.lock().is_empty());
    }

    #[test]
    fn a_start_guard_keeps_starting_true_until_dropped_and_sees_stop_all() {
        let mut c = TestsClient::new(GatedControl::new());
        let g = c.start_guard();
        assert!(c.starting());
        assert!(!g.cancelled());
        c.stop_all();
        assert!(g.cancelled());
        drop(g);
        assert!(!c.starting());
    }

    #[test]
    fn starting_goes_through_a_job() {
        let clock = ManualClock::new(1_000_000);
        let jobs = Jobs::new(1);
        let mut c = TestsClient::new(Arc::new(DemoTests::new(clock.as_clock(), false)));
        c.start(&jobs, TestSpec::new(TestKind::CpuBench, "bench"));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while c.running().is_empty() && std::time::Instant::now() < end {
            c.pump();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(c.running().len(), 1);
        assert_eq!(c.running()[0].name, "bench");
    }

    /// A GPU launcher that never touches a GPU: the job ends when told to, or when `finish` is set.
    struct FakeGpu {
        started: Mutex<Vec<TestSpec>>,
        fail: bool,
        finish: Arc<std::sync::atomic::AtomicBool>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }

    struct FakeJob {
        spec: TestSpec,
        finish: Arc<std::sync::atomic::AtomicBool>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }

    impl GpuJob for FakeJob {
        fn cancel(&self) {
            self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        fn is_finished(&self) -> bool {
            self.finish.load(std::sync::atomic::Ordering::SeqCst)
                || self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn join(self: Box<Self>) -> TestResult {
            let verdict = if self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                Verdict::Interrupted { reason: "stopped by user".into() }
            } else {
                Verdict::CompletedNoErrors
            };
            TestResult::with_verdict(
                TestRunId("engine-own-id".into()),
                self.spec,
                Timestamp::new(1, 0),
                Timestamp::new(2, 0),
                verdict,
            )
        }
    }

    impl GpuLauncher for FakeGpu {
        fn spawn(&self, spec: TestSpec, sink: Arc<dyn TestSink>) -> Result<Box<dyn GpuJob>, Missing> {
            if self.fail {
                return Err(Missing::not_present("no usable GPU: fake"));
            }
            sink.progress(TestProgress {
                run: TestRunId("engine-own-id".into()),
                ts: Timestamp::new(5_000, 0),
                fraction: Some(0.5),
                phase: "pattern pass".into(),
                errors: 0,
                metrics: vec![("verified_mib".into(), 12.0)],
            });
            sink.mismatch(TestMismatch {
                ts: Timestamp::new(5_100, 0),
                worker: 0,
                location: "chunk 3".into(),
                expected: "0".into(),
                actual: "1".into(),
                detail: String::new(),
            });
            sink.errors_total(1);
            self.started.lock().push(spec.clone());
            Ok(Box::new(FakeJob { spec, finish: Arc::clone(&self.finish), cancelled: Arc::clone(&self.cancelled) }))
        }
    }

    fn fake_gpu(fail: bool) -> Arc<FakeGpu> {
        Arc::new(FakeGpu { started: Mutex::new(Vec::new()), fail, finish: Arc::default(), cancelled: Arc::default() })
    }

    fn engine_with(gpu: Arc<FakeGpu>) -> EngineTests {
        let host = HostFacts { logical_cpus: 2, mem_total: Some(8 << 30), mem_available: Some(4 << 30) };
        EngineTests::with_parts(host, None, gpu)
    }

    #[test]
    fn gpu_kinds_go_to_the_gpu_launcher_and_come_back_as_lane_events() {
        let gpu = fake_gpu(false);
        let ctrl = engine_with(Arc::clone(&gpu));
        let spec = TestSpec::new(TestKind::Vram, "VRAM test");
        let id = ctrl.start(spec.clone()).expect("starts");
        assert_eq!(gpu.started.lock().as_slice(), [spec]);
        let mut client = TestsClient::new(Arc::new(engine_with(fake_gpu(false))));
        // the same events through a client, so the lane fields are exercised
        let ev = ctrl.drain();
        assert!(matches!(&ev[0], RunnerEvent::Started { run, .. } if *run == id));
        assert!(ev.iter().any(|e| matches!(e, RunnerEvent::Mismatch { run, .. } if *run == id)));
        assert!(ev.iter().any(|e| matches!(e, RunnerEvent::Progress(p) if p.run == id && p.errors == 1)));
        client.start(&Jobs::new(1), TestSpec::new(TestKind::Vram, "VRAM test"));
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while client.running().is_empty() && std::time::Instant::now() < end {
            client.pump();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let lane = &client.running()[0];
        assert_eq!(lane.mismatches, 1);
        assert_eq!(lane.last_mismatch.as_deref(), Some("chunk 3"));
        assert_eq!(lane.first_error_ms, Some(5_100));
        assert_eq!(lane.since_ms, Some(5_000));
        assert_eq!(lane.metric("verified_mib"), Some(12.0));
        gpu.finish.store(true, std::sync::atomic::Ordering::SeqCst);
        let done: Vec<_> = ctrl.drain().into_iter().filter(|e| matches!(e, RunnerEvent::Finished(_))).collect();
        assert_eq!(done.len(), 1);
        let RunnerEvent::Finished(res) = &done[0] else { panic!("finished") };
        assert_eq!(res.run, id, "the result carries the id the UI knows");
        assert!(ctrl.drain().is_empty(), "a finished GPU run is not reported again");
    }

    #[test]
    fn a_sink_gets_test_started_at_start_time_without_any_drain_and_test_finished_at_the_end() {
        let gpu = fake_gpu(false);
        let got: Arc<Mutex<Vec<hypsicare_core::Record>>> = Arc::default();
        let g2 = Arc::clone(&got);
        let sink: RecordSink = Arc::new(move |r| g2.lock().push(r));
        let host = HostFacts { logical_cpus: 2, mem_total: Some(8 << 30), mem_available: Some(4 << 30) };
        let ctrl = EngineTests::with_parts_and_sink(host, None, Arc::clone(&gpu) as Arc<dyn GpuLauncher>, Some(sink));
        assert!(ctrl.direct_records());
        let id = ctrl.start(TestSpec::new(TestKind::Vram, "VRAM test")).expect("starts");
        // nothing drained yet (a window that stopped drawing): the recording already has the start
        assert!(matches!(got.lock().as_slice(), [hypsicare_core::Record::TestStarted { run, .. }] if *run == id));
        gpu.finish.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = ctrl.drain();
        let recs = got.lock();
        assert!(matches!(recs.last(), Some(hypsicare_core::Record::TestFinished(r)) if r.run == id), "{recs:?}");
        assert_eq!(recs.len(), 2);
        // a runner test too: TestStarted comes from the runner thread before any drain
        drop(recs);
        got.lock().clear();
        let spec = TestSpec::new(TestKind::CpuBench, "bench");
        let rid = ctrl.start(spec).expect("runner start");
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while got.lock().is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(matches!(got.lock().first(), Some(hypsicare_core::Record::TestStarted { run, .. }) if *run == rid));
        ctrl.stop_all();
        ctrl.shutdown();
    }

    fn hot_gpu(spec_limit: Option<f64>, probe: MetricProbe) -> (EngineTests, Arc<FakeGpu>, TestRunId) {
        let gpu = fake_gpu(false);
        let ctrl = engine_with(Arc::clone(&gpu)).with_gpu_temperature(probe, std::time::Duration::from_millis(5));
        let mut spec = TestSpec::new(TestKind::GpuCompute, "compute");
        spec.stop.max_temp_c = spec_limit;
        let id = ctrl.start(spec).expect("starts");
        (ctrl, gpu, id)
    }

    fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !f() {
            assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_gpu_test_above_its_temperature_limit_is_stopped_with_the_reason() {
        let (ctrl, gpu, id) = hot_gpu(Some(80.0), Arc::new(|| Reading::new(86.5)));
        wait_until("the guard to cancel the job", || gpu.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        let res = ctrl
            .drain()
            .into_iter()
            .find_map(|e| match e {
                RunnerEvent::Finished(r) => Some(r),
                _ => None,
            })
            .expect("the cancelled run reports its result");
        assert_eq!(res.run, id);
        let Verdict::Interrupted { reason } = &res.verdict else { panic!("{:?}", res.verdict) };
        assert!(reason.contains("temperature limit exceeded") && reason.contains("86.5"), "{reason}");
    }

    #[test]
    fn a_cool_gpu_or_no_limit_is_never_cancelled_and_a_missing_sensor_is_said_not_assumed_cool() {
        let (ctrl, gpu, _) = hot_gpu(Some(90.0), Arc::new(|| Reading::new(60.0)));
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(!gpu.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        ctrl.stop_all();
        let (_c, gpu2, _) = hot_gpu(None, Arc::new(|| Reading::new(200.0)));
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(!gpu2.cancelled.load(std::sync::atomic::Ordering::SeqCst), "no limit, no guard");
        let (ctrl3, gpu3, _) = hot_gpu(
            Some(90.0),
            Arc::new(|| Reading::missing_with(Unavailable::NotPresent, "no GPU temperature sensor")),
        );
        let mut notes = Vec::new();
        wait_until("the not-enforced note", || {
            notes.extend(ctrl3.drain().into_iter().filter_map(|e| match e {
                RunnerEvent::Note { text, .. } => Some(text),
                _ => None,
            }));
            !notes.is_empty()
        });
        assert!(notes[0].contains("NOT being enforced"), "{notes:?}");
        assert!(!gpu3.cancelled.load(std::sync::atomic::Ordering::SeqCst), "no reading is no reason to stop");
    }

    /// A fake GPU run of `kind` under `probe`, let go for `run_for`: the notes of the finished event and of the
    /// recorded result, which must be the same.
    fn limit_notes(kind: TestKind, probe: Option<MetricProbe>, run_for: std::time::Duration) -> Vec<String> {
        let gpu = fake_gpu(false);
        let got: Arc<Mutex<Vec<hypsicare_core::Record>>> = Arc::default();
        let g2 = Arc::clone(&got);
        let sink: RecordSink = Arc::new(move |r| g2.lock().push(r));
        let host = HostFacts { logical_cpus: 2, mem_total: Some(8 << 30), mem_available: Some(4 << 30) };
        let mut ctrl =
            EngineTests::with_parts_and_sink(host, None, Arc::clone(&gpu) as Arc<dyn GpuLauncher>, Some(sink));
        if let Some(probe) = probe {
            ctrl = ctrl.with_gpu_temperature(probe, std::time::Duration::from_millis(5));
        }
        let mut spec = TestSpec::new(kind, "gpu");
        spec.stop.max_temp_c = Some(90.0);
        ctrl.start(spec).expect("starts");
        std::thread::sleep(run_for);
        gpu.finish.store(true, std::sync::atomic::Ordering::SeqCst);
        let res = ctrl
            .drain()
            .into_iter()
            .find_map(|e| match e {
                RunnerEvent::Finished(r) => Some(r),
                _ => None,
            })
            .expect("finished");
        let recorded = got.lock().iter().find_map(|r| match r {
            hypsicare_core::Record::TestFinished(r) => Some(r.notes.clone()),
            _ => None,
        });
        assert_eq!(recorded.as_ref(), Some(&res.notes), "the saved result carries it too");
        res.notes
    }

    #[test]
    fn the_result_of_a_gpu_test_says_when_the_temperature_limit_was_not_enforced() {
        let short = std::time::Duration::from_millis(100);
        let unreadable = || Reading::missing_with(Unavailable::NotPresent, "no GPU temperature sensor");
        for kind in [TestKind::GpuCompute, TestKind::Vram, TestKind::GpuStress] {
            let notes = limit_notes(kind, Some(Arc::new(unreadable)), short);
            assert!(notes.len() == 1 && notes[0].contains(GPU_LIMIT_NOT_ENFORCED), "{kind:?} {notes:?}");
            assert!(notes[0].contains("no GPU temperature sensor was readable"), "{notes:?}");
        }
        let notes = limit_notes(TestKind::Vram, None, short);
        assert!(notes.len() == 1 && notes[0].contains("no GPU temperature probe"), "{notes:?}");
        let cool: MetricProbe = Arc::new(|| Reading::new(60.0));
        assert!(limit_notes(TestKind::GpuCompute, Some(cool), short).is_empty());
        // Readings at first, then none for longer than a cached reading may be trusted.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let dies: MetricProbe = Arc::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3 {
                Reading::new(60.0)
            } else {
                Reading::missing_with(Unavailable::Error, "gone")
            }
        });
        let notes = limit_notes(TestKind::GpuCompute, Some(dies), std::time::Duration::from_millis(3600));
        assert!(notes.len() == 1 && notes[0].contains("stopped answering"), "{notes:?}");
        assert!(!notes[0].contains("readable during this run"), "it was read at first: {notes:?}");
        // Nothing to read for the first seconds: that stretch was not guarded, and no sensor had "stopped".
        let began = std::time::Instant::now();
        let late: MetricProbe = Arc::new(move || {
            if began.elapsed() < std::time::Duration::from_millis(3200) {
                Reading::missing_with(Unavailable::Error, "not yet")
            } else {
                Reading::new(60.0)
            }
        });
        let notes = limit_notes(TestKind::Vram, Some(late), std::time::Duration::from_millis(3600));
        assert!(notes.len() == 1 && notes[0].contains("for the first 3 s"), "{notes:?}");
    }

    #[test]
    fn the_gpu_core_temperature_ignores_other_sensors_and_never_invents_a_value() {
        use hypsicare_core::Sample;
        let ts = Timestamp::new(1, 0);
        let s = |id: &str, v: Reading<f64>| Sample::new(ts, id, v);
        let got = hottest_gpu_core_temperature(&[
            s("gpu.0.temp", Reading::new(61.0)),
            s("gpu.1.temp", Reading::new(72.0)),
            s("gpu.0.temp_junction", Reading::new(99.0)),
            s("cpu.0.temp", Reading::new(100.0)),
        ]);
        assert_eq!(got, Reading::new(72.0));
        let none = hottest_gpu_core_temperature(&[s("gpu.0.util", Reading::new(5.0))]);
        assert_eq!(none.missing_reason().map(|m| m.kind), Some(Unavailable::NotPresent));
        let broken = hottest_gpu_core_temperature(&[s("gpu.0.temp", Reading::not_sampled())]);
        assert_eq!(broken.missing_reason().map(|m| m.kind), Some(Unavailable::Error));
    }

    #[test]
    fn stopping_a_gpu_run_cancels_its_job_and_a_missing_gpu_is_an_error() {
        let gpu = fake_gpu(false);
        let ctrl = engine_with(Arc::clone(&gpu));
        let id = ctrl.start(TestSpec::new(TestKind::GpuCompute, "compute")).expect("starts");
        ctrl.stop(&id);
        assert!(gpu.cancelled.load(std::sync::atomic::Ordering::SeqCst));
        let res: Vec<_> = ctrl
            .drain()
            .into_iter()
            .filter_map(|e| match e {
                RunnerEvent::Finished(r) => Some(r),
                _ => None,
            })
            .collect();
        assert!(matches!(res[0].verdict, Verdict::Interrupted { .. }));
        let none = engine_with(fake_gpu(true));
        let e = none.start(TestSpec::new(TestKind::Vram, "v")).expect_err("no GPU");
        assert_eq!(e.kind, Unavailable::NotPresent);
    }

    #[test]
    fn the_cpu_temperature_probe_reads_only_cpu_chips_and_never_invents_a_value() {
        let d = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            hwmon_cpu_temperature(&d.path().join("nothing")).missing_reason().map(|m| m.kind),
            Some(Unavailable::NotPresent)
        );
        let nvme = d.path().join("hwmon0");
        std::fs::create_dir_all(&nvme).expect("mkdir");
        std::fs::write(nvme.join("name"), "nvme\n").expect("write");
        std::fs::write(nvme.join("temp1_input"), "70000\n").expect("write");
        assert!(hwmon_cpu_temperature(d.path()).is_unavailable(), "a disk sensor is not the CPU");
        let cpu = d.path().join("hwmon1");
        std::fs::create_dir_all(&cpu).expect("mkdir");
        std::fs::write(cpu.join("name"), "k10temp\n").expect("write");
        std::fs::write(cpu.join("temp1_input"), "mess\n").expect("write");
        assert_eq!(hwmon_cpu_temperature(d.path()).missing_reason().map(|m| m.kind), Some(Unavailable::Error));
        std::fs::write(cpu.join("temp1_input"), "61500\n").expect("write");
        std::fs::write(cpu.join("temp2_input"), "58000\n").expect("write");
        assert_eq!(hwmon_cpu_temperature(d.path()), Reading::new(61.5));
    }

    #[test]
    fn the_real_engine_runner_is_idle_until_asked_and_refuses_unknown_kinds() {
        let host = HostFacts { logical_cpus: 2, mem_total: Some(8 << 30), mem_available: Some(4 << 30) };
        let ctrl = EngineTests::new(host);
        assert!(ctrl.drain().is_empty());
        ctrl.stop_all();
        let spec = TestSpec::new(TestKind::Unknown, "not a real test");
        assert!(ctrl.start(spec).is_err());
        ctrl.shutdown();
    }
}
