//! The recorder as the GUI sees it: [`RecorderLink`] and the non-blocking [`RecorderClient`].
//!
//! Three implementations of [`RecorderLink`]:
//!
//! * [`RealRecorder`] talks to the `hypsicared` daemon of `hypsicare-recorder` over its control socket. It
//!   starts the daemon detached when recording is requested and none runs, and survives the daemon
//!   disappearing (every call reports the failure; the next call reconnects).
//! * [`UnreachableRecorder`] is the honest "recorder unreachable" stand-in.
//! * [`FakeRecorder`] is a scriptable stand-in for tests and `--demo`; it never touches a socket or a process.
//!
//! `RecorderLink` methods may block (a socket round trip), so the UI thread never calls them: a poller
//! thread refreshes a cached [`RecorderStatus`] once a second and commands run as jobs.

use super::testctl::TestControl;
use crate::repaint::RepaintGate;
use crossbeam_channel::{Receiver, Sender, TrySendError};
use hypsicare_core::{CancelToken, Missing, Paths, Reading, Record, SessionId};
use hypsicare_recorder::client::{ClientError, DaemonProbe, ReconnectingClient, probe_with_timeout};
use hypsicare_recorder::error::ErrorCode;
use hypsicare_recorder::spawn::{DAEMON_BINARY, SpawnOptions, SpawnOutcome, spawn_detached};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use hypsicare_recorder::config::{CollectorKind, ConfigPatch, Settings as DaemonSettings};
pub use hypsicare_recorder::proto::ConfigReport;
pub use hypsicare_recorder::status::{DaemonState, PreviousSession, Status as DaemonStatus};

/// What the recorder is doing.
#[derive(Debug, Clone, PartialEq)]
pub enum RecorderStatus {
    /// No answer from the recorder (not running, socket missing, protocol error).
    Unreachable {
        /// Why, for the tooltip.
        reason: String,
    },
    /// The recorder runs but is not recording.
    NotRecording,
    /// Recording.
    Recording {
        /// The session being written.
        session: SessionId,
        /// When recording started (unix ms).
        started_ms: i64,
        /// Bytes on disk so far; unavailable when the recorder could not tell.
        bytes: Reading<u64>,
        /// Time of the last checkpoint (unix ms).
        last_saved_ms: Option<i64>,
    },
}

/// Overhead of the recorder, for the status bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecorderOverhead {
    /// CPU use in percent of one core.
    pub cpu_percent: f64,
    /// Bytes written per second.
    pub bytes_per_sec: f64,
}

/// The overhead figures the status bar shows, from the daemon's own status; `None` when either reading is
/// unavailable (the status bar then says nothing rather than a zero).
#[must_use]
pub fn overhead_of(status: &DaemonStatus) -> Option<RecorderOverhead> {
    Some(RecorderOverhead {
        cpu_percent: *status.overhead.cpu_percent.value()?,
        bytes_per_sec: *status.overhead.bytes_per_sec.value()?,
    })
}

/// The connection to the recorder daemon.
pub trait RecorderLink: Send + Sync {
    /// Current status. May block briefly; called by the poller thread only.
    fn status(&self) -> RecorderStatus;
    /// Overhead figures, if the recorder reports them.
    fn overhead(&self) -> Option<RecorderOverhead>;
    /// Starts recording.
    ///
    /// # Errors
    /// The recorder could not be reached or refused.
    fn start_recording(&self) -> Result<(), Missing>;
    /// Stops recording cleanly.
    ///
    /// # Errors
    /// The recorder could not be reached or refused.
    fn stop_recording(&self) -> Result<(), Missing>;
    /// Adds a note to the timeline.
    ///
    /// # Errors
    /// The recorder could not be reached or refused.
    fn annotate(&self, text: &str) -> Result<(), Missing>;

    /// The recorder's full status (settings in force, previous unterminated session, notes, collectors
    /// that could not start), when it answered the last poll. `None` for links without a daemon.
    fn detail(&self) -> Option<DaemonStatus> {
        None
    }

    /// Changes the configuration of the running recorder live and says what took effect at once and what
    /// waits for the next session.
    ///
    /// # Errors
    /// The recorder could not be reached or refused the values.
    fn set_config(&self, _patch: ConfigPatch) -> Result<ConfigReport, Missing> {
        Err(Missing::service_absent("hypsicared"))
    }

    /// Queues a test record (`TestStarted`, `TestProgress`, `TestMismatch`, `TestFinished`) for the
    /// recorder's timeline. Never blocks: a full queue refuses the record and counts it.
    ///
    /// # Errors
    /// The record was not queued (queue full, or the link has no recorder).
    fn test_record(&self, _record: Record) -> Result<(), Missing> {
        Err(Missing::service_absent("hypsicared"))
    }

    /// Counters of the test-record queue (all zero for a link without one).
    fn forward_stats(&self) -> ForwardStats {
        ForwardStats::default()
    }

    /// The error of the newest test record the recorder did not take, if any.
    fn last_forward_error(&self) -> Option<String> {
        None
    }

    /// Where the `hypsicared` binary is (for the start-on-login unit), if it can be found.
    fn daemon_binary(&self) -> Option<PathBuf> {
        None
    }
}

/// The link used when no recorder adapter is available: every status is `Unreachable`.
#[derive(Debug, Clone)]
pub struct UnreachableRecorder {
    reason: String,
}

impl UnreachableRecorder {
    /// A link that reports `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

impl RecorderLink for UnreachableRecorder {
    fn status(&self) -> RecorderStatus {
        RecorderStatus::Unreachable { reason: self.reason.clone() }
    }

    fn overhead(&self) -> Option<RecorderOverhead> {
        None
    }

    fn start_recording(&self) -> Result<(), Missing> {
        Err(Missing::service_absent("hypsicared"))
    }

    fn stop_recording(&self) -> Result<(), Missing> {
        Err(Missing::service_absent("hypsicared"))
    }

