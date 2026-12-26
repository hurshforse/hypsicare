//! The services layer: everything that talks to the outside world, behind traits, off the UI thread.
//!
//! | piece | what it is |
//! |---|---|
//! | [`jobs`] | worker pool for one-shot queries, request ids, cancellation, [`jobs::Async`] |
//! | [`source`] | [`source::DataSource`] / [`source::SamplerLink`]: the live system |
//! | [`demo`] | the deterministic synthetic source of `--demo` and the tests |
//! | [`history`] | ring-buffer histories with `min/avg/max` over a window |
//! | [`recorder`] | [`recorder::RecorderLink`] (no-op "unreachable" and a fake) and its cached client |
//! | [`testctl`] | the test runner handle behind the top-bar chip |
//!
//! [`Services`] owns them. The shell calls [`Services::pump`] once per frame: it moves finished job results
//! and new sampler batches into memory and returns what changed. Nothing in `pump` blocks or touches the
//! disk.

pub mod demo;
pub mod history;
pub mod jobs;
pub mod live_events;
pub mod long_range;
pub mod recorder;
pub mod results_store;
pub mod source;
pub mod system_theme;
pub mod testctl;

use crate::repaint::RepaintGate;
use crate::state::RangeSel;
use crate::widgets::ToastLevel;
use history::Histories;
use hypsicare_core::{CancelToken, Missing, Paths, Reading, TestResult};
use jobs::{Async, Job, Jobs};
use recorder::{RecorderClient, RecorderLink, RecorderOverhead, RecorderStatus};
use source::{
    Capability, DataSource, EventSource, LiveSource, PreviousRunNotice, SamplerLink, SamplerStats, SourceInfo,
    TopProcess,
};
use std::sync::Arc;
use std::time::Duration;
use testctl::{DemoTests, EngineTests, TestControl, TestsClient};

/// The pieces a [`Services`] is built from. Tests and `--demo` supply fakes.
pub struct ServiceParts {
    /// Where machine data comes from.
    pub source: Arc<dyn DataSource>,
    /// The recorder connection.
    pub recorder: Arc<dyn RecorderLink>,
    /// The test runner.
    pub tests: Arc<dyn TestControl>,
    /// Start the recorder poller thread (tests turn it off and poll by hand).
    pub recorder_poller: bool,
    /// Where finished tests are saved (`None`: nowhere, as in `--demo`, which must not write real records).
    pub results: Option<Arc<results_store::ResultsStore>>,
}

impl ServiceParts {
    /// The real system: live sampling, the real `hypsicared` daemon (started on demand) and the real engines.
    #[must_use]
    pub fn live(paths: &Paths) -> Self {
        let host = hypsicare_engines::HostFacts::probe(&hypsicare_core::SysRoot::real());
        let link: Arc<dyn RecorderLink> = Arc::new(recorder::RealRecorder::new(paths.clone()));
        // what the tests report also goes into the recording's timeline
        // `TestStarted`/`TestFinished` go from the runner thread (before the load starts); progress and
        // mismatches follow from the UI pump. The link keeps a record the recorder cannot take yet.
        let sink_link = Arc::clone(&link);
        let sink: hypsicare_engines::RecordSink = Arc::new(move |r| {
            let _ = sink_link.test_record(r);
        });
        let tests = recorder::ForwardingTests::new(Arc::new(EngineTests::new_with_sink(host, sink)), Arc::clone(&link));
        Self {
            source: Arc::new(LiveSource::new(paths.clone())),
            recorder: link,
            tests: Arc::new(tests),
            recorder_poller: true,
            results: Some(Arc::new(results_store::ResultsStore::new(paths))),
        }
    }

    /// Synthetic parts for `--demo`: demo data, a recording fake recorder, two synthetic running tests.
    #[must_use]
    pub fn demo(clock: demo::Clock) -> Self {
        let now = clock();
        let fake = recorder::FakeRecorder::recording(now - 5_025_000);
        if let RecorderStatus::Recording { session, started_ms, bytes, .. } = fake.status() {
            // checkpointed a moment ago, like a healthy recorder
            fake.set_status(RecorderStatus::Recording { session, started_ms, bytes, last_saved_ms: Some(now - 3_000) });
        }
        let detail = recorder::demo_status(now);
        fake.set_overhead(recorder::overhead_of(&detail));
        fake.set_detail(Some(detail));
        let recorder: Arc<dyn RecorderLink> = Arc::new(fake);
        // the demo tests also report into the (fake) recording, exactly like the real ones
        let tests =
            recorder::ForwardingTests::new(Arc::new(DemoTests::new(Arc::clone(&clock), true)), Arc::clone(&recorder));
        Self {
            source: Arc::new(demo::DemoSource::with_clock(Arc::clone(&clock))),
            recorder,
            tests: Arc::new(tests),
            recorder_poller: false,
            results: None,
        }
    }
}

