//! The recorder daemon as a library: [`Recorder::start`] does everything `hypsicared run` does except
//! signal handling and argument parsing.

use crate::clock::{Clock, GapConfig, SystemClock};
use crate::collectors::{CollectorFactory, default_factory};
use crate::config::{ConfigPatch, Settings, validate_recorder_config};
use crate::error::{ControlError, ErrorCode, RecorderError};
use crate::inventory::{InventoryProvider, SystemInventory};
use crate::ipc::{Handler, IpcLimits, IpcServer, IpcStats};
use crate::lock::InstanceLock;
use crate::proto::{ConfigReport, Request, Response};
use crate::session::{Env, EventSourceSpec, Session};
use crate::status::{
    DaemonState, InventoryStatus, OverheadStatus, PreviousSession, QueueStatus, SessionStatus, Status,
};
use crate::writer::{WriterMsg, recorder_event};
use hypsicare_core::{
    BootId, CancelToken, CommandRunner, EndReason, Event, Paths, Reading, RealCommandRunner, Record, RecorderConfig,
    SessionId, Severity, SysRoot, Timestamp,
};
use hypsicare_store::{RetentionPolicy, SessionState, Store};
use hypsicare_sysmgmt::services::{ServiceManager, service_manager_for};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Largest annotation text kept (bytes).
pub const MAX_ANNOTATION_BYTES: usize = 8 * 1024;

/// Where service states come from.
#[derive(Clone)]
pub enum ServiceSpec {
    /// The init system of this machine (`systemctl` for systemd), read-only.
    System,
    /// No service tracking.
    None,
    /// This manager (tests).
    Custom(Arc<dyn ServiceManager>),
}

/// Where inventory snapshots come from.
#[derive(Clone)]
pub enum InventorySpec {
    /// `hypsicare-inventory` over the configured root and command runner.
    System,
    /// No inventory snapshots.
    None,
    /// This provider (tests).
    Custom(Arc<dyn InventoryProvider>),
}

/// Everything [`Recorder::start`] needs. Every source of data is injectable.
#[derive(Clone)]
pub struct RecorderOptions {
    /// Where data, sockets and logs live. The library never reads `HYPSICARE_HOME` itself.
    pub paths: Paths,
    /// Initial settings.
    pub settings: Settings,
    /// Start a session immediately (the daemon's normal behaviour).
    pub start_recording: bool,
    /// Root of `/proc`, `/sys`, `/etc`, `/dev` (a fixture tree in tests).
    pub sys_root: SysRoot,
    /// How external tools run.
    pub runner: Arc<dyn CommandRunner>,
    /// Use this store instead of the default one under `paths` (fault injection in tests).
    pub store: Option<Store>,
    /// The clocks.
    pub clock: Arc<dyn Clock>,
    /// Builds collectors.
    pub collector_factory: CollectorFactory,
    /// Event sources.
    pub event_sources: EventSourceSpec,
    /// How often event sources are polled.
    pub event_poll: Duration,
    /// Service tracking.
    pub services: ServiceSpec,
    /// Inventory snapshots.
    pub inventory: InventorySpec,
    /// Control socket limits.
    pub ipc: IpcLimits,
    /// Suspend and stall detection thresholds.
    pub gap: GapConfig,
    /// Version string written into `SessionStart`.
    pub app_version: String,
    /// Rotate to a new segment file at this size; `None` keeps the store's default (16 MiB). Tests lower it so
    /// that rotation and the retention that runs at every rotation happen within a second.
    pub segment_bytes: Option<u64>,
    /// Timing of the retention housekeeping.
    pub housekeeping: HousekeepingTiming,
}

/// When the housekeeping thread sweeps old sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HousekeepingTiming {
    /// First sweep after the recorder started.
    pub first_sweep: Duration,
    /// How often the thread looks at whether the writer hit the whole-store cap.
    pub cap_check: Duration,
    /// Smallest time between two sweeps caused by the writer reporting the cap.
    pub cap_sweep_min_gap: Duration,
}

impl Default for HousekeepingTiming {
    fn default() -> Self {
        Self {
            first_sweep: Duration::from_secs(2),
            cap_check: Duration::from_secs(2),
            cap_sweep_min_gap: Duration::from_secs(5),
        }
    }
}

