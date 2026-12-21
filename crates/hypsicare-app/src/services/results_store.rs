//! The saved test results: one small session per finished test under `<data>/results/`, written whether or
//! not a recording is running, so the Results view shows every test ever finished on this machine.
//!
//! A saved result is a regular session (the same store format as a recording) holding the `TestStarted`
//! and `TestFinished` records of one run and a clean end. That keeps one reader (`hypsicare-analyze`) for
//! recordings and saved results alike, and makes a baseline mark an ordinary annotation event
//! (`baseline: <label>`) in that session.
//!
//! A run is saved once: its session id is derived from its start time and its run id, and a run whose
//! session exists already is left alone.

use hypsicare_core::{
    BootId, CancelToken, EndReason, Event, EventOrigin, EventSource, HostIdent, Missing, Paths, Record, RecorderConfig,
    SessionId, Severity, SysRoot, TestResult, TestRunId, Timestamp,
};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use std::path::Path;

/// The all-zero boot id written when the kernel's boot id cannot be read: the writer needs one, and a
/// result that was saved without it says nothing about which boot it ran on.
const UNKNOWN_BOOT: &str = "00000000000000000000000000000000";

/// The store of saved results.
#[derive(Debug, Clone)]
pub struct ResultsStore {
    store: Store,
}

/// The store directory `<data>/results/` as a [`Store`].
#[must_use]
pub fn store_of(paths: &Paths) -> Store {
    Store::at(paths.results_dir())
}

/// The session id a result is saved under: its start time and 32 bits of its run id's hash.
#[must_use]
pub fn session_for(run: &TestRunId, started_ms: i64) -> SessionId {
    // FNV-1a: stable across runs and platforms (`DefaultHasher` is not).
    let mut h: u32 = 0x811c_9dc5;
    for b in run.0.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    SessionId::new(started_ms, h)
}

fn store_err(e: impl std::fmt::Display) -> Missing {
    Missing::error(e.to_string())
}

fn config() -> WriterConfig {
    // a few records: no periodic checkpoint is needed, and every append is flushed when the session ends
    WriterConfig { reopen_ended: true, ..WriterConfig::default() }
}

fn boot_id() -> BootId {
    BootId::read(&SysRoot::real()).value().cloned().unwrap_or_else(|| BootId(UNKNOWN_BOOT.into()))
}

impl ResultsStore {
    /// The saved results under `paths`.
    #[must_use]
    pub fn new(paths: &Paths) -> Self {
        Self { store: store_of(paths) }
    }

    /// The saved results in `dir` (tests).
    #[must_use]
    pub fn at(dir: impl AsRef<Path>) -> Self {
        Self { store: Store::at(dir.as_ref()) }
    }

    /// The underlying store.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Saves one finished test. A run that is saved already is left as it is.
    ///
    /// # Errors
    /// The session could not be written; nothing partial is left that a reader would take for a result.
    pub fn save(&self, result: &TestResult) -> Result<SessionId, Missing> {
        let id = session_for(&result.run, result.started.wall_ms);
        if self.store.session_info(&id).is_ok() {
            return Ok(id);
        }
        let mut w = SessionWriter::create(
            &self.store,
            NewSession {
                session: Some(id.clone()),
                boot_id: boot_id(),
                ts: result.started,
                app_version: env!("CARGO_PKG_VERSION").into(),
                host: HostIdent::detect(&SysRoot::real()),
                recorder_config: RecorderConfig::default(),
            },
            config(),
        )
        .map_err(store_err)?;
        w.append(&Record::TestStarted { run: result.run.clone(), spec: result.spec.clone(), ts: result.started })
            .map_err(store_err)?;
        w.append(&Record::TestFinished(result.clone())).map_err(store_err)?;
        w.append(&Record::SessionEnd { ts: result.ended, reason: EndReason::CleanStop }).map_err(store_err)?;
        drop(w);
        Ok(id)
    }

    /// The session a saved result lives in: the derived id when `started_ms` is known, else a search.
    ///
    /// # Errors
    /// The store could not be read.
    pub fn find(
        &self,
        run: &TestRunId,
        started_ms: Option<i64>,
        cancel: &CancelToken,
    ) -> Result<Option<SessionId>, Missing> {
        if let Some(ms) = started_ms {
            let id = session_for(run, ms);
            if self.store.session_info(&id).is_ok() {
                return Ok(Some(id));
            }
        }
        let q = hypsicare_analyze::Query::new(&self.store, hypsicare_analyze::Scope::All).with_cancel(cancel.clone());
        for s in q.list_sessions().map_err(store_err)? {
            if cancel.is_cancelled() {
                return Err(Missing::error("cancelled"));
            }
            let Ok(t) = q.session(&s.id).and_then(|sq| sq.tests()) else { continue };
            if t.tests.iter().any(|e| &e.run == run) {
                return Ok(Some(s.id));
            }
        }
        Ok(None)
    }
}

/// Adds the note `baseline: <label>` to the (ended) session `session` of `store`: the mark
/// `hypsicare_analyze::compare::baseline_marks` reads.
///
/// # Errors
/// The session is missing, a recorder holds it, or it could not be written.
pub fn mark_baseline_in(store: &Store, session: &SessionId, label: &str, now_ms: i64) -> Result<(), Missing> {
    let boot = boot_id();
    let mut w = SessionWriter::open_append(store, session, boot.clone(), config()).map_err(store_err)?;
    let at = Timestamp::new(now_ms, 0);
    let mut ev = Event::new(
        at,
        Severity::Notice,
        EventSource::Recorder,
        format!("baseline: {label}"),
        EventOrigin::new(hypsicare_core::ANNOTATION_ORIGIN_KIND, format!("baseline-{now_ms}")),
    );
    ev.boot_id = Some(boot);
    ev.component = Some(hypsicare_core::ANNOTATION_COMPONENT.into());
    w.append(&Record::Event(ev)).map_err(store_err)?;
    w.finish(EndReason::CleanStop).map_err(store_err)?;
    Ok(())
}
