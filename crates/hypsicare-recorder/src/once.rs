//! `hypsicared --once`: one sample of every collector plus an inventory snapshot, into a complete
//! session, then exit. For packaging smoke tests: it proves that the binary, the store and the collectors
//! work on this machine without leaving a daemon behind.

use crate::config::Settings;
use crate::error::RecorderError;
use crate::inventory::{InventoryProvider, SystemInventory};
use crate::lock::InstanceLock;
use crate::recorder::{InventorySpec, RecorderOptions};
use crate::writer::{MetricRegistry, append_batch};
use hypsicare_collect::Batch;
use hypsicare_core::{BootId, CancelToken, EndReason, HostIdent, Reading, Record, SessionId, Timestamp};
use hypsicare_store::{AppendOutcome, NewSession, Store, WriterConfig};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;

/// What [`run_once`] recorded.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OnceReport {
    /// The session written.
    pub session: SessionId,
    /// Collectors that produced a batch.
    pub collectors: Vec<String>,
    /// Collectors that could not start, with the reason.
    pub collectors_unavailable: Vec<String>,
    /// Metrics in the batch.
    pub metrics: usize,
    /// Of those, how many had a value (the rest are `Unavailable` with a reason).
    pub metrics_with_value: usize,
    /// Whether an inventory snapshot was stored.
    pub inventory: bool,
    /// Why there is no inventory, if there is none.
    pub inventory_error: Option<String>,
    /// Whether the session ended with a `SessionEnd` record.
    pub clean_end: bool,
}

/// Takes one sample batch per collector (after a short priming read so rates have a window) and one
/// inventory snapshot, writes them as a complete session and ends it.
///
/// # Errors
/// [`RecorderError`] if the store cannot be opened or another recorder is running.
pub fn run_once(opts: &RecorderOptions) -> Result<OnceReport, RecorderError> {
    let settings: &Settings = &opts.settings;
    opts.paths.ensure_dirs()?;
    let _lock = InstanceLock::acquire(&opts.paths.recorder_lock())?;
    let store = opts.store.clone().unwrap_or_else(|| Store::new(&opts.paths));
    let boot = BootId::read(&opts.sys_root).value().cloned().unwrap_or_else(|| BootId("0".repeat(32)));
    let mut wcfg = WriterConfig::from_recorder(&settings.recorder);
    wcfg.checkpoint_interval = Duration::from_secs(3600);
    let mut w = store.create_session(
        NewSession {
            session: None,
            boot_id: boot,
            ts: Timestamp::now(),
            app_version: opts.app_version.clone(),
            host: HostIdent::detect(&opts.sys_root),
            recorder_config: settings.recorder.clone(),
        },
        wcfg,
    )?;
    let mut reg = MetricRegistry::default();
    let (mut names, mut unavailable) = (Vec::new(), Vec::new());
    let mut collectors = Vec::new();
    for kind in &settings.collectors {
        match (opts.collector_factory)(*kind, &opts.sys_root) {
            Some(c) => collectors.push(c),
            None => unavailable.push(format!("{}: cannot run on this machine", kind.name())),
        }
    }
    for c in &mut collectors {
        let _ = c.sample(); // primes counters; rate metrics have no value before the second read
    }
    std::thread::sleep(Duration::from_millis(250));
    let (mut metrics, mut with_value) = (0, 0);
    for (seq, c) in collectors.iter_mut().enumerate() {
        let ts = Timestamp::now();
        let samples = c.sample();
        metrics += samples.len();
        with_value += samples.iter().filter(|s| matches!(s.value, Reading::Value(_))).count();
        let batch = Batch { collector: c.name(), seq: seq as u64, ts, samples, new_metrics: c.describe() };
        if matches!(append_batch(&mut w, &mut reg, &batch)?, Some(AppendOutcome::Written)) {
            names.push(c.name().to_string());
        }
    }
    let provider: Option<Arc<dyn InventoryProvider>> = match &opts.inventory {
        InventorySpec::None => None,
        InventorySpec::Custom(p) => Some(Arc::clone(p)),
        InventorySpec::System => Some(Arc::new(SystemInventory::new(opts.sys_root.clone(), Arc::clone(&opts.runner)))),
    };
    let (mut inventory, mut inventory_error) = (false, None);
    match provider {
        Some(p) => match p.snapshot(&CancelToken::new()) {
            Ok(o) => {
                inventory = matches!(w.append(&Record::Inventory(o))?, AppendOutcome::Written);
            }
            Err(e) => inventory_error = Some(e),
        },
        None => inventory_error = Some("inventory disabled".into()),
    }
    let id = w.id().clone();
    let report = w.finish(EndReason::CleanStop)?;
    Ok(OnceReport {
        session: id,
        collectors: names,
        collectors_unavailable: unavailable,
        metrics,
        metrics_with_value: with_value,
        inventory,
        inventory_error,
        clean_end: report.session_end_written,
    })
}