    fn annotate(&self, _text: &str) -> Result<(), Missing> {
        Err(Missing::service_absent("hypsicared"))
    }
}

/// A scriptable recorder for tests and `--demo`.
#[derive(Debug)]
pub struct FakeRecorder {
    inner: Mutex<FakeInner>,
}

#[derive(Debug)]
struct FakeInner {
    status: RecorderStatus,
    overhead: Option<RecorderOverhead>,
    calls: Vec<String>,
    progress_records: u64,
    fail_commands: bool,
    detail: Option<DaemonStatus>,
    daemon_binary: Option<PathBuf>,
    forward: (ForwardStats, Option<String>),
}

impl FakeRecorder {
    /// A fake in `status`.
    #[must_use]
    pub fn new(status: RecorderStatus) -> Self {
        Self {
            inner: Mutex::new(FakeInner {
                status,
                overhead: None,
                calls: Vec::new(),
                progress_records: 0,
                fail_commands: false,
                detail: None,
                daemon_binary: Some(PathBuf::from("/usr/bin/hypsicared")),
                forward: (ForwardStats::default(), None),
            }),
        }
    }

    /// A fake that is recording since `started_ms`.
    #[must_use]
    pub fn recording(started_ms: i64) -> Self {
        Self::new(RecorderStatus::Recording {
            session: SessionId::new(started_ms, 0xFA_CE),
            started_ms,
            bytes: Reading::Value(12_400_000),
            last_saved_ms: Some(started_ms),
        })
    }

    /// Sets the status.
    pub fn set_status(&self, s: RecorderStatus) {
        self.inner.lock().status = s;
    }

    /// Sets the test-record queue counters and the last delivery error the link reports.
    pub fn set_forward(&self, stats: ForwardStats, last_error: Option<String>) {
        self.inner.lock().forward = (stats, last_error);
    }

    /// Sets the reported overhead.
    pub fn set_overhead(&self, o: Option<RecorderOverhead>) {
        self.inner.lock().overhead = o;
    }

    /// Sets the full recorder status [`RecorderLink::detail`] reports.
    pub fn set_detail(&self, d: Option<DaemonStatus>) {
        self.inner.lock().detail = d;
    }

    /// Sets the daemon binary [`RecorderLink::daemon_binary`] reports (`None`: not found).
    pub fn set_daemon_binary(&self, p: Option<PathBuf>) {
        self.inner.lock().daemon_binary = p;
    }

    /// Makes start, stop, annotate, set-config and test-record fail.
    pub fn set_fail_commands(&self, fail: bool) {
        self.inner.lock().fail_commands = fail;
    }

    /// The commands received so far (`start`, `stop`, `annotate: text`, `set_config: ...`,
    /// `test_record: kind`).
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.inner.lock().calls.clone()
    }

    /// How many `TestProgress` records were received (they are not in [`FakeRecorder::calls`]).
    #[must_use]
    pub fn progress_records(&self) -> u64 {
        self.inner.lock().progress_records
    }

    fn command(&self, name: &str) -> Result<(), Missing> {
        let mut g = self.inner.lock();
        g.calls.push(name.to_string());
        if g.fail_commands { Err(Missing::error("the fake recorder was told to fail")) } else { Ok(()) }
    }
}

impl RecorderLink for FakeRecorder {
    fn status(&self) -> RecorderStatus {
        self.inner.lock().status.clone()
    }

    fn forward_stats(&self) -> ForwardStats {
        self.inner.lock().forward.0
    }

    fn last_forward_error(&self) -> Option<String> {
        self.inner.lock().forward.1.clone()
    }

    fn overhead(&self) -> Option<RecorderOverhead> {
        self.inner.lock().overhead
    }

    fn start_recording(&self) -> Result<(), Missing> {
        self.command("start")?;
        let now = hypsicare_core::Timestamp::now().wall_ms;
        self.inner.lock().status = RecorderStatus::Recording {
            session: SessionId::new(now, 0xFA_CE),
            started_ms: now,
            bytes: Reading::Value(0),
            last_saved_ms: None,
        };
        Ok(())
    }

    fn stop_recording(&self) -> Result<(), Missing> {
        self.command("stop")?;
        self.inner.lock().status = RecorderStatus::NotRecording;
        Ok(())
    }

    fn annotate(&self, text: &str) -> Result<(), Missing> {
        self.command(&format!("annotate: {text}"))
    }

    fn detail(&self) -> Option<DaemonStatus> {
        self.inner.lock().detail.clone()
    }

    fn set_config(&self, patch: ConfigPatch) -> Result<ConfigReport, Missing> {
        self.command(&format!("set_config: {patch:?}"))?;
        let mut applied = Vec::new();
        if patch.metrics_interval_ms.is_some() {
            applied.push("metrics_interval_ms".to_string());
        }
        if patch.checkpoint_interval_secs.is_some() {
            applied.push("checkpoint_interval_secs".to_string());
        }
        if patch.record_events.is_some() {
            applied.push("record_events".to_string());
        }
        if patch.collectors.is_some() {
            applied.push("collectors".to_string());
        }
        let mut deferred = Vec::new();
        if patch.max_total_bytes.is_some() {
            deferred.push("max_total_bytes: applies from the next session".to_string());
        }
        Ok(ConfigReport { applied, deferred })
    }

    fn test_record(&self, record: Record) -> Result<(), Missing> {
        let kind = match &record {
            Record::TestStarted { .. } => "TestStarted",
            // Progress arrives on every drain of a running test: counted, not logged, so the log of a
            // long `--demo` session stays bounded and the interesting calls stay visible.
            Record::TestProgress(_) => {
                let mut g = self.inner.lock();
                return if g.fail_commands {
                    Err(Missing::error("the fake recorder was told to fail"))
                } else {
                    g.progress_records += 1;
                    Ok(())
                };
            }
            Record::TestMismatch { .. } => "TestMismatch",
            Record::TestFinished(_) => "TestFinished",
            _ => "other",
        };
        self.command(&format!("test_record: {kind}"))
    }

    fn daemon_binary(&self) -> Option<PathBuf> {
        self.inner.lock().daemon_binary.clone()
    }
}

fn event_source(name: &str, unavailable: Option<&str>, recorded: u64) -> hypsicare_recorder::status::EventSourceStatus {
    hypsicare_recorder::status::EventSourceStatus {
        name: name.to_string(),
        following: unavailable.is_none(),
        unavailable: unavailable.map(str::to_string),
        recorded,
        suppressed: 0,
        filtered: 0,
        missed: 0,
    }
}

