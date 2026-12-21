//! One recording session: the writer thread plus every producer feeding it.

use crate::clock::{Clock, GapConfig};
use crate::collectors::CollectorFactory;
use crate::config::{CollectorKind, Settings};
use crate::events::{EventLimiter, FollowCtx, KmsgFollower, run_follower};
use crate::inventory::{InventoryProvider, run_inventory};
use crate::live::{Emitter, SessionLive};
use crate::pump::{Pump, PumpConfig};
use crate::services::run_service_tracker;
use crate::status::EventSourceStatus;
use crate::watchdog::Watchdog;
use crate::writer::{WriterLoop, WriterMsg, WriterOutcome};
use crossbeam_channel::Sender;
use hypsicare_core::{
    BootId, CancelToken, CommandRunner, EndReason, HostIdent, Reading, SessionId, SysRoot, lag_channel,
};
use hypsicare_store::{NewSession, Store, WriterConfig};
use hypsicare_sysmgmt::events::{EventSourceReader, JournalReader};
use hypsicare_sysmgmt::services::ServiceManager;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Records a producer may have queued for the writer.
pub const WRITER_QUEUE: usize = 1024;

/// Where event sources come from.
#[derive(Clone)]
pub enum EventSourceSpec {
    /// journald (through `journalctl`) and the kernel ring buffer.
    System,
    /// No event recording at all.
    None,
    /// These readers (tests, alternative sources).
    Custom(Vec<Arc<dyn EventSourceReader>>),
}

/// Everything a session needs from the daemon.
#[derive(Clone)]
pub(crate) struct Env {
    pub store: Store,
    pub root: SysRoot,
    pub runner: Arc<dyn CommandRunner>,
    pub clock: Arc<dyn Clock>,
    pub factory: CollectorFactory,
    pub event_sources: EventSourceSpec,
    pub event_poll: Duration,
    pub services: Option<Arc<dyn ServiceManager>>,
    pub inventory: Option<Arc<dyn InventoryProvider>>,
    pub gap_cfg: GapConfig,
    pub app_version: String,
    pub segment_bytes: Option<u64>,
}

struct EventsRuntime {
    cancel: CancelToken,
    threads: Vec<JoinHandle<()>>,
}

/// The initial caps, to tell a runtime change that the store can honour from one it cannot.
#[derive(Debug, Clone, Copy)]
struct StartCaps {
    max_session_bytes: Option<u64>,
}

