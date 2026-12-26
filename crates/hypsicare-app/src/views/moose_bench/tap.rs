//! The side channel from a running GPU test to the HUD.
//!
//! The shared test runner keeps only phase, fraction and error count of a progress report. The HUD also
//! needs the frame rate, the frame time and the fault flags in it, so every run is wrapped in a
//! [`TappedTest`] that copies those into a [`RunTap`] before handing the report on to the runner.

use hypsicare_core::{CancelToken, DiagnosticTest, TestMismatch, TestProgress, TestResult, TestSink, TestSpec};
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Instant;

/// Frame-time samples kept for the graph (progress arrives about four times a second).
const MAX_SAMPLES: usize = 4800;
/// Notes kept for the result card.
const MAX_NOTES: usize = 32;

/// One progress report's worth of frame data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSample {
    /// Milliseconds since the run started.
    pub t_ms: f64,
    /// Time of the most recent frame in milliseconds.
    pub frame_ms: f64,
    /// Frames per second over the report's window.
    pub fps: f64,
}

/// What the HUD reads. A clone of the tap's state at one moment.
#[derive(Debug, Clone, Default)]
pub struct TapState {
    /// The latest phase text (`building scene`, `benchmark`, `stress`, `idle`, `integrity pass`, ...).
    pub phase: String,
    /// Progress of a fixed-length run.
    pub fraction: Option<f32>,
    /// Frames rendered so far (as reported).
    pub frames: Option<u64>,
    /// Frame samples, oldest first.
    pub samples: Vec<FrameSample>,
    /// The device was reported lost.
    pub device_lost: bool,
    /// Errors that no error scope caught on the device.
    pub gpu_errors: u64,
    /// Itemised mismatches reported by the test.
    pub mismatches: u64,
    /// Notes the test emitted while running.
    pub notes: Vec<String>,
    /// Sensor readings the test itself took, by metric name (`gpu.temp_c`, ...). Only used for the
    /// result card; the HUD reads the shared histories.
    pub sensors: Vec<(String, f64)>,
    /// Reports received.
    pub reports: u64,
    /// Counts every change, so that a reader copies the state only when it has to.
    pub changes: u64,
}

/// Shared between the test thread (writer) and the UI (reader).
#[derive(Debug)]
pub struct RunTap {
    start: Instant,
    state: Mutex<TapState>,
}

impl Default for RunTap {
    fn default() -> Self {
        Self::new()
    }
}

impl RunTap {
    /// An empty tap; time zero is now.
    #[must_use]
    pub fn new() -> Self {
        Self { start: Instant::now(), state: Mutex::new(TapState::default()) }
    }

    /// A copy of the current state.
    #[must_use]
    pub fn snapshot(&self) -> TapState {
        self.state.lock().clone()
    }

    /// Brings `seen` up to date. The interface does this every frame, so an unchanged state is not copied.
    pub fn refresh(&self, seen: &mut Arc<TapState>) {
        let s = self.state.lock();
        if s.changes != seen.changes {
            *seen = Arc::new(s.clone());
        }
    }

    /// Records one progress report.
    pub fn record(&self, p: &TestProgress) {
        let t_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let mut s = self.state.lock();
        s.reports += 1;
        s.changes += 1;
        s.phase.clone_from(&p.phase);
        s.fraction = p.fraction;
        let get = |name: &str| p.metrics.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
        if let Some(f) = get("frames").filter(|f| f.is_finite() && *f >= 0.0) {
            s.frames = Some(f as u64);
        }
        if let (Some(fps), Some(ms)) = (get("fps"), get("frame_ms")) {
            // An idle phase reports fps 0 and no frame time: it is a phase, not a sample.
            if fps.is_finite() && ms.is_finite() && fps > 0.0 && ms > 0.0 {
                if s.samples.len() >= MAX_SAMPLES {
                    s.samples.remove(0);
                }
                s.samples.push(FrameSample { t_ms, frame_ms: ms, fps });
            }
        }
        if get("faults.device_lost").is_some_and(|v| v >= 0.5) {
            s.device_lost = true;
        }
        if let Some(e) = get("faults.uncaptured_errors").filter(|v| v.is_finite() && *v >= 0.0) {
            s.gpu_errors = s.gpu_errors.max(e as u64);
        }
        let sensors: Vec<(String, f64)> =
            p.metrics.iter().filter(|(n, _)| n.starts_with("gpu.")).map(|(n, v)| (n.clone(), *v)).collect();
        if !sensors.is_empty() {
            s.sensors = sensors;
        }
    }