/// A synthetic [`DaemonStatus`] for `--demo` and tests: a healthy recorder that shows every state a reading or
/// source can be in (unsupported, read failed, not sampled, no permission, tool missing) and a previous
/// session without a clean end.
#[must_use]
pub fn demo_status(now_ms: i64) -> DaemonStatus {
    use hypsicare_core::{Reading, Timestamp};
    use hypsicare_recorder::status::{CollectorStatus, InventoryStatus, OverheadStatus, QueueStatus, SessionStatus};
    let started = now_ms - 5_025_000;
    let settings = DaemonSettings::default();
    DaemonStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: 4242,
        started: Timestamp::new(started - 2_000, 0),
        state: DaemonState::Recording,
        settings,
        session: Some(SessionStatus {
            id: SessionId::new(started, 0xFA_CE),
            started: Timestamp::new(started, 0),
            boot_id: Reading::not_sampled(),
            writer_mode: hypsicare_store::WriterMode::Normal,
            session_bytes: Reading::Value(12_400_000),
            checkpoints: Reading::Value(1_005),
            last_checkpoint: Reading::Value(Timestamp::new(now_ms - 3_000, 0)),
            last_sample: Reading::Value(Timestamp::new(now_ms - 1_000, 0)),
            records_by_kind: vec![("metrics".to_string(), 5_025), ("event".to_string(), 31)],
            records_dropped: Reading::Value(0),
            records_buffered: Reading::Value(3),
            gaps_recorded: 0,
            degradations: Vec::new(),
        }),
        previous_session: Some(PreviousSession {
            id: SessionId::new(now_ms - 3 * 3_600_000, 0xD3_70),
            last_record_ms: Reading::Value(now_ms - 3 * 3_600_000 + 4_448_000),
            last_sample_ms: Reading::Value(now_ms - 3 * 3_600_000 + 4_447_000),
            boot_ids: Vec::new(),
            same_boot: Reading::Value(false),
            unterminated_total: 1,
            note: "The session has no end marker. That alone does not show that Linux crashed.".to_string(),
        }),
        overhead: OverheadStatus {
            cpu_percent: Reading::Value(0.4),
            cpu_seconds_total: Reading::Unavailable(Missing::unsupported("process CPU time is not exposed (demo)")),
            rss_bytes: Reading::Value(33_554_432),
            bytes_per_sec: Reading::Value(2_500.0),
            records_per_sec: Reading::Value(6.0),
            write_latency_p99_ms: Reading::not_sampled(),
            last_fsync_ms: Reading::Unavailable(Missing::error("the fdatasync timer returned no value (demo)")),
        },
        queue: Some(QueueStatus {
            depth: Reading::Value(0),
            capacity: Reading::Value(4096),
            lagged_sends: Reading::Value(0),
            collector_lagged_sends: 0,
            events_suppressed: 0,
            records_lost: 0,
        }),
        collectors: vec![CollectorStatus {
            name: "cpu".to_string(),
            cycles: 5_025,
            panics: 0,
            overruns: 0,
            last_ms: 1.2,
            mean_ms: 1.1,
            max_ms: 9.0,
        }],
        event_sources: vec![
            event_source("journal", None, 31),
            event_source("kmsg", Some("permission denied reading /dev/kmsg (demo)"), 0),
            event_source("audit", Some("auditctl was not found (demo)"), 0),
            event_source("coredump", Some("read failed: the dump directory could not be listed (demo)"), 0),
        ],
        inventory: InventoryStatus { snapshots: 1, last: Reading::Value(Timestamp::new(started, 0)), last_error: None },
        collectors_unavailable: vec![
            (CollectorKind::Gpu, "no GPU was found on this machine (demo)".to_string()),
            (CollectorKind::Hwmon, "permission denied reading /sys/class/hwmon/hwmon3 (demo)".to_string()),
            (CollectorKind::Process, "unsupported: /proc is mounted with hidepid (demo)".to_string()),
        ],
        notes: vec!["service tracking is unavailable: systemd is not running (demo)".to_string()],
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Cached {
    status: RecorderStatus,
    overhead: Option<RecorderOverhead>,
    detail: Option<Box<DaemonStatus>>,
}

/// Refreshes a [`RecorderClient`]'s cache; may block (not for the UI thread).
#[derive(Clone)]
pub struct Refresher {
    link: Arc<dyn RecorderLink>,
    cached: Arc<Mutex<Cached>>,
}

impl Refresher {
    /// Reads the link and stores the answer in the client's cache. Returns `true` when it changed.
    pub fn run(&self) -> bool {
        refresh(self.link.as_ref(), &self.cached)
    }
}

/// The cached view of a [`RecorderLink`], refreshed by a poller thread.
pub struct RecorderClient {
    link: Arc<dyn RecorderLink>,
    cached: Arc<Mutex<Cached>>,
    stop: CancelToken,
    poller: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RecorderClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecorderClient").field("status", &self.status()).finish_non_exhaustive()
    }
}

/// Poll period of the recorder status.
pub const POLL_PERIOD: Duration = Duration::from_secs(1);

fn refresh(link: &dyn RecorderLink, cached: &Mutex<Cached>) -> bool {
    let new = Cached { status: link.status(), overhead: link.overhead(), detail: link.detail().map(Box::new) };
    let mut g = cached.lock();
    let changed = *g != new;
    *g = new;
    changed
}

impl RecorderClient {
    /// A client without a poller thread; call [`RecorderClient::poll_once`] yourself (tests).
    #[must_use]
    pub fn without_poller(link: Arc<dyn RecorderLink>) -> Self {
        let cached = Arc::new(Mutex::new(Cached {
            status: RecorderStatus::Unreachable { reason: "not polled yet".into() },
            overhead: None,
            detail: None,
        }));
        Self { link, cached, stop: CancelToken::new(), poller: None }
    }

    /// A client with a poller thread; `repaint` is called when the status changed.
    #[must_use]
    pub fn new(link: Arc<dyn RecorderLink>, repaint: Option<RepaintGate>) -> Self {
        let mut me = Self::without_poller(Arc::clone(&link));
        let cached = Arc::clone(&me.cached);
        let stop = me.stop.clone();
        let handle = std::thread::Builder::new().name("hyp-recorder-poll".into()).spawn(move || {
            loop {
                if refresh(link.as_ref(), &cached)
                    && let Some(gate) = &repaint
                {
                    gate.wake();
                }
                if stop.sleep(POLL_PERIOD) {
                    break;
                }
            }
        });
        me.poller = handle.ok();
        me
    }

    /// Refreshes the cached status now (blocking: not for the UI thread).
    pub fn poll_once(&self) -> bool {
        refresh(self.link.as_ref(), &self.cached)
    }