pub(crate) struct Session {
    pub live: Arc<SessionLive>,
    pub emitter: Emitter,
    env: Env,
    cancel: CancelToken,
    writer: Option<JoinHandle<WriterOutcome>>,
    pump_tx: Sender<PumpConfig>,
    producers: Vec<(&'static str, JoinHandle<()>)>,
    events: Option<EventsRuntime>,
    limiters: Arc<Mutex<Vec<Arc<Mutex<EventLimiter>>>>>,
    interval_ms: Arc<AtomicU64>,
    caps: StartCaps,
}

fn join_bounded(h: JoinHandle<()>, deadline: Instant) -> bool {
    while !h.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let _ = h.join();
    true
}

fn pump_config(s: &Settings) -> PumpConfig {
    PumpConfig {
        enabled: s.recorder.record_metrics,
        interval: s.interval(),
        collectors: s.collectors.clone(),
        net_monitor: s.net_monitor,
        net_probes: s.net_monitor_probes,
    }
}

fn spawn<T: Send + 'static>(
    name: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<JoinHandle<T>, crate::error::RecorderError> {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(f)
        .map_err(|e| crate::error::RecorderError::io(format!("cannot start thread {name}"), e))
}

impl Session {
    /// Creates the session in the store and starts all threads.
    pub(crate) fn start(
        env: &Env,
        settings: &Settings,
        daemon_cancel: &CancelToken,
    ) -> Result<Self, crate::error::RecorderError> {
        let started = env.clock.read().ts;
        let (boot_id, boot_reading) = match BootId::read(&env.root) {
            Reading::Value(b) => (b.clone(), Reading::Value(b)),
            Reading::Unavailable(m) => (BootId("0".repeat(32)), Reading::Unavailable(m)),
        };
        let mut wcfg = WriterConfig::from_recorder(&settings.recorder);
        // The recorder drives checkpoints itself so their period can change while the session runs.
        wcfg.checkpoint_interval = Duration::from_secs(24 * 3600);
        if let Some(b) = env.segment_bytes {
            wcfg.segment_bytes = b;
        }
        let writer = env.store.create_session(
            NewSession {
                session: None,
                boot_id,
                ts: started,
                app_version: env.app_version.clone(),
                host: HostIdent::detect(&env.root),
                recorder_config: settings.recorder.clone(),
            },
            wcfg,
        )?;
        let id: SessionId = writer.id().clone();
        let live = Arc::new(SessionLive::new(id, started, boot_reading));
        if live.boot_id.is_unavailable() {
            live.note("the boot id could not be read: the session is stored with an all-zero boot id");
        }
        let cancel = daemon_cancel.child();
        let (tx, rx) = lag_channel::<WriterMsg>(WRITER_QUEUE);
        *live.tx_stats.lock() = Some(tx.clone());
        let emitter = Emitter::new(tx.clone(), cancel.clone(), Arc::clone(&live));
        let interval_ms = Arc::new(AtomicU64::new(settings.recorder.metrics_interval_ms));
        let wl = WriterLoop {
            writer,
            rx,
            live: Arc::clone(&live),
            clock: Arc::clone(&env.clock),
            checkpoint_every: Duration::from_secs(settings.recorder.checkpoint_interval_secs.max(1)),
            record_metrics: settings.recorder.record_metrics,
            session_cap: settings.recorder.max_session_bytes,
            interval_ms: Arc::clone(&interval_ms),
        };
        let writer_thread = spawn("hyp-writer", move || wl.run())?;
        let (pump_tx, pump_rx) = crossbeam_channel::unbounded();
        let limiters = Arc::new(Mutex::new(Vec::new()));
        let mut s = Self {
            live,
            emitter: emitter.clone(),
            env: env.clone(),
            cancel: cancel.clone(),
            writer: Some(writer_thread),
            pump_tx,
            producers: Vec::new(),
            events: None,
            limiters: Arc::clone(&limiters),
            interval_ms,
            caps: StartCaps { max_session_bytes: settings.recorder.max_session_bytes },
        };
        let spawned = s.spawn_producers(settings, pump_rx);
        if let Err(e) = spawned {
            let _ = s.stop(EndReason::CleanStop);
            return Err(e);
        }
        Ok(s)
    }

    fn spawn_producers(
        &mut self,
        settings: &Settings,
        pump_rx: crossbeam_channel::Receiver<PumpConfig>,
    ) -> Result<(), crate::error::RecorderError> {
        let env = self.env.clone();
        let pump = Pump {
            emitter: self.emitter.clone(),
            cancel: self.cancel.clone(),
            factory: Arc::clone(&env.factory),
            root: env.root.clone(),
            clock: Arc::clone(&env.clock),
            commands: pump_rx,
            initial: pump_config(settings),
        };
        self.producers.push(("pump", spawn("hyp-pump", move || pump.run())?));
        let wd = Watchdog {
            emitter: self.emitter.clone(),
            clock: Arc::clone(&env.clock),
            gap_cfg: env.gap_cfg,
            limiters: Arc::clone(&self.limiters),
        };
        self.producers.push(("watchdog", spawn("hyp-watchdog", move || wd.run())?));
        if let Some(inv) = env.inventory.clone() {
            let (em, c, clock) = (self.emitter.clone(), self.cancel.clone(), Arc::clone(&env.clock));
            let live = Arc::clone(&self.live);
            let every = (settings.inventory_check_secs > 0).then(|| Duration::from_secs(settings.inventory_check_secs));
            self.producers.push((
                "inventory",
                spawn("hyp-inventory", move || run_inventory(&inv, &em, &c, every, &live.inventory, &clock))?,
            ));
        }
        if let (Some(mgr), true) = (env.services.clone(), settings.service_poll_secs > 0) {
            let (em, c, clock) = (self.emitter.clone(), self.cancel.clone(), Arc::clone(&env.clock));
            let poll = Duration::from_secs(settings.service_poll_secs);
            self.producers
                .push(("services", spawn("hyp-services", move || run_service_tracker(&mgr, &em, &c, poll, &clock))?));
        }
        if settings.recorder.record_events {
            self.start_events(settings)?;
        }
        Ok(())
    }