impl RecorderOptions {
    /// Production defaults: the real machine, journald and kmsg, systemd services, real inventory.
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            settings: Settings::default(),
            start_recording: true,
            sys_root: SysRoot::real(),
            runner: Arc::new(RealCommandRunner),
            store: None,
            clock: Arc::new(SystemClock),
            collector_factory: default_factory(),
            event_sources: EventSourceSpec::System,
            event_poll: Duration::from_secs(2),
            services: ServiceSpec::System,
            inventory: InventorySpec::System,
            ipc: IpcLimits::default(),
            gap: GapConfig::default(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            segment_bytes: None,
            housekeeping: HousekeepingTiming::default(),
        }
    }

    /// Switches off everything that touches the machine beyond the collectors: no journal or kmsg, no
    /// service polling, no inventory. Used by tests and `--no-events`-style smoke runs.
    #[must_use]
    pub fn hermetic(mut self) -> Self {
        self.event_sources = EventSourceSpec::None;
        self.services = ServiceSpec::None;
        self.inventory = InventorySpec::None;
        self
    }
}

#[derive(Debug, Default)]
struct Shutdown {
    reason: Mutex<Option<EndReason>>,
}

impl Shutdown {
    fn request(&self, reason: EndReason) {
        let mut r = self.reason.lock();
        if r.is_none() {
            *r = Some(reason);
        }
    }
    fn get(&self) -> Option<EndReason> {
        *self.reason.lock()
    }
}

struct Current {
    live: Arc<crate::live::SessionLive>,
    emitter: crate::live::Emitter,
}

struct Inner {
    env: Env,
    paths: Paths,
    settings: Mutex<Settings>,
    session: Mutex<Option<Session>>,
    current: Mutex<Option<Arc<Current>>>,
    shutdown: Shutdown,
    cancel: CancelToken,
    started: Timestamp,
    timing: HousekeepingTiming,
    previous: Option<PreviousSession>,
    notes: Mutex<Vec<String>>,
    annotations: AtomicU64,
    kick: crossbeam_channel::Sender<()>,
}

/// What a finished recorder reports.
#[derive(Debug, Clone, PartialEq)]
pub struct ShutdownReport {
    /// The session that was open, if any.
    pub session: Option<SessionId>,
    /// Why it ended.
    pub reason: EndReason,
    /// `true` if `SessionEnd` reached the disk.
    pub session_end_written: bool,
    /// Problems during shutdown.
    pub problems: Vec<String>,
}

/// A running recorder. Dropping it stops it (as a clean stop).
pub struct Recorder {
    inner: Arc<Inner>,
    ipc: Option<IpcServer>,
    housekeeping: Option<JoinHandle<()>>,
    lock: Option<InstanceLock>,
    stopped: bool,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").field("socket", &self.inner.paths.recorder_socket()).finish_non_exhaustive()
    }
}

/// The policy retention sweeps apply.
///
/// The store's size cap counts the session being written too, so trimming old sessions down to exactly the
/// cap would leave the next session no room and it would start degraded. Old sessions are therefore trimmed
/// to the cap minus room for one session (the per-session cap, at most half of the total).
fn retention_policy(s: &Settings) -> RetentionPolicy {
    let max_total_bytes = s.recorder.max_total_bytes.map(|cap| {
        let room = s.recorder.max_session_bytes.unwrap_or(cap).min(cap / 2);
        cap.saturating_sub(room)
    });
    RetentionPolicy {
        max_age: s.recorder.retention_days.map(|d| Duration::from_secs(u64::from(d) * 86_400)),
        max_total_bytes,
        keep_latest_unterminated: true,
    }
}