/// State of the sampler start.
#[derive(Debug, Clone, PartialEq)]
pub enum SamplerState {
    /// The start job is running.
    Starting,
    /// Samples flow.
    Running,
    /// The sampler could not start.
    Failed(Missing),
}

struct PendingCommand {
    /// What is being done, for the sentence that says it failed.
    what: &'static str,
    /// The sentence that says it worked.
    done: &'static str,
    job: Job<()>,
}

const BASELINE_MARKED: &str = "Result marked as baseline.";

/// What [`Services::pump`] found.
#[derive(Debug, Default)]
pub struct PumpReport {
    /// Sampler batches ingested.
    pub batches: usize,
    /// Messages for the notification area.
    pub toasts: Vec<(ToastLevel, String)>,
    /// Tests that finished.
    pub finished_tests: Vec<TestResult>,
    /// The previous-run lookup just completed with this answer.
    pub previous_run: Option<Option<PreviousRunNotice>>,
}

/// Owns every background facility of the application.
pub struct Services {
    /// The job pool.
    pub jobs: Jobs,
    /// A second pool for work that can block for minutes (password dialogs, `systemctl` waiting on polkit,
    /// test starts, export writes). Kept apart from `jobs` so such work never queues the quick view loads
    /// and recorder commands behind it.
    pub slow_jobs: Jobs,
    /// Metric histories.
    pub histories: Histories,
    /// The data source.
    pub source: Arc<dyn DataSource>,
    /// The recorder, cached.
    pub recorder: RecorderClient,
    /// Running and finished tests.
    pub tests: TestsClient,
    /// Optional tools found on this machine (empty until the probe job finishes).
    pub tools: Async<Vec<Capability>>,
    /// The window's wgpu device, queue and egui renderer (`None` in headless runs and tests). Views that
    /// draw GPU content into egui (Hypsi Bench) take it from here.
    pub render_state: Option<eframe::egui_wgpu::RenderState>,
    /// Static source facts (GPU driver lines).
    pub info: SourceInfo,
    /// The event source of the Overview.
    pub events: Arc<dyn EventSource>,
    /// Package, update and last reset of each GPU's driver by PCI address (a background lookup).
    pub driver_facts: Async<Vec<(String, crate::driver::DriverFacts)>>,
    /// Graph data of long ranges, read from the active recording.
    pub long: long_range::LongRanges,
    start_job: Async<Box<dyn SamplerLink>>,
    /// Owned by the services, not by the start job: the job's own token is cancelled as soon as its result
    /// is collected, which would stop the collector threads right after they started.
    sampler_cancel: CancelToken,
    link: Option<Box<dyn SamplerLink>>,
    state: SamplerState,
    previous: Async<Option<PreviousRunNotice>>,
    /// The notice the recorder's own status last reported, so a change is passed on once.
    recorder_notice: Option<PreviousRunNotice>,
    commands: Vec<PendingCommand>,
    results: Option<Arc<results_store::ResultsStore>>,
    /// Saves of finished tests that are still running (see [`Services::pump`]).
    saves: Vec<PendingCommand>,
    gate: Option<RepaintGate>,
    last_stats: SamplerStats,
}

impl std::fmt::Debug for Services {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Services")
            .field("source", &self.source.label())
            .field("sampler", &self.state)
            .finish_non_exhaustive()
    }
}

/// How long the end of the program waits for files that are still being written.
pub(crate) const SAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Worker threads of [`Services::slow_jobs`]: enough for a password dialog, a service action, a test start
/// and an export at once.
pub const SLOW_WORKERS: usize = 4;