    fn note(&self, text: String) {
        let mut s = self.state.lock();
        if s.notes.len() < MAX_NOTES {
            s.notes.push(text);
            s.changes += 1;
        }
    }

    fn mismatch(&self) {
        let mut s = self.state.lock();
        s.mismatches += 1;
        s.changes += 1;
    }
}

/// A sink that feeds the tap and passes everything on.
struct TeeSink<'a> {
    inner: &'a dyn TestSink,
    tap: &'a RunTap,
}

impl TestSink for TeeSink<'_> {
    fn progress(&self, p: TestProgress) {
        self.tap.record(&p);
        self.inner.progress(p);
    }

    fn mismatch(&self, m: TestMismatch) {
        self.tap.mismatch();
        self.inner.mismatch(m);
    }

    fn note(&self, s: String) {
        self.tap.note(s.clone());
        self.inner.note(s);
    }

    fn errors_total(&self, n: u64) {
        self.inner.errors_total(n);
    }
}

/// Wraps a test so that its progress reports also reach a [`RunTap`].
pub struct TappedTest {
    inner: Box<dyn DiagnosticTest>,
    tap: Arc<RunTap>,
}

impl TappedTest {
    /// Wraps `inner`.
    #[must_use]
    pub fn new(inner: Box<dyn DiagnosticTest>, tap: Arc<RunTap>) -> Self {
        Self { inner, tap }
    }
}

impl DiagnosticTest for TappedTest {
    fn spec(&self) -> &TestSpec {
        self.inner.spec()
    }

    fn run(&mut self, cancel: &CancelToken, sink: &dyn TestSink) -> TestResult {
        let tee = TeeSink { inner: sink, tap: &self.tap };
        self.inner.run(cancel, &tee)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::{TestRunId, Timestamp};

    fn progress(phase: &str, metrics: Vec<(&str, f64)>) -> TestProgress {
        TestProgress {
            run: TestRunId::generate(),
            ts: Timestamp::now(),
            fraction: Some(0.5),
            phase: phase.into(),
            errors: 0,
            metrics: metrics.into_iter().map(|(n, v)| (n.to_string(), v)).collect(),
        }
    }

    #[test]
    fn frame_data_and_faults_are_kept_and_idle_phases_are_not_samples() {
        let tap = RunTap::new();
        tap.record(&progress("benchmark", vec![("fps", 120.0), ("frame_ms", 8.3), ("frames", 600.0)]));
        tap.record(&progress("idle", vec![("fps", 0.0)]));
        tap.record(&progress("benchmark", vec![("faults.device_lost", 1.0), ("faults.uncaptured_errors", 3.0)]));
        let s = tap.snapshot();
        assert_eq!(s.samples.len(), 1);
        assert_eq!(s.frames, Some(600));
        assert!(s.device_lost);
        assert_eq!(s.gpu_errors, 3);
        assert_eq!(s.reports, 3);
    }

    #[test]
    fn the_sample_buffer_is_bounded_and_hostile_numbers_are_ignored() {
        let tap = RunTap::new();
        for i in 0..(MAX_SAMPLES + 50) {
            tap.record(&progress("stress", vec![("fps", 60.0 + (i % 3) as f64), ("frame_ms", 16.0)]));
        }
        tap.record(&progress("stress", vec![("fps", f64::NAN), ("frame_ms", f64::INFINITY), ("frames", -4.0)]));
        let s = tap.snapshot();
        assert_eq!(s.samples.len(), MAX_SAMPLES);
        assert!(s.frames.is_none());
    }
}