fn detect_previous(store: &Store, root: &SysRoot, cancel: &CancelToken) -> Option<PreviousSession> {
    let list = store.list_sessions_with(cancel).ok()?;
    let key = |i: &hypsicare_store::SessionInfo| (i.last_record.map(|t| t.wall_ms), i.start_ms, i.id.clone());
    let mut unterminated: Vec<_> = list.iter().filter(|i| i.state() == SessionState::Unterminated).collect();
    unterminated.sort_by_key(|i| key(i));
    // Only the session that ran right before this start is "the previous session". An old unterminated one
    // followed by clean sessions was already superseded; it stays in `unterminated_total`.
    let newest_overall = list.iter().max_by_key(|i| key(i))?;
    let newest = unterminated.last().copied().filter(|n| n.id == newest_overall.id)?;
    let now_boot = BootId::read(root);
    let same_boot = match (&now_boot, newest.boot_ids.last()) {
        (Reading::Value(now), Some(then)) => Reading::Value(now == then),
        (Reading::Unavailable(m), _) => Reading::Unavailable(m.clone()),
        (_, None) => Reading::not_sampled(),
    };
    let total = u32::try_from(unterminated.len()).unwrap_or(u32::MAX);
    Some(PreviousSession {
        id: newest.id.clone(),
        last_record_ms: newest.last_record.map_or_else(Reading::not_sampled, |t| Reading::Value(t.wall_ms)),
        last_sample_ms: newest.last_sample.map_or_else(Reading::not_sampled, |t| Reading::Value(t.wall_ms)),
        boot_ids: newest.boot_ids.clone(),
        same_boot,
        unterminated_total: total,
        note: "This session has no end marker. That alone does not show that the system crashed: the recorder may have been killed, the power may have been cut, or the machine may have been switched off while recording. Look at the last recorded samples and events before drawing a conclusion.".into(),
    })
}

impl Recorder {
    /// Starts the recorder: takes the single-instance lock, opens the store, notes an unterminated previous
    /// session, binds the control socket and (unless `start_recording` is off) starts a new session.
    ///
    /// # Errors
    /// [`RecorderError::AlreadyRunning`] when another recorder holds the lock; other [`RecorderError`]s for
    /// directories, the store, the socket or an invalid configuration.
    pub fn start(opts: RecorderOptions) -> Result<Self, RecorderError> {
        opts.settings.validate().map_err(RecorderError::Config)?;
        opts.paths.ensure_dirs()?;
        let lock = InstanceLock::acquire(&opts.paths.recorder_lock())?;
        let store = opts.store.clone().unwrap_or_else(|| Store::new(&opts.paths));
        let cancel = CancelToken::new();
        let previous = detect_previous(&store, &opts.sys_root, &cancel);
        let services: Option<Arc<dyn ServiceManager>> = match &opts.services {
            ServiceSpec::None => None,
            ServiceSpec::Custom(m) => Some(Arc::clone(m)),
            ServiceSpec::System => Some(Arc::from(service_manager_for(&opts.sys_root, Arc::clone(&opts.runner)))),
        };
        let inventory: Option<Arc<dyn InventoryProvider>> = match &opts.inventory {
            InventorySpec::None => None,
            InventorySpec::Custom(p) => Some(Arc::clone(p)),
            InventorySpec::System => {
                Some(Arc::new(SystemInventory::new(opts.sys_root.clone(), Arc::clone(&opts.runner))))
            }
        };
        let env = Env {
            store: store.clone(),
            root: opts.sys_root.clone(),
            runner: Arc::clone(&opts.runner),
            clock: Arc::clone(&opts.clock),
            factory: Arc::clone(&opts.collector_factory),
            event_sources: opts.event_sources.clone(),
            event_poll: opts.event_poll,
            services,
            inventory,
            gap_cfg: opts.gap,
            app_version: opts.app_version.clone(),
            segment_bytes: opts.segment_bytes,
        };
        let (kick, kick_rx) = crossbeam_channel::bounded::<()>(1);
        let inner = Arc::new(Inner {
            env,
            paths: opts.paths.clone(),
            settings: Mutex::new(opts.settings.clone()),
            session: Mutex::new(None),
            current: Mutex::new(None),
            shutdown: Shutdown::default(),
            cancel: cancel.clone(),
            started: opts.clock.read().ts,
            timing: opts.housekeeping,
            previous,
            notes: Mutex::new(Vec::new()),
            annotations: AtomicU64::new(0),
            kick,
        });
        let housekeeping = {
            let inner = Arc::clone(&inner);
            std::thread::Builder::new()
                .name("hyp-housekeeping".into())
                .spawn(move || housekeeping(&inner, &kick_rx))
                .map_err(|e| RecorderError::io("cannot start the housekeeping thread", e))?
        };
        let handler: Arc<dyn Handler> = Arc::new(ControlHandler { inner: Arc::clone(&inner) });
        let ipc = IpcServer::bind(&opts.paths.recorder_socket(), opts.ipc, handler, &cancel)?;
        let mut rec =
            Self { inner, ipc: Some(ipc), housekeeping: Some(housekeeping), lock: Some(lock), stopped: false };
        if opts.start_recording
            && let Err(e) = rec.inner.start_session(None)
        {
            rec.stop_with(EndReason::CleanStop);
            return Err(RecorderError::Config(e.message));
        }
        Ok(rec)
    }