    fn readers(&self) -> Vec<Arc<dyn EventSourceReader>> {
        match &self.env.event_sources {
            EventSourceSpec::None => Vec::new(),
            EventSourceSpec::Custom(v) => v.clone(),
            EventSourceSpec::System => {
                vec![
                    Arc::new(JournalReader::new(Arc::clone(&self.env.runner))),
                    Arc::new(KmsgFollower::new(&self.env.root)),
                ]
            }
        }
    }

    fn start_events(&mut self, settings: &Settings) -> Result<(), crate::error::RecorderError> {
        if self.events.is_some() {
            return Ok(());
        }
        let cancel = self.cancel.child();
        let mut threads = Vec::new();
        let mut statuses = Vec::new();
        let mut limiters = Vec::new();
        for reader in self.readers() {
            let name = reader.name().to_string();
            let status = Arc::new(Mutex::new(EventSourceStatus {
                name: name.clone(),
                following: false,
                unavailable: None,
                recorded: 0,
                suppressed: 0,
                filtered: 0,
                missed: 0,
            }));
            let limiter = Arc::new(Mutex::new(EventLimiter::new(name.clone(), settings.event_rate)));
            let ctx = FollowCtx {
                reader,
                emitter: self.emitter.clone(),
                cancel: cancel.clone(),
                status: Arc::clone(&status),
                limiter: Arc::clone(&limiter),
                poll: self.env.event_poll,
                min_severity: settings.event_min_severity,
                clock: Arc::clone(&self.env.clock),
            };
            threads.push(spawn(&format!("hyp-events-{name}"), move || run_follower(&ctx))?);
            statuses.push(status);
            limiters.push(limiter);
        }
        *self.live.event_sources.lock() = statuses;
        *self.limiters.lock() = limiters;
        self.events = Some(EventsRuntime { cancel, threads });
        Ok(())
    }

    fn stop_events(&mut self) {
        if let Some(ev) = self.events.take() {
            ev.cancel.cancel();
            let deadline = Instant::now() + Duration::from_secs(3);
            for t in ev.threads {
                if !join_bounded(t, deadline) {
                    self.live.note("an event follower did not stop in time and was detached");
                }
            }
            self.limiters.lock().clear();
        }
    }