impl Services {
    /// Builds the services and starts the background work (sampler start, tool probe, previous-run lookup).
    /// `ctx` lets finished jobs wake the UI.
    #[must_use]
    pub fn new(parts: ServiceParts, interval: Duration, ctx: Option<egui::Context>) -> Self {
        let jobs = Jobs::new(3);
        let slow_jobs = Jobs::new(SLOW_WORKERS);
        let gate = ctx.map(RepaintGate::new);
        if let Some(g) = &gate {
            jobs.set_repaint(g.clone());
            slow_jobs.set_repaint(g.clone());
        }
        let source = parts.source;
        let events = source.events();
        let recorder = if parts.recorder_poller {
            RecorderClient::new(Arc::clone(&parts.recorder), gate.clone())
        } else {
            let c = RecorderClient::without_poller(Arc::clone(&parts.recorder));
            c.poll_once();
            c
        };
        let mut s = Self {
            jobs: jobs.clone(),
            slow_jobs,
            histories: Histories::new(),
            source: Arc::clone(&source),
            recorder,
            tests: TestsClient::new(parts.tests),
            tools: Async::default(),
            render_state: None,
            info: SourceInfo::default(),
            events,
            driver_facts: Async::default(),
            long: long_range::LongRanges::default(),
            start_job: Async::default(),
            sampler_cancel: CancelToken::new(),
            link: None,
            state: SamplerState::Starting,
            previous: Async::default(),
            recorder_notice: None,
            commands: Vec::new(),
            results: parts.results,
            saves: Vec::new(),
            gate,
            last_stats: SamplerStats::default(),
        };
        let src = Arc::clone(&source);
        let sampler_cancel = s.sampler_cancel.clone();
        s.start_job.start(&jobs, "start-sampler", move |_job_cancel| src.start_sampler(interval, &sampler_cancel));
        let src = Arc::clone(&source);
        s.tools.start(&jobs, "probe-tools", move |_| Ok(src.probe_tools()));
        let src = Arc::clone(&source);
        s.previous.start(&jobs, "previous-run", move |_| Ok(src.previous_run()));
        // runs the inventory's GPU section (optional tools): the slow pool, so it never queues the quick loads
        let src = source;
        s.driver_facts.start(&s.slow_jobs.clone(), "gpu-driver-facts", move |cancel| Ok(src.gpu_driver_facts(cancel)));
        s
    }

    /// The driver facts of the GPU `line` describes: waiting while the lookup runs, missing (with the
    /// reason) when it found nothing for this GPU.
    #[must_use]
    pub fn driver_facts_for(&self, line: &source::DriverLine) -> crate::driver::DriverFacts {
        use crate::driver::DriverFacts;
        if let Some(list) = self.driver_facts.value() {
            let hit = line.pci_address.as_deref().and_then(|a| list.iter().find(|(p, _)| p == a));
            return match hit {
                Some((_, f)) => f.clone(),
                None => DriverFacts::missing(&Missing::not_present(
                    "this GPU is not in the hardware inventory (no PCI address, or not a PCI device)",
                )),
            };
        }
        match self.driver_facts.error() {
            Some(e) => DriverFacts::missing(e),
            None => DriverFacts::waiting(),
        }
    }

    /// The driver facts of the first GPU (the one the Overview card and Hypsi Bench show).
    #[must_use]
    pub fn primary_driver_facts(&self) -> crate::driver::DriverFacts {
        match self.info.gpu_drivers.iter().find(|d| d.gpu_index == 0) {
            Some(line) => self.driver_facts_for(line),
            None if self.state == SamplerState::Starting => crate::driver::DriverFacts::waiting(),
            None => {
                crate::driver::DriverFacts::missing(&Missing::unsupported("no GPU driver details for this machine"))
            }
        }
    }

    /// Sets how soon background completions may wake the UI (the shell passes the repaint policy's
    /// current interval every frame).
    pub fn set_repaint_interval(&self, d: Duration) {
        if let Some(g) = &self.gate {
            g.set_min_interval(d);
        }
    }