    /// Handles a control request in-process (the same code the socket server runs).
    #[must_use]
    pub fn dispatch(&self, req: Request) -> Response {
        self.inner.handle(req)
    }

    /// Current status (what `Status` answers).
    #[must_use]
    pub fn status(&self) -> Status {
        self.inner.status()
    }

    /// Control socket counters.
    #[must_use]
    pub fn ipc_stats(&self) -> IpcStats {
        self.ipc.as_ref().map(IpcServer::stats).unwrap_or_default()
    }

    /// Asks the recorder to end; [`Recorder::run`] (or [`Recorder::wait`]) then returns. The first
    /// request's reason wins.
    pub fn request_shutdown(&self, reason: EndReason) {
        self.inner.shutdown.request(reason);
    }

    /// `true` once a shutdown was requested (by a signal, `Shutdown`, or [`Recorder::request_shutdown`]).
    #[must_use]
    pub fn shutdown_requested(&self) -> Option<EndReason> {
        self.inner.shutdown.get()
    }

    /// Blocks until a shutdown is requested.
    pub fn wait(&self) -> EndReason {
        loop {
            if let Some(r) = self.inner.shutdown.get() {
                return r;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Blocks until a shutdown is requested, then stops with that reason.
    #[must_use]
    pub fn run(mut self) -> ShutdownReport {
        let reason = self.wait();
        self.stop_with(reason)
    }

    /// Ends the session with `reason`, stops the socket and releases the lock.
    #[must_use]
    pub fn stop(mut self, reason: EndReason) -> ShutdownReport {
        self.stop_with(reason)
    }

    fn stop_with(&mut self, reason: EndReason) -> ShutdownReport {
        self.stopped = true;
        let report = self.inner.stop_session_for_exit(reason);
        self.inner.cancel.cancel();
        if let Some(mut ipc) = self.ipc.take() {
            ipc.stop();
        }
        if let Some(h) = self.housekeeping.take() {
            let _ = h.join();
        }
        self.lock.take();
        report
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.stop_with(EndReason::CleanStop);
        }
    }
}

/// Longest time between retention sweeps when only an age limit is set.
const SWEEP_PERIOD_AGE: Duration = Duration::from_secs(300);
/// Longest time between retention sweeps when a size cap is set.
const SWEEP_PERIOD_CAP: Duration = Duration::from_secs(60);

/// Applies the retention policy once. Returns `true` if a policy exists.
fn sweep(inner: &Inner) -> bool {
    let policy = retention_policy(&inner.settings.lock());
    sweep_with(inner, &policy)
}

/// Applies `policy` once. Returns `true` if the policy limits anything.
fn sweep_with(inner: &Inner, policy: &RetentionPolicy) -> bool {
    if policy.max_age.is_none() && policy.max_total_bytes.is_none() {
        return false;
    }
    match inner.env.store.retention_sweep(policy, &inner.cancel) {
        Ok(r) if !r.removed.is_empty() => {
            tracing::info!(
                removed = r.removed.len(),
                freed = r.bytes_before.saturating_sub(r.bytes_after),
                "retention sweep removed sessions"
            );
        }
        Ok(r) if r.over_budget => {
            tracing::warn!(
                "retention could not bring the store under its size cap (the remaining sessions are protected)"
            );
        }
        Ok(_) => {}
        // the recorder is stopping: the sweep was interrupted on purpose, which is no failure
        Err(hypsicare_store::StoreError::Cancelled(_)) => tracing::debug!("retention sweep interrupted by shutdown"),
        Err(e) => tracing::warn!(error = %e, "retention sweep failed"),
    }
    true
}

/// `true` while the open session's writer is degraded because the whole store reached its byte cap.
fn writer_hit_store_cap(inner: &Inner) -> bool {
    let Some(cur) = inner.current.lock().clone() else { return false };
    let mode = cur.live.writer.lock().mode;
    matches!(
        mode,
        hypsicare_store::WriterMode::EventsOnly(hypsicare_store::DegradeReason::GlobalCap)
            | hypsicare_store::WriterMode::Stopped(hypsicare_store::DegradeReason::GlobalCap)
    )
}

/// Retention: at start (soon after), whenever a session starts or ends or the caps change (a kick), every
/// minute while a size cap is set (every five minutes for an age limit alone), and as soon as the writer says
/// the whole store is full, because by then deleting old sessions is the only way to record again.
fn housekeeping(inner: &Inner, kick: &crossbeam_channel::Receiver<()>) {
    let t = inner.timing;
    let mut next = Instant::now() + t.first_sweep;
    let mut next_cap_check = Instant::now() + t.cap_check;
    let mut last_sweep = Instant::now().checked_sub(t.cap_sweep_min_gap).unwrap_or_else(Instant::now);
    loop {
        if inner.cancel.is_cancelled() {
            return;
        }
        let kicked = kick.recv_timeout(Duration::from_millis(100)).is_ok();
        let now = Instant::now();
        let mut due = kicked || now >= next;
        if !due && now >= next_cap_check {
            next_cap_check = now + t.cap_check;
            due = now.duration_since(last_sweep) >= t.cap_sweep_min_gap && writer_hit_store_cap(inner);
        }
        if !due {
            continue;
        }
        let has_policy = sweep(inner);
        last_sweep = Instant::now();
        let period =
            if inner.settings.lock().recorder.max_total_bytes.is_some() { SWEEP_PERIOD_CAP } else { SWEEP_PERIOD_AGE };
        next = last_sweep + if has_policy { period } else { SWEEP_PERIOD_AGE };
    }
}

fn err(code: ErrorCode, msg: impl Into<String>) -> ControlError {
    ControlError::new(code, msg)
}

impl Inner {
    /// Starts a session. Lock order everywhere: `session` first, `settings` second, and `settings` is never
    /// held while waiting for anything else. `config`, when given, replaces the recorder settings and is
    /// stored only if the session really starts.
    fn start_session(&self, config: Option<RecorderConfig>) -> Result<SessionId, ControlError> {
        let mut slot = self.session.lock();
        if slot.is_some() {
            return Err(err(
                ErrorCode::AlreadyRecording,
                "a session is already being recorded; use SetConfig to change it",
            ));
        }
        if self.shutdown.get().is_some() {
            return Err(err(ErrorCode::ShuttingDown, "the recorder is shutting down"));
        }
        let settings = {
            let current = self.settings.lock();
            match &config {
                Some(c) => {
                    let mut next = current.clone();
                    next.recorder = c.clone();
                    next.validate().map_err(|m| err(ErrorCode::InvalidConfig, m))?;
                    next
                }
                None => current.clone(),
            }
        };
        // Make room first: a session that starts on a full store would begin degraded.
        sweep_with(self, &retention_policy(&settings));
        let session = Session::start(&self.env, &settings, &self.cancel)
            .map_err(|e| err(ErrorCode::Internal, format!("cannot start a session: {e}")))?;
        let id = session.live.id.clone();
        *self.current.lock() =
            Some(Arc::new(Current { live: Arc::clone(&session.live), emitter: session.emitter.clone() }));
        if config.is_some() {
            *self.settings.lock() = settings;
        }
        *slot = Some(session);
        Ok(id)
    }

    fn stop_session(&self, reason: EndReason) -> Result<(SessionId, bool), ControlError> {
        let mut slot = self.session.lock();
        let Some(mut session) = slot.take() else {
            return Err(err(ErrorCode::NotRecording, "no session is open"));
        };
        // New TestRecord/Annotate requests are refused from here on; queued ones are still written.
        *self.current.lock() = None;
        let id = session.live.id.clone();
        let stopped = session.stop(reason);
        let _ = self.kick.try_send(());
        match stopped {
            Ok(r) => Ok((id, r.session_end_written)),
            Err(e) => Err(err(ErrorCode::Internal, format!("session {} ended with a problem: {e}", id.as_str()))),
        }
    }

    fn stop_session_for_exit(&self, reason: EndReason) -> ShutdownReport {
        let reason = self.shutdown.get().unwrap_or(reason);
        self.shutdown.request(reason);
        let mut problems = Vec::new();
        let id = self.session.lock().as_ref().map(|s| s.live.id.clone());
        let mut end_written = false;
        match self.stop_session(reason) {
            Ok((_, w)) => end_written = w,
            Err(e) if e.code == ErrorCode::NotRecording => {}
            Err(e) => problems.push(e.message),
        }
        ShutdownReport { session: id, reason, session_end_written: end_written, problems }
    }

    fn status(&self) -> Status {
        let settings = self.settings.lock().clone();
        let cur = self.current.lock().clone();
        let state = if self.shutdown.get().is_some() {
            DaemonState::ShuttingDown
        } else if cur.is_some() {
            DaemonState::Recording
        } else {
            DaemonState::Idle
        };
        let mut notes = self.notes.lock().clone();
        let proc_now = {
            // Without a session there is no writer measuring the process; say so rather than guess.
            let mut m = crate::selfmeter::ProcessMeter::new();
            m.sample()
        };
        let mut overhead = OverheadStatus {
            cpu_percent: Reading::not_sampled(),
            cpu_seconds_total: proc_now.cpu_seconds_total,
            rss_bytes: proc_now.rss_bytes,
            bytes_per_sec: Reading::not_sampled(),
            records_per_sec: Reading::not_sampled(),
            write_latency_p99_ms: Reading::not_sampled(),
            last_fsync_ms: Reading::not_sampled(),
        };
        let mut queue = None;
        let (mut session, mut collectors, mut event_sources, mut unavailable) =
            (None, Vec::new(), Vec::new(), Vec::new());
        let mut inventory = InventoryStatus { snapshots: 0, last: Reading::not_sampled(), last_error: None };
        if let Some(c) = &cur {
            let live = &c.live;
            let w = live.writer.lock().clone();
            let o = w.overhead.clone();
            overhead =
                OverheadStatus { cpu_seconds_total: overhead.cpu_seconds_total, rss_bytes: overhead.rss_bytes, ..o };
            // The sender is taken at stop; the queue is then gone and its depth is unknown, not zero.
            let (depth, capacity, lagged_sends) = match live.tx_stats.lock().as_ref() {
                Some(tx) => {
                    let q = tx.stats();
                    (Reading::Value(q.len as u64), Reading::Value(q.capacity as u64), Reading::Value(q.lagged_sends))
                }
                None => (Reading::not_sampled(), Reading::not_sampled(), Reading::not_sampled()),
            };
            queue = Some(QueueStatus {
                depth,
                capacity,
                lagged_sends,
                collector_lagged_sends: live.collector_lagged.load(Ordering::Relaxed),
                events_suppressed: live.suppressed.load(Ordering::Relaxed),
                records_lost: live.lost.load(Ordering::Relaxed),
            });
            let stats = w.stats.clone();
            session = Some(SessionStatus {
                id: live.id.clone(),
                started: live.started,
                boot_id: live.boot_id.clone(),
                writer_mode: w.mode,
                session_bytes: stats.as_ref().map_or_else(Reading::not_sampled, |s| Reading::Value(s.session_bytes)),
                checkpoints: stats.as_ref().map_or_else(Reading::not_sampled, |s| Reading::Value(s.checkpoints)),
                last_checkpoint: w.last_checkpoint.clone(),
                last_sample: w.last_sample.clone(),
                records_by_kind: w.by_kind.iter().map(|(k, v)| ((*k).to_string(), *v)).collect(),
                records_dropped: stats
                    .as_ref()
                    .map_or_else(Reading::not_sampled, |s| Reading::Value(s.records_dropped)),
                records_buffered: stats
                    .as_ref()
                    .map_or_else(Reading::not_sampled, |s| Reading::Value(s.records_buffered)),
                gaps_recorded: live.gaps.load(Ordering::Relaxed),
                degradations: w.degradations.clone(),
            });
            collectors.clone_from(&live.collectors.lock());
            event_sources = live.event_sources.lock().iter().map(|s| s.lock().clone()).collect();
            unavailable.clone_from(&live.collectors_unavailable.lock());
            inventory = live.inventory.lock().clone();
            notes.extend(live.notes.lock().iter().cloned());
            if let Some(e) = &w.last_append_error {
                notes.push(format!("last record that could not be written ({} in total): {e}", w.append_errors));
            }
        }
        Status {
            version: self.env.app_version.clone(),
            pid: std::process::id(),
            started: self.started,
            state,
            settings,
            session,
            previous_session: self.previous.clone(),
            overhead,
            queue,
            collectors,
            event_sources,
            inventory,
            collectors_unavailable: unavailable,
            notes,
        }
    }

    fn set_config(&self, patch: &ConfigPatch) -> Result<ConfigReport, ControlError> {
        // Lock order: `session`, then `settings`; `settings` is not held while the session reconfigures.
        let mut slot = self.session.lock();
        let before = self.settings.lock().clone();
        let mut snapshot = before.clone();
        let changed = patch.apply(&mut snapshot).map_err(|m| err(ErrorCode::InvalidConfig, m))?;
        let report = match slot.as_mut() {
            Some(s) => {
                let (applied, deferred) = s.reconfigure(&changed, &before, &mut snapshot);
                ConfigReport { applied, deferred }
            }
            None => ConfigReport {
                applied: Vec::new(),
                deferred: changed
                    .iter()
                    .map(|c| format!("{c}: no session is open; stored for the next session"))
                    .collect(),
            },
        };
        *self.settings.lock() = snapshot;
        if changed.iter().any(|c| matches!(*c, "max_total_bytes" | "retention_days")) {
            let _ = self.kick.try_send(());
        }
        Ok(report)
    }

    fn forward_test_record(&self, rec: Record) -> Result<Response, ControlError> {
        if !matches!(
            rec,
            Record::TestStarted { .. }
                | Record::TestProgress(_)
                | Record::TestMismatch { .. }
                | Record::TestFinished(_)
        ) {
            return Err(err(
                ErrorCode::Forbidden,
                format!("only test records are accepted from clients, not `{}`", rec.kind_name()),
            ));
        }
        let Some(cur) = self.current.lock().clone() else {
            return Err(err(
                ErrorCode::NotRecording,
                "the recorder has no open session; the test record was not stored",
            ));
        };
        match cur.emitter.send_within(WriterMsg::Record(rec), Duration::from_secs(2)) {
            Ok(()) => Ok(Response::Ok { message: "queued".into() }),
            Err(_) => Err(err(ErrorCode::Busy, "the recorder's queue is full; the test record was not stored")),
        }
    }

    fn annotate(&self, text: &str) -> Result<Response, ControlError> {
        let Some(cur) = self.current.lock().clone() else {
            return Err(err(
                ErrorCode::NotRecording,
                "the recorder has no open session; the annotation was not stored",
            ));
        };
        let mut text = text.to_string();
        if text.len() > MAX_ANNOTATION_BYTES {
            let mut cut = MAX_ANNOTATION_BYTES;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
            text.push_str(" [truncated]");
        }
        // Annotations are control-plane traffic: they may never use up the room that metrics need. They are
        // refused (visibly, with `Busy`) once the session has used `ANNOTATION_BUDGET_FILL` of a byte cap,
        // and they never wait in the writer queue (see `Emitter::try_send_control`).
        if !cur.live.annotations_open.load(Ordering::Relaxed) {
            cur.live.annotations_refused.fetch_add(1, Ordering::Relaxed);
            return Err(err(
                ErrorCode::Busy,
                "this session's annotation budget is used up (annotations may fill at most three quarters of a byte cap, so that metrics keep being recorded); the annotation was not stored",
            ));
        }
        let n = self.annotations.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = self.env.clock.read().ts;
        let mut e: Event = recorder_event(ts, Severity::Notice, text, &format!("annotation:{n}"));
        // The representation `hypsicare-analyze` recognises (see `Event::is_annotation`).
        e.origin.kind = hypsicare_core::ANNOTATION_ORIGIN_KIND.to_string();
        e.component = Some(hypsicare_core::ANNOTATION_COMPONENT.into());
        match cur.emitter.try_send_control(WriterMsg::Record(Record::Event(e)), crate::session::WRITER_QUEUE) {
            Ok(()) => Ok(Response::Ok { message: "annotation queued".into() }),
            Err(()) => {
                cur.live.annotations_refused.fetch_add(1, Ordering::Relaxed);
                Err(err(ErrorCode::Busy, "the recorder's queue is busy; the annotation was not stored"))
            }
        }
    }

    fn handle(&self, req: Request) -> Response {
        let out: Result<Response, ControlError> = match req {
            Request::Status => Ok(Response::Status(Box::new(self.status()))),
            Request::StartRecording { config } => validate_recorder_config(&config)
                .map_err(|m| err(ErrorCode::InvalidConfig, m))
                .and_then(|()| self.start_session(Some(config)))
                .map(|id| Response::Started { session: id.as_str().to_string() }),
            Request::StopRecording => self.stop_session(EndReason::CleanStop).map(|(id, written)| Response::Ok {
                message: format!(
                    "session {} ended{}",
                    id.as_str(),
                    if written { "" } else { " (the end marker could not be written)" }
                ),
            }),
            Request::SetConfig { patch } => self.set_config(&patch).map(Response::ConfigApplied),
            Request::TestRecord(r) => self.forward_test_record(r),
            Request::Annotate { text } => self.annotate(&text),
            Request::Shutdown => {
                self.shutdown.request(EndReason::CleanStop);
                Ok(Response::Ok { message: "shutting down".into() })
            }
        };
        out.unwrap_or_else(Response::Error)
    }
}

struct ControlHandler {
    inner: Arc<Inner>,
}

impl Handler for ControlHandler {
    fn handle(&self, request: Request) -> Response {
        self.inner.handle(request)
    }
}

/// `true` if systemd reports that the system is shutting down or rebooting (`is-system-running` prints
/// `stopping`). This is a heuristic used only to choose between `EndReason::Shutdown` and
/// `EndReason::Signal` when `SIGTERM` arrives: without systemd it is always `false`.
#[must_use]
pub fn system_is_stopping(runner: &dyn CommandRunner) -> bool {
    let spec =
        hypsicare_core::CommandSpec::new("systemctl", ["is-system-running"]).timeout(Duration::from_millis(1500));
    runner.run(&spec).is_ok_and(|o| o.stdout_lossy().trim() == "stopping")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_core::ScriptedCommandRunner;

    #[test]
    fn retention_leaves_room_for_the_next_session() {
        let mut s = Settings::default();
        s.recorder.max_total_bytes = Some(1000);
        s.recorder.max_session_bytes = Some(100);
        assert_eq!(retention_policy(&s).max_total_bytes, Some(900), "room for one session");
        s.recorder.max_session_bytes = Some(1000);
        assert_eq!(retention_policy(&s).max_total_bytes, Some(500), "at most half is reserved");
        s.recorder.max_session_bytes = None;
        assert_eq!(retention_policy(&s).max_total_bytes, Some(500));
        s.recorder.max_total_bytes = None;
        assert_eq!(retention_policy(&s).max_total_bytes, None, "no cap, no size-based removal");
        s.recorder.retention_days = Some(2);
        assert_eq!(retention_policy(&s).max_age, Some(Duration::from_secs(2 * 86_400)));
        assert!(retention_policy(&s).keep_latest_unterminated);
    }

    #[test]
    fn shutdown_is_recognised_only_when_systemd_says_stopping() {
        let r = ScriptedCommandRunner::new();
        r.exit("systemctl", &["is-system-running"], 1, "stopping\n", "");
        assert!(system_is_stopping(&r));
        let r = ScriptedCommandRunner::new();
        r.exit("systemctl", &["is-system-running"], 0, "running\n", "");
        assert!(!system_is_stopping(&r));
        let r = ScriptedCommandRunner::new();
        r.absent("systemctl");
        assert!(!system_is_stopping(&r));
    }
}
