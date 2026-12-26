//! The pump: owns the sampler, forwards batches to the writer, and watches the collectors' health.

use crate::clock::Clock;
use crate::collectors::{CollectorFactory, NetMonitorCollector};
use crate::config::CollectorKind;
use crate::live::Emitter;
use crate::status::CollectorStatus;
use crate::writer::WriterMsg;
use crossbeam_channel::Receiver;
use hypsicare_collect::{Sampler, SamplerConfig, SamplerHandle};
use hypsicare_core::{CancelToken, SysRoot, Timestamp};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Batches the collectors may queue for the writer before they have to wait (about ten seconds of data
/// for six collectors at one sample per second).
pub(crate) const LAG_CAPACITY: usize = 64;

/// What the sampler should be doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PumpConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub collectors: Vec<CollectorKind>,
    pub net_monitor: bool,
    pub net_probes: bool,
}

pub(crate) struct Pump {
    pub emitter: Emitter,
    pub cancel: CancelToken,
    pub factory: CollectorFactory,
    pub root: SysRoot,
    pub clock: Arc<dyn Clock>,
    pub commands: Receiver<PumpConfig>,
    pub initial: PumpConfig,
}

struct Running {
    handle: SamplerHandle,
    cfg: PumpConfig,
}

impl Pump {
    fn start(&self, cfg: &PumpConfig) -> Option<Running> {
        if !cfg.enabled {
            return None;
        }
        let mut sampler =
            Sampler::new(SamplerConfig { interval: cfg.interval, live_capacity: 1, lag_capacity: Some(LAG_CAPACITY) });
        let mut unavailable = Vec::new();
        let mut count = 0;
        for kind in &cfg.collectors {
            match (self.factory)(*kind, &self.root) {
                Some(c) => {
                    sampler = sampler.with_boxed(c);
                    count += 1;
                }
                None => unavailable.push((*kind, "this collector cannot run on this machine".to_string())),
            }
        }
        if cfg.net_monitor {
            sampler = sampler.with(NetMonitorCollector::new(&self.root, cfg.net_probes, self.emitter.clone()));
            count += 1;
        }
        *self.emitter.live().collectors_unavailable.lock() = unavailable;
        if count == 0 {
            self.emitter.live().note("no collector could be started: metrics are not recorded");
            return None;
        }
        match sampler.start(&self.cancel) {
            Ok(handle) => Some(Running { handle, cfg: cfg.clone() }),
            Err(e) => {
                self.emitter.live().note(format!("cannot start the sampler: {e}"));
                None
            }
        }
    }

    fn stop(&self, r: Running) {
        let detached = r.handle.join();
        if detached > 0 {
            self.emitter.live().note(format!(
                "{} still inside a read at shutdown and {} detached",
                crate::counted(detached, "collector thread was", "collector threads were"),
                if detached == 1 { "was" } else { "were" }
            ));
        }
    }

    /// Thread body.
    pub(crate) fn run(self) {
        let mut cfg = self.initial.clone();
        let mut running = self.start(&cfg);
        let mut last_overhead = Instant::now();
        let mut skipped: HashMap<&'static str, u64> = HashMap::new();
        let mut last_ts: HashMap<&'static str, Timestamp> = HashMap::new();
        loop {
            if self.cancel.is_cancelled() {
                break;
            }
            while let Ok(new) = self.commands.try_recv() {
                let restart = running.as_ref().map(|r| &r.cfg).is_none_or(|old| {
                    old.enabled != new.enabled
                        || old.collectors != new.collectors
                        || old.net_monitor != new.net_monitor
                        || old.net_probes != new.net_probes
                });
                if restart {
                    if let Some(r) = running.take() {
                        self.stop(r);
                    }
                    running = self.start(&new);
                    skipped.clear();
                } else if let Some(r) = running.as_mut() {
                    r.handle.set_interval(new.interval);
                    r.cfg = new.clone();
                }
                cfg = new;
            }
            let Some(r) = running.as_ref() else {
                if self.cancel.sleep(Duration::from_millis(50)) {
                    break;
                }
                continue;
            };
            let Some(lag) = r.handle.lag() else { break };
            match lag.recv_timeout(Duration::from_millis(100)) {
                Ok(Some(batch)) => {
                    last_ts.insert(batch.collector, batch.ts);
                    if !self.emitter.send(WriterMsg::Batch(batch)) && self.cancel.is_cancelled() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if last_overhead.elapsed() >= Duration::from_secs(1) {
                last_overhead = Instant::now();
                self.publish_overhead(r, &cfg, &mut skipped, &last_ts);
            }
        }
        if let Some(r) = running.take() {
            self.stop(r);
        }
    }

    fn publish_overhead(
        &self,
        r: &Running,
        cfg: &PumpConfig,
        skipped: &mut HashMap<&'static str, u64>,
        last_ts: &HashMap<&'static str, Timestamp>,
    ) {
        let o = r.handle.overhead();
        let live = self.emitter.live();
        live.collector_lagged.store(o.lag.map_or(0, |l| l.lagged_sends), Ordering::Relaxed);
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        *live.collectors.lock() = o
            .collectors
            .iter()
            .map(|c| CollectorStatus {
                name: c.name.to_string(),
                cycles: c.cycles,
                panics: c.panics,
                overruns: c.overruns,
                last_ms: ms(c.last_duration),
                mean_ms: ms(c.mean_duration),
                max_ms: ms(c.max_duration),
            })
            .collect();
        for c in &o.collectors {
            let before = skipped.insert(c.name, c.skipped_ticks).unwrap_or(0);
            if c.skipped_ticks > before {
                let n = c.skipped_ticks - before;
                let to = self.clock.read().ts;
                let from = last_ts.get(c.name).copied().unwrap_or(to);
                self.emitter.gap(
                    from,
                    to,
                    format!(
                        "collector `{}` took longer than its {} ms interval: {} skipped (overload)",
                        c.name,
                        cfg.interval.as_millis(),
                        crate::counted(n, "sample tick was", "sample ticks were")
                    ),
                );
            }
        }
    }
}