    /// The cached status.
    #[must_use]
    pub fn status(&self) -> RecorderStatus {
        self.cached.lock().status.clone()
    }

    /// The cached overhead.
    #[must_use]
    pub fn overhead(&self) -> Option<RecorderOverhead> {
        self.cached.lock().overhead
    }

    /// The unterminated earlier session the recorder itself reports (see [`previous_run_notice`]), from the
    /// cached status without copying it.
    #[must_use]
    pub fn previous_run(&self) -> Option<super::source::PreviousRunNotice> {
        self.cached.lock().detail.as_deref().and_then(previous_run_notice)
    }

    /// The cached full status of the recorder (settings in force, previous session, notes), if it answered.
    #[must_use]
    pub fn detail(&self) -> Option<DaemonStatus> {
        self.cached.lock().detail.as_deref().cloned()
    }

    /// A handle that refreshes the cached status from a job thread (after a command, so the pill and the
    /// next toggle see the new state without waiting for the poller).
    #[must_use]
    pub fn refresher(&self) -> Refresher {
        Refresher { link: Arc::clone(&self.link), cached: Arc::clone(&self.cached) }
    }

    /// The link, for running commands inside jobs.
    #[must_use]
    pub fn link(&self) -> Arc<dyn RecorderLink> {
        Arc::clone(&self.link)
    }
}