    /// Current time according to the data source (the demo clock in tests).
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.source.now_ms()
    }

    /// State of the sampler.
    #[must_use]
    pub fn sampler_state(&self) -> &SamplerState {
        &self.state
    }

    /// `[from, to]` in unix ms for a range selection.
    #[must_use]
    pub fn window(&self, range: &RangeSel) -> (i64, i64) {
        range.window(self.now_ms())
    }

    /// When the sampler claims to run but no sample has arrived for far longer than the interval: the age
    /// of the newest sample in ms. `None` while samples are fresh, before the first sample and when the
    /// sampler is not running.
    #[must_use]
    pub fn sampler_stalled_ms(&self) -> Option<i64> {
        if self.state != SamplerState::Running {
            return None;
        }
        let age = self.histories.age_ms()?;
        let limit = self.histories.max_age_ms()?.saturating_mul(2);
        (age > limit).then_some(age)
    }

    /// Sampler counters (dropped samples and so on).
    #[must_use]
    pub fn sampler_stats(&self) -> SamplerStats {
        self.last_stats
    }

    /// Recorder overhead for the status bar.
    #[must_use]
    pub fn recorder_overhead(&self) -> Option<RecorderOverhead> {
        self.recorder.overhead()
    }

    /// The one path for the result of a test that did not run on the shared runner (the network probes, the
    /// responsiveness probe in some builds): it is kept in the finished list ([`TestsClient::adopt`]) and its
    /// `TestStarted` and `TestFinished` records are queued for the recorder's timeline, exactly like those of
    /// a runner test.
    ///
    /// # Errors
    /// The recorder refused a record (not running, queue full): the result is still in the finished list.
    pub fn adopt_test_result(&mut self, result: hypsicare_core::TestResult) -> Result<(), Missing> {
        let link = self.recorder.link();
        let started = hypsicare_core::Record::TestStarted {
            run: result.run.clone(),
            spec: result.spec.clone(),
            ts: result.started,
        };
        let sent = link
            .test_record(started)
            .and_then(|()| link.test_record(hypsicare_core::Record::TestFinished(result.clone())));
        self.tests.adopt(result);
        sent
    }

    /// Changes the sampling interval.
    pub fn set_interval(&self, d: Duration) {
        if let Some(l) = &self.link {
            l.set_interval(d);
        }
    }

    /// The interval the sampler runs at.
    #[must_use]
    pub fn interval(&self) -> Option<Duration> {
        self.link.as_ref().map(|l| l.interval())
    }

    /// The busiest processes, or why there are none.
    #[must_use]
    pub fn top_processes(&self, n: usize) -> Reading<Vec<TopProcess>> {
        match &self.link {
            Some(l) => l.top_processes(n),
            None => Reading::not_sampled(),
        }
    }

    /// Starts recording through the recorder link (a job; the outcome arrives as a toast).
    pub fn start_recording(&mut self) {
        let link = self.recorder.link();
        self.command("Starting the recording", "Recording started.", move || link.start_recording());
    }

    /// Stops recording.
    pub fn stop_recording(&mut self) {
        let link = self.recorder.link();
        self.command("Stopping the recording", "Recording stopped.", move || link.stop_recording());
    }

    /// Adds a note to the timeline.
    pub fn annotate(&mut self, text: String) {
        let link = self.recorder.link();
        self.command("Adding the note", "Note added to the timeline.", move || link.annotate(&text));
    }

    /// Asks the recorder for its status again right away (the pill's "Try again" while it is unreachable).
    /// The answer reaches the pill through the cached status once the job ran.
    pub fn retry_recorder(&mut self) {
        let link = self.recorder.link();
        self.command("Reaching the recorder", "The recorder answers.", move || match link.status() {
            RecorderStatus::Unreachable { reason } => Err(Missing::error(reason)),
            _ => Ok(()),
        });
    }

    /// Toggles recording according to the cached status; does nothing while the recorder is unreachable
    /// except to say so.
    pub fn toggle_recording(&mut self) -> Option<String> {
        match self.recorder.status() {
            RecorderStatus::Recording { .. } => {
                self.stop_recording();
                None
            }
            RecorderStatus::NotRecording => {
                self.start_recording();
                None
            }
            RecorderStatus::Unreachable { reason } => Some(format!("The recorder is unreachable: {reason}")),
        }
    }

    /// Adds the note `baseline: <label>` to the saved copy of a finished test (a job; the outcome arrives as
    /// a toast). Works with no recording running.
    pub fn mark_saved_baseline(&mut self, run: hypsicare_core::TestRunId, started_ms: i64, label: String) {
        let Some(store) = self.results.clone() else {
            self.saves.push(PendingCommand {
                what: "Marking the baseline",
                done: BASELINE_MARKED,
                job: self.jobs.spawn("mark-baseline", |_| Err(Missing::unsupported("this run does not save results"))),
            });
            return;
        };
        let job = self.jobs.spawn("mark-baseline", move |cancel| {
            let id = store
                .find(&run, Some(started_ms), cancel)?
                .ok_or_else(|| Missing::not_present("the saved copy of this result"))?;
            results_store::mark_baseline_in(store.store(), &id, &label, now_ms())
        });
        self.commands.push(PendingCommand { what: "Marking the baseline", done: BASELINE_MARKED, job });
    }

    fn command(
        &mut self,
        what: &'static str,
        done: &'static str,
        f: impl FnOnce() -> Result<(), Missing> + Send + 'static,
    ) {
        // The cache is refreshed inside the same job, after the command, so by the time the result is
        // collected the pill and the next toggle already see the recorder's new state.
        let refresher = self.recorder.refresher();
        let job = self.jobs.spawn("recorder-command", move |_| {
            let r = f();
            refresher.run();
            r
        });
        self.commands.push(PendingCommand { what, done, job });
    }

    /// Moves finished work into memory. Never blocks. Call once per frame.
    pub fn pump(&mut self) -> PumpReport {
        let mut rep = PumpReport::default();
        // sampler start
        if self.start_job.poll() {
            match self.start_job.take_value() {
                Some(link) => {
                    self.info = link.info();
                    self.histories.expect_collectors(self.info.collectors);
                    self.link = Some(link);
                    self.state = SamplerState::Running;
                }
                None => {
                    let e =
                        self.start_job.error().cloned().unwrap_or_else(|| Missing::error("the sampler did not start"));
                    rep.toasts.push((ToastLevel::Error, format!("Sampling could not start: {e}")));
                    self.state = SamplerState::Failed(e);
                }
            }
        }
        if let Some(l) = &self.link {
            for b in l.drain() {
                self.histories.ingest(&b);
                rep.batches += 1;
            }
            self.last_stats = l.stats();
        }
        let interval_ms = self.interval().map_or(1000, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.histories.set_clock(self.source.now_ms(), interval_ms);
        self.tools.poll();
        self.driver_facts.poll();
        if self.previous.poll() {
            rep.previous_run = Some(self.previous.value().cloned().flatten());
        }
        // The recorder knows its own previous session best; when it reports one, that is the banner.
        let from_recorder = self.recorder.previous_run();
        if from_recorder.is_some() && from_recorder != self.recorder_notice {
            self.recorder_notice.clone_from(&from_recorder);
            rep.previous_run = Some(from_recorder);
        }
        // recorder commands
        let mut finished = Vec::new();
        self.commands.retain(|c| match c.job.try_take() {
            None => true,
            Some(r) => {
                finished.push((c.what, c.done, r));
                false
            }
        });
        for (what, sentence, r) in finished {
            match r {
                Ok(()) => rep.toasts.push((ToastLevel::Ok, sentence.to_string())),
                Err(e) => rep.toasts.push((ToastLevel::Error, format!("{what} failed: {e}"))),
            }
        }
        // tests
        self.tests.set_now(self.source.now_ms());
        let up = self.tests.pump();
        for e in up.start_errors {
            rep.toasts.push((ToastLevel::Error, format!("A test could not start: {e}")));
        }
        // the one place every finished test passes (runner tests, Hypsi Bench, the network and OS probes):
        // each is saved to `results/` whether or not a recording is running
        if let Some(store) = &self.results {
            for r in &up.finished {
                let (store, r) = (Arc::clone(store), r.clone());
                let job = self.slow_jobs.spawn("save-result", move |_| store.save(&r).map(|_| ()));
                self.saves.push(PendingCommand { what: "Saving the test result", done: "Result saved.", job });
            }
        }
        self.saves.retain(|c| match c.job.try_take() {
            None => true,
            Some(r) => {
                if let Err(e) = r {
                    rep.toasts.push((ToastLevel::Error, format!("{} failed: {e}", c.what)));
                }
                false
            }
        });
        rep.finished_tests = up.finished;
        rep
    }

    /// Stops sampling and tests (bounded wait). Called when the app exits.
    pub fn shutdown(&mut self) {
        self.tests.stop_all();
        self.tests.shutdown();
        self.start_job.cancel();
        self.sampler_cancel.cancel();
        // the process ends without waiting for the workers, so results on their way to the disk are waited for here
        let until = std::time::Instant::now() + SAVE_WAIT;
        for c in self.saves.drain(..) {
            match c.job.wait(until.saturating_duration_since(std::time::Instant::now())) {
                Some(Ok(())) => {}
                Some(Err(e)) => tracing::warn!("{} failed: {e}", c.what),
                None => tracing::warn!("{} did not finish before the program closed", c.what),
            }
        }
        if let Some(l) = self.link.take() {
            l.stop();
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl Drop for Services {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use demo::ManualClock;
    use recorder::UnreachableRecorder;

    pub(crate) fn demo_services(clock: &ManualClock) -> Services {
        Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None)
    }

    pub(crate) fn pump_until_running(s: &mut Services) {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while *s.sampler_state() == SamplerState::Starting && std::time::Instant::now() < end {
            s.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        s.pump();
    }

    #[test]
    fn the_demo_sampler_fills_the_histories_and_follows_the_clock() {
        let clock = ManualClock::new(1_700_000_000_000);
        let mut s = demo_services(&clock);
        pump_until_running(&mut s);
        assert_eq!(*s.sampler_state(), SamplerState::Running);
        assert!(s.histories.len() > 30);
        let n0 = s.histories.series("cpu.total.util").map_or(0, history::Series::raw_len);
        assert!(n0 > 500);
        clock.advance(2000);
        let rep = s.pump();
        assert_eq!(rep.batches, 2);
        assert_eq!(s.histories.series("cpu.total.util").map(history::Series::raw_len), Some(n0 + 2));
        assert!(s.histories.latest("cpu.total.util").is_value());
        assert_eq!(
            s.histories.latest("cpu.rapl.package_0.power").missing_reason().map(|m| m.kind),
            Some(hypsicare_core::Unavailable::PermissionDenied)
        );
        let (from, to) = s.window(&RangeSel::Live { secs: 60 });
        assert_eq!(to - from, 60_000);
    }

    #[test]
    fn driver_facts_are_waiting_then_matched_to_the_gpu_by_pci_address() {
        let clock = ManualClock::new(1_700_000_000_000);
        let mut s = demo_services(&clock);
        pump_until_running(&mut s);
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while s.driver_facts.is_loading() && std::time::Instant::now() < end {
            s.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        let f = s.primary_driver_facts();
        assert!(f.package.is_value(), "the package of the demo driver: {:?}", f.package);
        assert_eq!(f.update_available, Reading::Value(true));
        assert!(f.last_reset.value().is_some_and(|l| l.contains("previous boot")), "{:?}", f.last_reset);
        // a GPU with no PCI address is not matched to somebody else's facts
        let stray = source::DriverLine {
            gpu_index: 5,
            name: Reading::Value("x".into()),
            driver: Reading::Value("y".into()),
            pci_address: None,
        };
        let f = s.driver_facts_for(&stray);
        assert_eq!(f.package.missing_reason().map(|m| m.kind), Some(hypsicare_core::Unavailable::NotPresent));
    }

    #[test]
    fn recording_commands_run_as_jobs_and_report_back() {
        let clock = ManualClock::new(1_700_000_000_000);
        let fake = Arc::new(recorder::FakeRecorder::new(RecorderStatus::NotRecording));
        let parts = ServiceParts {
            source: Arc::new(demo::DemoSource::with_clock(clock.as_clock())),
            recorder: fake.clone(),
            tests: Arc::new(DemoTests::new(clock.as_clock(), false)),
            recorder_poller: false,
            results: None,
        };
        let mut s = Services::new(parts, Duration::from_secs(1), None);
        assert_eq!(s.recorder.status(), RecorderStatus::NotRecording);
        assert_eq!(s.toggle_recording(), None);
        let end = std::time::Instant::now() + Duration::from_secs(3);
        let mut toasts = Vec::new();
        while toasts.is_empty() && std::time::Instant::now() < end {
            toasts.extend(s.pump().toasts);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fake.calls(), ["start"]);
        assert_eq!(toasts[0].0, ToastLevel::Ok);
        fake.set_fail_commands(true);
        s.annotate("hello".into());
        let mut toasts = Vec::new();
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while toasts.is_empty() && std::time::Instant::now() < end {
            toasts.extend(s.pump().toasts);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(toasts[0].0, ToastLevel::Error);
    }

    #[test]
    fn toggling_an_unreachable_recorder_explains_instead_of_pretending() {
        let clock = ManualClock::new(1_700_000_000_000);
        let parts = ServiceParts {
            source: Arc::new(demo::DemoSource::with_clock(clock.as_clock())),
            recorder: Arc::new(UnreachableRecorder::new("no socket")),
            tests: Arc::new(DemoTests::new(clock.as_clock(), false)),
            recorder_poller: false,
            results: None,
        };
        let mut s = Services::new(parts, Duration::from_secs(1), None);
        let msg = s.toggle_recording().expect("a message");
        assert!(msg.contains("no socket"));
    }

    /// A source that wraps the demo and records the token it was started with, like the real one does
    /// (the real sampler keeps a child of it for its collector threads). `skew_ms` moves "now" ahead of
    /// the demo clock so a stalled sampler can be simulated.
    struct ProbeSource {
        inner: demo::DemoSource,
        token: parking_lot::Mutex<Option<CancelToken>>,
        skew_ms: std::sync::atomic::AtomicI64,
    }

    impl ProbeSource {
        fn new(clock: &ManualClock) -> Arc<Self> {
            Arc::new(Self {
                inner: demo::DemoSource::with_clock(clock.as_clock()),
                token: parking_lot::Mutex::new(None),
                skew_ms: std::sync::atomic::AtomicI64::new(0),
            })
        }
    }

    impl DataSource for ProbeSource {
        fn label(&self) -> &'static str {
            "probe"
        }
        fn synthetic(&self) -> bool {
            true
        }
        fn now_ms(&self) -> i64 {
            self.inner.now_ms() + self.skew_ms.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn start_sampler(&self, i: Duration, cancel: &CancelToken) -> Result<Box<dyn SamplerLink>, Missing> {
            *self.token.lock() = Some(cancel.clone());
            self.inner.start_sampler(i, cancel)
        }
        fn probe_tools(&self) -> Vec<Capability> {
            self.inner.probe_tools()
        }
        fn previous_run(&self) -> Option<PreviousRunNotice> {
            None
        }
        fn events(&self) -> Arc<dyn EventSource> {
            self.inner.events()
        }
    }

    fn probe_services(src: &Arc<ProbeSource>, clock: &ManualClock) -> Services {
        let parts = ServiceParts {
            source: src.clone(),
            recorder: Arc::new(UnreachableRecorder::new("none")),
            tests: Arc::new(DemoTests::new(clock.as_clock(), false)),
            recorder_poller: false,
            results: None,
        };
        Services::new(parts, Duration::from_secs(1), None)
    }

    #[test]
    fn the_sampler_token_outlives_the_start_job_and_dies_on_shutdown() {
        let clock = ManualClock::new(1_700_000_000_000);
        let src = ProbeSource::new(&clock);
        let mut s = probe_services(&src, &clock);
        pump_until_running(&mut s);
        for _ in 0..5 {
            s.pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        let token = src.token.lock().clone().expect("the sampler was started");
        assert!(!token.is_cancelled(), "collecting the start job's result must not cancel the sampler");
        s.shutdown();
        assert!(token.is_cancelled(), "shutdown stops the sampler");
    }

    #[test]
    fn a_stalled_sampler_is_reported_and_its_last_value_is_not_current() {
        let clock = ManualClock::new(1_700_000_000_000);
        let src = ProbeSource::new(&clock);
        let mut s = probe_services(&src, &clock);
        pump_until_running(&mut s);
        assert!(s.histories.latest("cpu.total.util").is_value());
        assert_eq!(s.sampler_stalled_ms(), None);
        // 30 s pass and no batch arrives
        src.skew_ms.store(30_000, std::sync::atomic::Ordering::SeqCst);
        s.pump();
        assert!(s.sampler_stalled_ms().is_some_and(|ms| ms >= 29_000));
        let r = s.histories.latest("cpu.total.util");
        assert_eq!(r.missing_reason().map(|m| m.kind), Some(hypsicare_core::Unavailable::NotSampled));
    }

    #[test]
    fn a_recorder_command_refreshes_the_cache_so_toggling_alternates() {
        let clock = ManualClock::new(1_700_000_000_000);
        let fake = Arc::new(recorder::FakeRecorder::new(RecorderStatus::NotRecording));
        let parts = ServiceParts {
            source: Arc::new(demo::DemoSource::with_clock(clock.as_clock())),
            recorder: fake.clone(),
            tests: Arc::new(DemoTests::new(clock.as_clock(), false)),
            recorder_poller: false,
            results: None,
        };
        let mut s = Services::new(parts, Duration::from_secs(1), None);
        let wait = |s: &mut Services| {
            let end = std::time::Instant::now() + Duration::from_secs(3);
            let mut got = false;
            while !got && std::time::Instant::now() < end {
                got = !s.pump().toasts.is_empty();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(got, "the command finished");
        };
        s.toggle_recording();
        wait(&mut s);
        assert!(matches!(s.recorder.status(), RecorderStatus::Recording { .. }), "the pill sees the new state");
        s.toggle_recording();
        wait(&mut s);
        assert_eq!(s.recorder.status(), RecorderStatus::NotRecording);
        assert_eq!(fake.calls(), ["start", "stop"]);
    }

    fn finished_result(run: &str) -> TestResult {
        let spec = hypsicare_core::TestSpec::new(hypsicare_core::TestKind::CpuStress, "CPU stress");
        TestResult::with_verdict(
            hypsicare_core::TestRunId(run.into()),
            spec,
            hypsicare_core::Timestamp::new(1_700_000_000_000, 0),
            hypsicare_core::Timestamp::new(1_700_000_060_000, 0),
            hypsicare_core::Verdict::CompletedNoErrors,
        )
    }

    fn services_saving_to(store: results_store::ResultsStore) -> Services {
        let clock = ManualClock::new(1_700_000_000_000);
        let parts = ServiceParts {
            source: Arc::new(demo::DemoSource::with_clock(clock.as_clock())),
            recorder: Arc::new(UnreachableRecorder::new("no recorder")),
            tests: Arc::new(DemoTests::new(clock.as_clock(), false)),
            recorder_poller: false,
            results: Some(Arc::new(store)),
        };
        Services::new(parts, Duration::from_secs(1), None)
    }

    /// Regression: `results/` had no writer. A test that finishes with no recording running is saved, once.
    #[test]
    fn a_finished_test_is_saved_with_no_recording_running_and_only_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = results_store::ResultsStore::at(dir.path());
        let mut s = services_saving_to(store.clone());
        assert_eq!(s.recorder.status(), RecorderStatus::Unreachable { reason: "no recorder".into() });
        s.tests.adopt(finished_result("run-a"));
        assert_eq!(s.pump().finished_tests.len(), 1);
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let count = |store: &results_store::ResultsStore| store.store().list_sessions().map_or(0, |l| l.len());
        while count(&store) == 0 && std::time::Instant::now() < end {
            s.pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(count(&store), 1);
        // the same run again changes nothing
        s.tests.adopt(finished_result("run-a"));
        s.pump();
        std::thread::sleep(Duration::from_millis(200));
        s.pump();
        assert_eq!(count(&store), 1);
        // a second run is a second saved result
        s.tests.adopt(finished_result("run-b"));
        while count(&store) < 2 && std::time::Instant::now() < end {
            s.pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(count(&store), 2);
    }

    /// The process does not wait for the workers, so closing the window has to.
    #[test]
    fn a_result_that_waits_for_a_worker_is_saved_before_the_program_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = results_store::ResultsStore::at(dir.path());
        let mut s = services_saving_to(store.clone());
        let busy: Vec<_> = (0..2 * SLOW_WORKERS)
            .map(|_| {
                s.slow_jobs.spawn("busy", |_| {
                    std::thread::sleep(Duration::from_millis(150));
                    Ok(())
                })
            })
            .collect();
        s.tests.adopt(finished_result("run-z"));
        s.pump();
        s.shutdown();
        assert_eq!(store.store().list_sessions().expect("list").len(), 1);
        drop(busy);
    }

    #[test]
    fn a_result_that_cannot_be_saved_is_an_error_toast() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"x").expect("file");
        let mut s = services_saving_to(results_store::ResultsStore::at(blocker.join("results")));
        s.tests.adopt(finished_result("run-x"));
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let mut toasts = s.pump().toasts;
        while !toasts.iter().any(|t| t.0 == ToastLevel::Error) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            toasts.extend(s.pump().toasts);
        }
        assert!(
            toasts.iter().any(|t| t.0 == ToastLevel::Error && t.1.contains("Saving the test result failed")),
            "{toasts:?}"
        );
    }

    #[test]
    fn a_saved_result_is_marked_as_baseline_through_a_job_without_a_recording() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = results_store::ResultsStore::at(dir.path());
        let mut s = services_saving_to(store.clone());
        let res = finished_result("run-m");
        store.save(&res).expect("saved");
        s.mark_saved_baseline(res.run.clone(), res.started.wall_ms, "stock".into());
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let mut toasts = Vec::new();
        while toasts.is_empty() && std::time::Instant::now() < end {
            toasts.extend(s.pump().toasts);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(toasts, vec![(ToastLevel::Ok, "Result marked as baseline.".to_string())]);
        let q = hypsicare_analyze::Query::new(store.store(), hypsicare_analyze::Scope::All);
        let id = results_store::session_for(&res.run, res.started.wall_ms);
        let marks = hypsicare_analyze::compare::baseline_marks(&q, &id).expect("marks");
        assert_eq!(marks.len(), 1);
        assert!(marks[0].stock);
        // the mark is stored in the one annotation representation the recorder writes (origin kind and component)
        let reader = store.store().open_session(&id).expect("reader");
        let kinds = hypsicare_store::KindSet::of(&[hypsicare_store::RecordKind::Event]);
        let notes: Vec<hypsicare_core::Event> = reader
            .records(None, kinds)
            .filter_map(|r| match r.expect("record").record {
                hypsicare_core::Record::Event(e) if e.message.starts_with("baseline:") => Some(e),
                _ => None,
            })
            .collect();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].is_annotation());
        assert_eq!(notes[0].component.as_deref(), Some(hypsicare_core::ANNOTATION_COMPONENT));
        // a run that was never saved cannot be marked, and says so
        s.mark_saved_baseline(hypsicare_core::TestRunId("nope".into()), 5, "x".into());
        let mut toasts = Vec::new();
        while toasts.is_empty() && std::time::Instant::now() < end {
            toasts.extend(s.pump().toasts);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(toasts[0].0 == ToastLevel::Error && toasts[0].1.contains("saved copy"), "{toasts:?}");
    }
}
