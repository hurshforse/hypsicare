//! Running a GPU test on its own thread.
//!
//! The application must never block its UI thread on a benchmark, stress run, integrity pass, VRAM test
//! or compute test. [`spawn_test`] moves any [`DiagnosticTest`] onto a dedicated, named thread, hands
//! back a [`TestJob`] with a [`CancelToken`], and delivers progress, mismatches and error totals through
//! the [`TestSink`] the caller supplies (the sink is called from the worker thread).
//!
//! A panic inside the test is caught and reported as a `Failed` verdict; it never unwinds into the caller.

use crate::error::GpuError;
use hypsicare_core::{CancelToken, DiagnosticTest, TestResult, TestRunId, TestSink, Timestamp, Verdict};
use std::sync::Arc;
use std::thread::JoinHandle;

/// A running (or finished) test on its dedicated thread.
#[derive(Debug)]
pub struct TestJob {
    cancel: CancelToken,
    handle: Option<JoinHandle<TestResult>>,
    spec: hypsicare_core::TestSpec,
}

/// Starts `test` on a new thread named `hypsicare-gpu-test` and reports through `sink`.
///
/// # Errors
/// [`GpuError::Io`] when the operating system refuses to create the thread.
pub fn spawn_test<T>(mut test: T, sink: Arc<dyn TestSink>) -> Result<TestJob, GpuError>
where
    T: DiagnosticTest + 'static,
{
    let cancel = CancelToken::new();
    let worker_cancel = cancel.clone();
    let spec = test.spec().clone();
    let panic_spec = spec.clone();
    let handle = std::thread::Builder::new()
        .name("hypsicare-gpu-test".into())
        .spawn(move || {
            let started = Timestamp::now();
            let ran =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test.run(&worker_cancel, sink.as_ref())));
            ran.unwrap_or_else(|payload| {
                let what = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                TestResult::with_verdict(
                    TestRunId::generate(),
                    panic_spec,
                    started,
                    Timestamp::now(),
                    Verdict::Failed { reason: format!("test thread panicked: {what}") },
                )
            })
        })
        .map_err(|e| GpuError::Io(format!("cannot start the test thread: {e}")))?;
    Ok(TestJob { cancel, handle: Some(handle), spec })
}

impl TestJob {
    /// The spec the job runs.
    #[must_use]
    pub fn spec(&self) -> &hypsicare_core::TestSpec {
        &self.spec
    }

    /// A clone of the job's cancel token (cancelling it is the same as [`TestJob::cancel`]).
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Asks the test to stop. Returns at once; the test ends at its next poll (well under a second) and
    /// [`TestJob::join`] then yields an `Interrupted` result that keeps the partial scores.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// `true` once the thread has produced its result (so [`TestJob::join`] will not block).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Waits for the result.
    #[must_use]
    pub fn join(mut self) -> TestResult {
        let started = Timestamp::now();
        let spec = self.spec.clone();
        match self.handle.take().map(JoinHandle::join) {
            Some(Ok(result)) => result,
            _ => TestResult::with_verdict(
                TestRunId::generate(),
                spec,
                started,
                Timestamp::now(),
                Verdict::Failed { reason: "test thread ended without a result".into() },
            ),
        }
    }
}

impl Drop for TestJob {
    /// Dropping a job that was not joined cancels it, so no GPU work outlives its owner unnoticed.
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.cancel.cancel();
        }
    }
}