impl Drop for RecorderClient {
    fn drop(&mut self) {
        self.stop.cancel();
        // the poller wakes within the cancel poll interval; do not block the UI on a stuck socket
        if let Some(h) = self.poller.take() {
            let end = std::time::Instant::now() + Duration::from_millis(300);
            while !h.is_finished() && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

/// How [`RealRecorder`] finds and starts the daemon, and how patient it is.
#[derive(Debug, Clone)]
pub struct RealRecorderOptions {
    /// The `hypsicared` binary; `None` looks next to this program, one directory up, then on `PATH`.
    pub exe: Option<PathBuf>,
    /// Extra arguments for `hypsicared run` when this link starts the daemon (tests pass `--no-events` and
    /// friends so the daemon reads nothing from the machine).
    pub extra_args: Vec<String>,
    /// Extra environment for the daemon process.
    pub env: Vec<(String, String)>,
    /// Answer timeout of the status poll.
    pub probe_timeout: Duration,
    /// Answer timeout of a command (start, stop, note, set-config).
    pub command_timeout: Duration,
    /// How long a started daemon may take to answer on its socket.
    pub ready_timeout: Duration,
    /// Capacity of the test-record queue.
    pub forward_capacity: usize,
    /// How long a test record the recorder cannot take yet (no daemon, or not recording) is kept and
    /// retried, in order, before it counts as failed. This is what lets the `TestStarted` of a test that
    /// begins together with the recording reach the recording once it is open.
    pub forward_retry: Duration,
}

impl Default for RealRecorderOptions {
    fn default() -> Self {
        Self {
            exe: None,
            extra_args: Vec::new(),
            env: Vec::new(),
            probe_timeout: Duration::from_millis(1500),
            command_timeout: Duration::from_secs(8),
            ready_timeout: Duration::from_secs(10),
            forward_capacity: 1024,
            forward_retry: Duration::from_secs(30),
        }
    }
}

/// Finds the `hypsicared` binary: `explicit` if it is a file, otherwise next to the running program, one
/// directory up from it (cargo's `deps`), then every `PATH` entry. `None` when it is nowhere.
#[must_use]
pub fn locate_daemon(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent()
    {
        for d in [Some(dir), dir.parent()].into_iter().flatten() {
            let c = d.join(DAEMON_BINARY);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(DAEMON_BINARY)).find(|c| c.is_file())
}

/// The recorder settings the next recording uses: the `[recorder]` table of `config.toml`, defaults when
/// there is no file.
///
/// # Errors
/// The file exists but cannot be read or holds invalid recorder values.
pub fn load_daemon_settings(paths: &Paths) -> Result<DaemonSettings, Missing> {
    let file = paths.config_file();
    if !file.is_file() {
        return Ok(DaemonSettings::default());
    }
    DaemonSettings::load_shared(&file).map_err(|e| Missing::error(e.to_string()))
}

/// Counters of the test-record queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ForwardStats {
    /// Records accepted into the queue.
    pub queued: u64,
    /// Records the recorder acknowledged.
    pub sent: u64,
    /// Records taken from the queue that the recorder did not take (unreachable, not recording, refused).
    pub failed: u64,
    /// Records refused because the queue was full.
    pub dropped: u64,
}

#[derive(Default)]
struct ForwardCounters {
    queued: AtomicU64,
    sent: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl ForwardCounters {
    fn stats(&self) -> ForwardStats {
        ForwardStats {
            queued: self.queued.load(Ordering::SeqCst),
            sent: self.sent.load(Ordering::SeqCst),
            failed: self.failed.load(Ordering::SeqCst),
            dropped: self.dropped.load(Ordering::SeqCst),
        }
    }
}

/// The bounded queue and the thread that delivers test records in order, reconnecting by itself.
struct Forwarder {
    tx: Sender<(Record, Instant)>,
    counters: Arc<ForwardCounters>,
    stop: CancelToken,
    /// Dropped to wake the thread out of its wait for a record.
    wake: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Forwarder {
    fn start(socket: PathBuf, capacity: usize, retry: Duration) -> Self {
        let (tx, rx) = crossbeam_channel::bounded::<(Record, Instant)>(capacity.max(1));
        let counters = Arc::new(ForwardCounters::default());
        let stop = CancelToken::new();
        let (wake, woken) = crossbeam_channel::bounded::<()>(0);
        let (c2, s2) = (Arc::clone(&counters), stop.clone());
        let thread = std::thread::Builder::new()
            .name("hyp-test-records".into())
            .spawn(move || forward_loop(&socket, &rx, &woken, &c2, &s2, retry))
            .ok();
        Self { tx, counters, stop, wake: Some(wake), thread }
    }
}

/// Whether a refused record may be accepted later: no daemon yet, a broken connection, or a daemon that is
/// not recording yet. Anything else (a malformed record, a refusal) will not change by waiting.
fn is_retriable(e: &ClientError) -> bool {
    match e {
        ClientError::NotRunning(_) | ClientError::Connection(_) => true,
        ClientError::Remote(r) => r.code == ErrorCode::NotRecording,
        ClientError::Unexpected(_) => false,
    }
}

fn forward_loop(
    socket: &Path,
    rx: &Receiver<(Record, Instant)>,
    woken: &Receiver<()>,
    counters: &ForwardCounters,
    stop: &CancelToken,
    retry: Duration,
) {
    let mut client = ReconnectingClient::new(socket);
    // A daemon that is gone must not stall the queue for seconds per record.
    client.connect_budget = Duration::from_millis(300);
    // The record being delivered stays at the head until it is taken or its retry window (counted from the
    // moment it was queued) is over, so the order of the records never changes.
    while !stop.is_cancelled() {
        // blocks without a timeout: between tests there is nothing to do
        let next = crossbeam_channel::select! {
            recv(rx) -> r => r.ok(),
            recv(woken) -> _ => None,
        };
        let Some((record, queued_at)) = next else { break };
        loop {
            match client.test_record(record.clone()) {
                Ok(()) => {
                    counters.sent.fetch_add(1, Ordering::SeqCst);
                    break;
                }
                Err(e) => {
                    *counters.last_error.lock() = Some(e.to_string());
                    if is_retriable(&e) && queued_at.elapsed() < retry && !stop.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    counters.failed.fetch_add(1, Ordering::SeqCst);
                    break;
                }
            }
        }
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.stop.cancel();
        self.wake = None;
        if let Some(h) = self.thread.take() {
            let end = Instant::now() + Duration::from_millis(500);
            while !h.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Snapshot {
    Running(Box<DaemonStatus>),
    NotRunning,
    Unresponsive { pid: Option<u32>, reason: String },
}

/// What the pill shows for a daemon snapshot. A missing daemon is `NotRecording` when its binary exists
/// (starting a recording starts it) and `Unreachable` when there is nothing that could be started.
fn status_from(snap: &Snapshot, daemon_found: bool) -> RecorderStatus {
    match snap {
        Snapshot::Running(st) => match (st.state, &st.session) {
            (DaemonState::Recording, Some(s)) => RecorderStatus::Recording {
                session: s.id.clone(),
                started_ms: s.started.wall_ms,
                bytes: s.session_bytes.clone(),
                last_saved_ms: s.last_checkpoint.value().map(|t| t.wall_ms),
            },
            (DaemonState::ShuttingDown, _) => {
                RecorderStatus::Unreachable { reason: "the recorder is shutting down".to_string() }
            }
            _ => RecorderStatus::NotRecording,
        },
        Snapshot::NotRunning if daemon_found => RecorderStatus::NotRecording,
        Snapshot::NotRunning => RecorderStatus::Unreachable {
            reason: format!("no recorder is running and {DAEMON_BINARY} was not found next to this program or on PATH"),
        },
        Snapshot::Unresponsive { pid, reason } => RecorderStatus::Unreachable {
            reason: format!(
                "the recorder{} holds its lock but does not answer: {reason}",
                pid.map_or(String::new(), |p| format!(" (pid {p})"))
            ),
        },
    }
}

fn map_client_error(what: &str, e: ClientError) -> Missing {
    match e {
        ClientError::NotRunning(_) => Missing::service_absent("hypsicared: no recorder is running"),
        ClientError::Remote(r) if r.code == ErrorCode::NotRecording => {
            Missing::error(format!("{what}: the recorder is not recording"))
        }
        other => Missing::error(format!("{what}: {other}")),
    }
}

/// The link to the real `hypsicared` daemon of this user (see the [module documentation](self)).
///
/// Status is polled with [`probe_with_timeout`] (a connect, one `Status` request and a lock probe: no
/// connection is kept between polls, so a restarted daemon is noticed within one poll). Commands open their
/// own short connection. Test records go through a bounded queue and one delivery thread that reconnects.
pub struct RealRecorder {
    paths: Paths,
    opts: RealRecorderOptions,
    last: Mutex<Option<Snapshot>>,
    forwarder: Mutex<Option<Forwarder>>,
}

impl std::fmt::Debug for RealRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealRecorder").field("socket", &self.paths.recorder_socket()).finish_non_exhaustive()
    }
}

impl RealRecorder {
    /// A link for the daemon of `paths`.
    #[must_use]
    pub fn new(paths: Paths) -> Self {
        Self::with_options(paths, RealRecorderOptions::default())
    }

    /// A link with explicit options (tests).
    #[must_use]
    pub fn with_options(paths: Paths, opts: RealRecorderOptions) -> Self {
        Self { paths, opts, last: Mutex::new(None), forwarder: Mutex::new(None) }
    }

    /// Counters of the test-record queue.
    #[must_use]
    pub fn forward_stats(&self) -> ForwardStats {
        self.forwarder.lock().as_ref().map(|f| f.counters.stats()).unwrap_or_default()
    }

    /// The error of the newest test record the recorder did not take.
    #[must_use]
    pub fn last_forward_error(&self) -> Option<String> {
        self.forwarder.lock().as_ref().and_then(|f| f.counters.last_error.lock().clone())
    }

    /// Waits until every queued test record was delivered or failed. Returns `false` on timeout.
    #[must_use]
    pub fn flush_test_records(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            let s = self.forward_stats();
            if s.sent + s.failed >= s.queued {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Environment for a daemon started by this link: the caller's, plus `HYPSICARE_HOME` when the paths
    /// are the `--home` layout (otherwise the daemon would resolve different directories).
    fn daemon_env(&self) -> Vec<(String, String)> {
        let mut env = self.opts.env.clone();
        if let Some(home) = self.paths.data_dir().parent()
            && Paths::under(home) == self.paths
            && !env.iter().any(|(k, _)| k == hypsicare_core::paths::HOME_OVERRIDE_ENV)
        {
            env.push((hypsicare_core::paths::HOME_OVERRIDE_ENV.to_string(), home.display().to_string()));
        }
        env
    }

    fn connect(&self) -> Result<hypsicare_recorder::client::RecorderClient, Missing> {
        hypsicare_recorder::client::RecorderClient::connect_with_timeout(
            &self.paths.recorder_socket(),
            self.opts.command_timeout,
        )
        .map_err(|e| map_client_error("recorder", e))
    }

    /// Starts the daemon (idle, `--no-record`) unless one answers already.
    fn ensure_daemon(&self) -> Result<(), Missing> {
        match probe_with_timeout(&self.paths, self.opts.probe_timeout) {
            DaemonProbe::Running(_) => Ok(()),
            DaemonProbe::Unresponsive { pid, reason } => Err(Missing::error(format!(
                "the recorder{} holds its lock but does not answer ({reason}); it may still be starting",
                pid.map_or(String::new(), |p| format!(" (pid {p})"))
            ))),
            DaemonProbe::NotRunning => {
                let exe = locate_daemon(self.opts.exe.as_deref()).ok_or_else(|| {
                    Missing::service_absent(format!(
                        "{DAEMON_BINARY}: the binary was not found next to this program or on PATH"
                    ))
                })?;
                let mut args = self.opts.extra_args.clone();
                args.push("--no-record".to_string());
                let spawn = SpawnOptions {
                    exe: Some(exe),
                    extra_args: args,
                    env: self.daemon_env(),
                    ready_timeout: self.opts.ready_timeout,
                };
                match spawn_detached(&self.paths, &spawn) {
                    Ok(SpawnOutcome::Started { .. } | SpawnOutcome::AlreadyRunning) => Ok(()),
                    Err(e) => Err(Missing::error(e.to_string())),
                }
            }
        }
    }
}

impl RecorderLink for RealRecorder {
    fn status(&self) -> RecorderStatus {
        let snap = match probe_with_timeout(&self.paths, self.opts.probe_timeout) {
            DaemonProbe::Running(s) => Snapshot::Running(s),
            DaemonProbe::NotRunning => Snapshot::NotRunning,
            DaemonProbe::Unresponsive { pid, reason } => Snapshot::Unresponsive { pid, reason },
        };
        let found = match &snap {
            Snapshot::NotRunning => locate_daemon(self.opts.exe.as_deref()).is_some(),
            _ => true,
        };
        let status = status_from(&snap, found);
        *self.last.lock() = Some(snap);
        status
    }

    fn overhead(&self) -> Option<RecorderOverhead> {
        match self.last.lock().as_ref()? {
            Snapshot::Running(st) => overhead_of(st),
            _ => None,
        }
    }

    fn start_recording(&self) -> Result<(), Missing> {
        let settings = load_daemon_settings(&self.paths)?;
        self.ensure_daemon()?;
        let mut c = self.connect()?;
        match c.start_recording(settings.recorder.clone()) {
            Ok(_) => {}
            // already recording: the toggle raced with another start (the daemon's own, or a second window)
            Err(ClientError::Remote(e)) if e.code == ErrorCode::AlreadyRecording => return Ok(()),
            Err(e) => return Err(map_client_error("start recording", e)),
        }
        // The collector set is not part of a session's configuration; a daemon that was started before the
        // settings changed still runs the old one.
        if let Ok(st) = c.status()
            && st.settings.collectors != settings.collectors
        {
            let patch = ConfigPatch { collectors: Some(settings.collectors.clone()), ..ConfigPatch::default() };
            if let Err(e) = c.set_config(patch) {
                tracing::warn!("recording started, but the collector set could not be updated: {e}");
            }
        }
        Ok(())
    }

    fn stop_recording(&self) -> Result<(), Missing> {
        match self.connect()?.stop_recording() {
            Ok(_) => Ok(()),
            // a stale pill (the recording ended a moment ago) must not turn into an error toast
            Err(ClientError::Remote(e)) if e.code == ErrorCode::NotRecording => Ok(()),
            Err(e) => Err(map_client_error("stop recording", e)),
        }
    }

    fn annotate(&self, text: &str) -> Result<(), Missing> {
        self.connect()?.annotate(text).map_err(|e| map_client_error("add note", e))
    }

    fn detail(&self) -> Option<DaemonStatus> {
        match self.last.lock().as_ref()? {
            Snapshot::Running(st) => Some((**st).clone()),
            _ => None,
        }
    }

    fn set_config(&self, patch: ConfigPatch) -> Result<ConfigReport, Missing> {
        self.connect()?.set_config(patch).map_err(|e| map_client_error("apply settings", e))
    }

    fn test_record(&self, record: Record) -> Result<(), Missing> {
        if !matches!(
            record,
            Record::TestStarted { .. }
                | Record::TestProgress(_)
                | Record::TestMismatch { .. }
                | Record::TestFinished(_)
        ) {
            return Err(Missing::error("only test records can be forwarded to the recorder"));
        }
        let mut guard = self.forwarder.lock();
        let fwd = guard.get_or_insert_with(|| {
            Forwarder::start(self.paths.recorder_socket(), self.opts.forward_capacity, self.opts.forward_retry)
        });
        fwd.counters.queued.fetch_add(1, Ordering::SeqCst);
        match fwd.tx.try_send((record, Instant::now())) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                fwd.counters.queued.fetch_sub(1, Ordering::SeqCst);
                let n = fwd.counters.dropped.fetch_add(1, Ordering::SeqCst) + 1;
                let dropped = crate::widgets::chips::count(n, "record", "records");
                Err(Missing::error(format!("the test-record queue is full; {dropped} dropped so far")))
            }
            Err(TrySendError::Disconnected(_)) => {
                fwd.counters.queued.fetch_sub(1, Ordering::SeqCst);
                Err(Missing::error("the test-record queue is closed"))
            }
        }
    }

    fn forward_stats(&self) -> ForwardStats {
        RealRecorder::forward_stats(self)
    }

    fn last_forward_error(&self) -> Option<String> {
        RealRecorder::last_forward_error(self)
    }

    fn daemon_binary(&self) -> Option<PathBuf> {
        locate_daemon(self.opts.exe.as_deref())
    }
}

/// The record that carries a runner event into the recorder's timeline; `None` for events that are only
/// live-view notes (`Note`).
#[must_use]
pub fn runner_event_record(ev: &hypsicare_engines::RunnerEvent) -> Option<Record> {
    use hypsicare_engines::RunnerEvent as E;
    Some(match ev {
        E::Started { run, spec } => {
            Record::TestStarted { run: run.clone(), spec: (**spec).clone(), ts: hypsicare_core::Timestamp::now() }
        }
        E::Progress(p) => Record::TestProgress(p.clone()),
        E::Mismatch { run, m } => Record::TestMismatch { run: run.clone(), m: m.clone() },
        E::Finished(r) => Record::TestFinished((**r).clone()),
        _ => return None,
    })
}

/// A [`TestControl`] decorator that forwards what the test runner reports to the recorder's timeline: every
/// started, progress, mismatch and finished event is converted with [`runner_event_record`] and queued on the
/// link (never blocking; a full queue is counted by the link). The events themselves are passed on
/// unchanged to the application.
pub struct ForwardingTests {
    inner: Arc<dyn TestControl>,
    link: Arc<dyn RecorderLink>,
}

impl std::fmt::Debug for ForwardingTests {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardingTests").finish_non_exhaustive()
    }
}

impl ForwardingTests {
    /// Forwards the events of `inner` to `link`.
    #[must_use]
    pub fn new(inner: Arc<dyn TestControl>, link: Arc<dyn RecorderLink>) -> Self {
        Self { inner, link }
    }
}

impl TestControl for ForwardingTests {
    fn start(&self, spec: hypsicare_core::TestSpec) -> Result<hypsicare_core::TestRunId, Missing> {
        self.inner.start(spec)
    }

    fn start_test(&self, test: Box<dyn hypsicare_core::DiagnosticTest>) -> Result<hypsicare_core::TestRunId, Missing> {
        self.inner.start_test(test)
    }

    fn stop(&self, run: &hypsicare_core::TestRunId) {
        self.inner.stop(run);
    }

    fn stop_all(&self) {
        self.inner.stop_all();
    }

    fn direct_records(&self) -> bool {
        self.inner.direct_records()
    }

    fn drain(&self) -> Vec<hypsicare_engines::RunnerEvent> {
        let events = self.inner.drain();
        // `TestStarted` and `TestFinished` of a control that forwards them itself are already on their way
        let direct = self.inner.direct_records();
        for e in &events {
            if direct
                && matches!(
                    e,
                    hypsicare_engines::RunnerEvent::Started { .. } | hypsicare_engines::RunnerEvent::Finished(_)
                )
            {
                continue;
            }
            if let Some(r) = runner_event_record(e) {
                // a refused record is counted by the link; the test itself must not notice
                let _ = self.link.test_record(r);
            }
        }
        events
    }

    fn shutdown(&self) {
        self.inner.shutdown();
    }
}

/// The notice of the previous-run banner for the unterminated session a running recorder reports.
#[must_use]
pub fn previous_run_notice(detail: &DaemonStatus) -> Option<super::source::PreviousRunNotice> {
    let p = detail.previous_session.as_ref()?;
    Some(super::source::PreviousRunNotice { session: p.id.clone(), last_sample_ms: p.last_sample_ms.value().copied() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished() -> Record {
        use hypsicare_core::{TestKind, TestResult, TestRunId, TestSpec, Timestamp, Verdict};
        Record::TestFinished(TestResult::with_verdict(
            TestRunId::generate(),
            TestSpec::new(TestKind::CpuBench, "t"),
            Timestamp::new(1, 0),
            Timestamp::new(2, 0),
            Verdict::CompletedNoErrors,
        ))
    }

    /// A runner that reports a fixed list of events once.
    struct ScriptedTests(Mutex<Vec<hypsicare_engines::RunnerEvent>>);

    impl TestControl for ScriptedTests {
        fn start(&self, _spec: hypsicare_core::TestSpec) -> Result<hypsicare_core::TestRunId, Missing> {
            Err(Missing::unsupported("scripted"))
        }
        fn stop(&self, _run: &hypsicare_core::TestRunId) {}
        fn stop_all(&self) {}
        fn drain(&self) -> Vec<hypsicare_engines::RunnerEvent> {
            std::mem::take(&mut *self.0.lock())
        }
        fn shutdown(&self) {}
    }

    #[test]
    fn forwarding_tests_pass_every_event_on_and_queue_only_the_recordable_ones() {
        use hypsicare_core::{TestKind, TestRunId, TestSpec};
        use hypsicare_engines::RunnerEvent as E;
        let run = TestRunId("r1".into());
        let events = vec![
            E::Started { run: run.clone(), spec: Box::new(TestSpec::new(TestKind::CpuBench, "t")) },
            E::Note { run, text: "free-form notes stay in the app".into() },
        ];
        let n = events.len();
        let link = Arc::new(FakeRecorder::new(RecorderStatus::NotRecording));
        let t = ForwardingTests::new(Arc::new(ScriptedTests(Mutex::new(events))), link.clone());
        assert_eq!(t.drain().len(), n, "the application still sees every event");
        assert_eq!(link.calls(), ["test_record: TestStarted"]);
        assert!(t.drain().is_empty());
        // a refusing link never breaks the test run
        link.set_fail_commands(true);
        assert!(t.start(hypsicare_core::TestSpec::new(hypsicare_core::TestKind::CpuBench, "t")).is_err());
    }

    /// A control that hands `TestStarted`/`TestFinished` to the recorder itself.
    struct DirectTests(Mutex<Vec<hypsicare_engines::RunnerEvent>>);

    impl TestControl for DirectTests {
        fn start(&self, _spec: hypsicare_core::TestSpec) -> Result<hypsicare_core::TestRunId, Missing> {
            Err(Missing::unsupported("scripted"))
        }
        fn stop(&self, _run: &hypsicare_core::TestRunId) {}
        fn stop_all(&self) {}
        fn drain(&self) -> Vec<hypsicare_engines::RunnerEvent> {
            std::mem::take(&mut *self.0.lock())
        }
        fn shutdown(&self) {}
        fn direct_records(&self) -> bool {
            true
        }
    }

    #[test]
    fn forwarding_does_not_repeat_the_records_a_direct_control_already_sent() {
        use hypsicare_core::{TestKind, TestProgress, TestRunId, TestSpec, Timestamp};
        use hypsicare_engines::RunnerEvent as E;
        let run = TestRunId("r1".into());
        let events = vec![
            E::Started { run: run.clone(), spec: Box::new(TestSpec::new(TestKind::CpuBench, "t")) },
            E::Progress(TestProgress {
                run,
                ts: Timestamp::new(1, 0),
                fraction: None,
                phase: String::new(),
                errors: 0,
                metrics: Vec::new(),
            }),
        ];
        let link = Arc::new(FakeRecorder::new(RecorderStatus::NotRecording));
        let t = ForwardingTests::new(Arc::new(DirectTests(Mutex::new(events))), link.clone());
        assert_eq!(t.drain().len(), 2, "the application still sees both");
        assert!(link.calls().is_empty(), "TestStarted was the runner's to send: {:?}", link.calls());
        assert_eq!(link.progress_records(), 1, "progress still comes from the drain");
    }

    #[test]
    fn the_previous_run_notice_comes_from_the_daemon_status() {
        let d = demo_status(1_700_000_000_000);
        let n = previous_run_notice(&d).expect("the demo daemon reports an unterminated session");
        assert_eq!(Some(n.session), d.previous_session.as_ref().map(|p| p.id.clone()));
        let mut clean = d;
        clean.previous_session = None;
        assert!(previous_run_notice(&clean).is_none());
    }

    #[test]
    fn snapshots_map_to_the_pill_states_without_inventing_numbers() {
        let d = demo_status(1_700_000_000_000);
        let rec = status_from(&Snapshot::Running(Box::new(d.clone())), true);
        assert!(matches!(
            rec,
            RecorderStatus::Recording { bytes: Reading::Value(12_400_000), last_saved_ms: Some(_), .. }
        ));
        let mut idle = d.clone();
        idle.state = DaemonState::Idle;
        idle.session = None;
        assert_eq!(status_from(&Snapshot::Running(Box::new(idle)), true), RecorderStatus::NotRecording);
        let mut fresh = d.clone();
        if let Some(s) = fresh.session.as_mut() {
            s.session_bytes = hypsicare_core::Reading::not_sampled();
            s.last_checkpoint = hypsicare_core::Reading::not_sampled();
        }
        // not sampled bytes stay unavailable (never a zero) and are never a saved checkpoint
        assert!(matches!(
            status_from(&Snapshot::Running(Box::new(fresh)), true),
            RecorderStatus::Recording { bytes: Reading::Unavailable(_), last_saved_ms: None, .. }
        ));
        let mut down = d;
        down.state = DaemonState::ShuttingDown;
        assert!(matches!(status_from(&Snapshot::Running(Box::new(down)), true), RecorderStatus::Unreachable { .. }));
        assert_eq!(status_from(&Snapshot::NotRunning, true), RecorderStatus::NotRecording);
        assert!(matches!(
            status_from(&Snapshot::NotRunning, false),
            RecorderStatus::Unreachable { reason } if reason.contains("hypsicared")
        ));
        let stuck = status_from(&Snapshot::Unresponsive { pid: Some(7), reason: "timed out".into() }, true);
        assert!(matches!(stuck, RecorderStatus::Unreachable { reason } if reason.contains("pid 7")));
    }

    #[test]
    fn a_real_link_without_a_daemon_reports_not_recording_or_unreachable_and_never_panics() {
        let dir = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let opts = RealRecorderOptions { exe: Some(dir.path().join("no-such-hypsicared")), ..Default::default() };
        let link = RealRecorder::with_options(paths, opts);
        assert!(matches!(link.status(), RecorderStatus::Unreachable { .. }));
        assert!(link.overhead().is_none() && link.detail().is_none() && link.daemon_binary().is_none());
        let e = link.start_recording().expect_err("no binary, no recording");
        assert_eq!(e.kind, hypsicare_core::Unavailable::ServiceAbsent);
        assert!(link.stop_recording().is_err() && link.annotate("x").is_err());
        assert!(link.set_config(ConfigPatch::default()).is_err());
    }

    #[test]
    fn only_test_records_are_accepted_and_a_full_queue_refuses_and_counts() {
        let dir = tempfile::Builder::new().prefix("hp").tempdir_in("/tmp").expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let opts = RealRecorderOptions { forward_capacity: 2, forward_retry: Duration::ZERO, ..Default::default() };
        let link = RealRecorder::with_options(paths, opts);
        assert!(
            link.test_record(Record::Inventory(hypsicare_core::Opaque::new("t", serde_json::Value::Null))).is_err()
        );
        // no daemon: the delivery thread is busy failing the first record while the queue (2) fills up
        let refused = (0..50).filter(|_| link.test_record(finished()).is_err()).count();
        assert!(refused >= 40, "refused {refused}");
        assert_eq!(link.forward_stats().dropped, refused as u64);
        assert!(link.flush_test_records(Duration::from_secs(5)));
        let s = link.forward_stats();
        assert_eq!(s.sent, 0);
        assert_eq!(s.failed, s.queued);
        assert!(link.last_forward_error().is_some());
    }

    #[test]
    fn unreachable_link_says_so_and_refuses_commands() {
        let l = UnreachableRecorder::new("no recorder socket");
        assert_eq!(l.status(), RecorderStatus::Unreachable { reason: "no recorder socket".into() });
        assert_eq!(l.start_recording().err().map(|m| m.kind), Some(hypsicare_core::Unavailable::ServiceAbsent));
    }

    #[test]
    fn fake_records_calls_and_changes_state() {
        let f = FakeRecorder::new(RecorderStatus::NotRecording);
        f.start_recording().expect("start");
        assert!(matches!(f.status(), RecorderStatus::Recording { .. }));
        f.annotate("hello").expect("annotate");
        f.stop_recording().expect("stop");
        assert_eq!(f.status(), RecorderStatus::NotRecording);
        assert_eq!(f.calls(), ["start", "annotate: hello", "stop"]);
        f.set_fail_commands(true);
        assert!(f.start_recording().is_err());
        assert_eq!(f.status(), RecorderStatus::NotRecording);
    }

    #[test]
    fn client_caches_and_detects_changes() {
        let f = Arc::new(FakeRecorder::new(RecorderStatus::NotRecording));
        let c = RecorderClient::without_poller(f.clone());
        assert!(matches!(c.status(), RecorderStatus::Unreachable { .. }));
        assert!(c.poll_once());
        assert_eq!(c.status(), RecorderStatus::NotRecording);
        assert!(!c.poll_once());
        f.set_status(RecorderStatus::Unreachable { reason: "gone".into() });
        assert!(c.poll_once());
        assert_eq!(c.status(), RecorderStatus::Unreachable { reason: "gone".into() });
    }

    #[test]
    fn the_poller_thread_refreshes_by_itself_and_stops_on_drop() {
        let f = Arc::new(FakeRecorder::new(RecorderStatus::NotRecording));
        let c = RecorderClient::new(f, None);
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while matches!(c.status(), RecorderStatus::Unreachable { .. }) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(c.status(), RecorderStatus::NotRecording);
        let t = std::time::Instant::now();
        drop(c);
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