    /// Applies a configuration change to the running session. Returns `(applied, deferred)`.
    ///
    /// A change the writer did not receive (its queue stayed full) is reported in `deferred` and rolled back
    /// in `settings` from `before`, so that the stored settings never claim what the session does not do.
    pub(crate) fn reconfigure(
        &mut self,
        changed: &[&'static str],
        before: &Settings,
        settings: &mut Settings,
    ) -> (Vec<String>, Vec<String>) {
        use std::sync::atomic::Ordering;
        let (mut applied, mut deferred) = (Vec::new(), Vec::new());
        let mut pump_touched = false;
        for field in changed {
            let r = settings.recorder.clone();
            match *field {
                "metrics_interval_ms" => {
                    self.interval_ms.store(r.metrics_interval_ms, Ordering::Relaxed);
                    pump_touched = true;
                    applied.push("metrics_interval_ms".to_string());
                }
                "collectors" => {
                    pump_touched = true;
                    applied.push("collectors".into());
                }
                "record_metrics" => {
                    pump_touched = true;
                    match self.emitter.send_within(WriterMsg::SetRecordMetrics(r.record_metrics), Duration::from_secs(2)) {
                        Ok(()) => applied.push("record_metrics".into()),
                        Err(_) => {
                            settings.recorder.record_metrics = before.recorder.record_metrics;
                            deferred.push("record_metrics: the writer queue is full; the change was not made, send it again".into());
                        }
                    }
                }
                "checkpoint_interval_secs" => {
                    let d = Duration::from_secs(r.checkpoint_interval_secs.max(1));
                    match self.emitter.send_within(WriterMsg::SetCheckpoint(d), Duration::from_secs(2)) {
                        Ok(()) => applied.push("checkpoint_interval_secs".into()),
                        Err(_) => {
                            settings.recorder.checkpoint_interval_secs = before.recorder.checkpoint_interval_secs;
                            deferred.push("checkpoint_interval_secs: the writer queue is full; the change was not made, send it again".into());
                        }
                    }
                }
                "record_events" => {
                    if r.record_events {
                        match self.start_events(&*settings) {
                            Ok(()) => applied.push("record_events".into()),
                            Err(e) => deferred.push(format!("record_events: {e}")),
                        }
                    } else {
                        self.stop_events();
                        applied.push("record_events".into());
                    }
                }
                "max_session_bytes" => {
                    if self
                        .emitter
                        .send_within(WriterMsg::SetSessionCap(r.max_session_bytes), Duration::from_secs(2))
                        .is_err()
                    {
                        settings.recorder.max_session_bytes = before.recorder.max_session_bytes;
                        deferred.push("max_session_bytes: the writer queue is full; the change was not made, send it again".into());
                        continue;
                    }
                    let looser = match (self.caps.max_session_bytes, r.max_session_bytes) {
                        (Some(_), None) => true,
                        (Some(old), Some(new)) => new > old,
                        (None, _) => false,
                    };
                    applied.push("max_session_bytes (recorder-enforced cap)".into());
                    if looser {
                        deferred.push("max_session_bytes: the store keeps enforcing the cap this session started with; a higher value applies from the next session".into());
                    }
                }
                "max_total_bytes" => {
                    applied.push("max_total_bytes (finished sessions are trimmed to the new cap)".into());
                    deferred.push("max_total_bytes: write-time enforcement inside the open session uses the cap it started with until the next session".into());
                }
                "retention_days" => applied.push("retention_days".into()),
                "min_free_bytes" => deferred.push("min_free_bytes: the free-space reserve is fixed when a session starts; it applies from the next session".into()),
                other => deferred.push(format!("{other}: not applicable to a running session")),
            }
        }
        if pump_touched {
            let _ = self.pump_tx.send(pump_config(settings));
        }
        (applied, deferred)
    }

    /// Ends the session: stops all producers, lets the writer drain, writes `SessionEnd`.
    pub(crate) fn stop(&mut self, reason: EndReason) -> Result<hypsicare_store::FinishReport, String> {
        self.cancel.cancel();
        self.stop_events();
        let deadline = Instant::now() + Duration::from_secs(5);
        for (name, h) in std::mem::take(&mut self.producers) {
            if !join_bounded(h, deadline) {
                tracing::warn!(thread = name, "producer thread did not stop in time; detached");
            }
        }
        // Producers are gone; what they queued is still ahead of this message.
        let never = CancelToken::new();
        let tx = self.live.tx_stats.lock().take();
        let sent = tx.is_some_and(|tx| tx.send(WriterMsg::Finish(reason), &never).is_ok());
        let Some(w) = self.writer.take() else { return Err("session already stopped".into()) };
        if !sent {
            tracing::warn!("the writer was already gone when the session was stopped");
        }
        match w.join() {
            Ok(WriterOutcome { report: Some(r), .. }) => Ok(r),
            Ok(WriterOutcome { error, .. }) => Err(error.unwrap_or_else(|| "the writer reported no result".into())),
            Err(_) => Err("the writer thread panicked".into()),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.writer.is_some() {
            let _ = self.stop(EndReason::CleanStop);
        }
    }
}

/// Which collectors a settings value selects, for tests and the CLI.
#[must_use]
pub fn collector_names(s: &Settings) -> Vec<&'static str> {
    s.collectors.iter().map(|k: &CollectorKind| k.name()).collect()
}
