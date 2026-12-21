//! Everything that feeds the recording besides the sampler: event followers and storms, service changes,
//! inventory snapshots, the network monitor, suspend gaps (injected clock), a full disk (injected store I/O),
//! and what a restart says about an unterminated session.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use hypsicare_core::{
    CancelToken, EndReason, Event, EventOrigin, EventSource, Missing, Opaque, Reading, Record, Severity, Timestamp,
};
use hypsicare_recorder::client::{ReconnectingClient, RecorderClient};
use hypsicare_recorder::clock::ManualClock;
use hypsicare_recorder::config::EventRate;
use hypsicare_recorder::inventory::InventoryProvider;
use hypsicare_recorder::recorder::{InventorySpec, Recorder, ServiceSpec};
use hypsicare_recorder::session::EventSourceSpec;
use hypsicare_store::io::testing::LimitedIo;
use hypsicare_store::{SessionState, Store, WriterMode};
use hypsicare_sysmgmt::events::{EventBatch, EventQuery, EventSourceReader, FollowSummary};
use hypsicare_sysmgmt::services::{
    ActionOutcome, ActiveState, InitSystem, LoadState, ResourceUse, RestartHistory, ServiceAction, ServiceError,
    ServiceManager, ServiceRequest, ServiceScope, ServiceUnit, StartupState, UnitDetails,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

fn event(sev: Severity, unit: &str, message: &str, i: u64) -> Event {
    let mut e =
        Event::new(Timestamp::now(), sev, EventSource::Journal, message, EventOrigin::new("script", format!("s{i}")));
    e.unit = Some(unit.to_string());
    e
}

/// A followable source fed by the test.
#[derive(Default)]
struct Script {
    queue: Mutex<VecDeque<Event>>,
    follow_supported: AtomicBool,
}

impl Script {
    fn new(follow: bool) -> Arc<Self> {
        Arc::new(Self { queue: Mutex::default(), follow_supported: AtomicBool::new(follow) })
    }
    fn push(&self, e: Event) {
        self.queue.lock().push_back(e);
    }
}

impl EventSourceReader for Script {
    fn name(&self) -> &str {
        "script"
    }
    fn read(&self, _q: &EventQuery, _c: &CancelToken) -> Reading<EventBatch> {
        Reading::Unavailable(Missing::unsupported("scripted source"))
    }
    fn follow(
        &self,
        _q: &EventQuery,
        cancel: &CancelToken,
        poll: Duration,
        sink: &mut dyn FnMut(Event) -> bool,
    ) -> Reading<FollowSummary> {
        if !self.follow_supported.load(Ordering::SeqCst) {
            return Reading::Unavailable(Missing::permission_denied("the scripted source is closed to this user"));
        }
        let mut delivered = 0;
        loop {
            loop {
                let next = self.queue.lock().pop_front();
                let Some(e) = next else { break };
                delivered += 1;
                if !sink(e) {
                    return Reading::Value(FollowSummary {
                        delivered,
                        polls: 0,
                        last_cursor: None,
                        cancelled: false,
                        malformed: 0,
                    });
                }
            }
            if cancel.sleep(poll) {
                return Reading::Value(FollowSummary {
                    delivered,
                    polls: 0,
                    last_cursor: None,
                    cancelled: true,
                    malformed: 0,
                });
            }
        }
    }
}

fn events_of(records: &[Record]) -> Vec<&Event> {
    records.iter().filter_map(|r| if let Record::Event(e) = r { Some(e) } else { None }).collect()
}

#[test]
fn events_are_filtered_rate_limited_with_a_visible_summary_and_errors_keep_their_own_budget() {
    let _g = serial();
    let env = TestEnv::new();
    let script = Script::new(true);
    let mut o = env.options();
    o.event_sources = EventSourceSpec::Custom(vec![script.clone()]);
    o.settings.recorder.record_events = true;
    o.settings.event_rate = EventRate { per_sec: 2.0, burst: 10, summary_interval_ms: 300 };
    let rec = Recorder::start(o).expect("start");

    script.push(event(Severity::Debug, "chatty.service", "debug noise below the minimum severity", 0));
    script.push(event(Severity::Warning, "a.service", "first real warning", 1));
    for i in 0..500 {
        script.push(event(Severity::Warning, "noisy.service", &format!("storm line {i}"), 100 + i));
    }
    wait_until("storm suppressed", Duration::from_secs(5), || {
        rec.status().event_sources.first().is_some_and(|s| s.suppressed >= 300)
    });
    // Errors are budgeted separately from warnings: one still gets through in the middle of a storm.
    let recorded_before = rec.status().event_sources[0].recorded;
    script.push(event(Severity::Error, "noisy.service", "a real error amid the storm", 9000));
    wait_until("error recorded", Duration::from_secs(5), || {
        rec.status().event_sources.first().is_some_and(|s| s.recorded > recorded_before)
    });
    // Let a summary be flushed.
    std::thread::sleep(Duration::from_millis(900));
    let st = rec.status();
    let src = &st.event_sources[0];
    assert!(src.following && src.unavailable.is_none(), "{src:?}");
    assert!(src.filtered >= 1, "{src:?}");
    assert!(src.suppressed >= 300, "{src:?}");
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.problems.is_empty(), "{report:?}");

    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let recs = all_records(&reader);
    let evs = events_of(&recs);
    let from_script: Vec<_> = evs.iter().filter(|e| e.origin.kind == "script").collect();
    assert!(from_script.iter().all(|e| !e.message.contains("debug noise")), "below-minimum events are filtered");
    assert!(from_script.iter().any(|e| e.message == "first real warning"));
    assert!(from_script.iter().any(|e| e.message.contains("a real error")), "the error was recorded");
    assert!(from_script.len() < 60, "a storm is not written line by line: {} events", from_script.len());
    let summaries: Vec<_> = evs.iter().filter(|e| e.component.as_deref() == Some("event-rate-limit")).collect();
    assert!(!summaries.is_empty(), "suppression is announced in the recording");
    assert!(
        summaries.iter().all(|e| e.message.contains("event storm") && e.message.contains("noisy.service")),
        "{:?}",
        summaries[0].message
    );
}

#[test]
fn an_unavailable_event_source_is_said_so_in_status_and_in_the_recording() {
    let _g = serial();
    let env = TestEnv::new();
    let script = Script::new(false);
    let mut o = env.options();
    o.event_sources = EventSourceSpec::Custom(vec![script]);
    o.settings.recorder.record_events = true;
    let rec = Recorder::start(o).expect("start");
    wait_until("unavailable shown", Duration::from_secs(5), || {
        rec.status().event_sources.first().is_some_and(|s| s.unavailable.is_some())
    });
    let st = rec.status();
    assert!(!st.event_sources[0].following);
    assert!(st.event_sources[0].unavailable.as_deref().unwrap().contains("permission"), "{:?}", st.event_sources[0]);
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let recs = all_records(&reader);
    let evs = events_of(&recs);
    assert!(
        evs.iter()
            .any(|e| e.message.contains("cannot be followed") && e.message.contains("missing from the recording")),
        "the recording itself says the source is missing"
    );
}

/// A service manager whose units the test can change.
struct Units {
    units: Mutex<Vec<ServiceUnit>>,
}

fn unit(name: &str, active: ActiveState, sub: &str) -> ServiceUnit {
    ServiceUnit {
        name: name.into(),
        scope: ServiceScope::System,
        unit_type: "service".into(),
        description: String::new(),
        load: Reading::Value(LoadState::Loaded),
        active: Reading::Value(active),
        sub: Reading::Value(sub.into()),
        startup: Reading::Value(StartupState::Enabled),
    }
}

fn nope<T>() -> Reading<T> {
    Reading::Unavailable(Missing::unsupported("test double"))
}

impl ServiceManager for Units {
    fn init_system(&self) -> InitSystem {
        InitSystem::Unknown
    }
    fn list_units(&self, scope: ServiceScope) -> Reading<Vec<ServiceUnit>> {
        if scope == ServiceScope::System { Reading::Value(self.units.lock().clone()) } else { nope() }
    }
    fn unit_details(&self, _s: ServiceScope, _n: &str) -> Reading<UnitDetails> {
        nope()
    }
    fn resource_use(&self, _s: ServiceScope, _n: &[String]) -> Reading<Vec<(String, ResourceUse)>> {
        nope()
    }
    fn restart_history(&self, _s: ServiceScope, _n: &str, _l: usize, _c: &CancelToken) -> Reading<RestartHistory> {
        nope()
    }
    fn related_logs(&self, _s: ServiceScope, _n: &str, _l: usize, _c: &CancelToken) -> Reading<Vec<Event>> {
        nope()
    }
    fn plan(&self, _r: &ServiceRequest) -> Result<ServiceAction, ServiceError> {
        Err(ServiceError::Unsupported("read-only".into()))
    }
    fn execute(&self, _a: &ServiceAction, _c: &CancelToken) -> Result<ActionOutcome, ServiceError> {
        Err(ServiceError::Unsupported("read-only".into()))
    }
}

#[test]
fn service_state_changes_are_recorded_after_a_baseline() {
    let _g = serial();
    let env = TestEnv::new();
    let mgr = Arc::new(Units {
        units: Mutex::new(vec![
            unit("sshd.service", ActiveState::Active, "running"),
            unit("cups.service", ActiveState::Active, "running"),
        ]),
    });
    let mut o = env.options();
    o.services = ServiceSpec::Custom(mgr.clone());
    o.settings.service_poll_secs = 1;
    let rec = Recorder::start(o).expect("start");
    std::thread::sleep(Duration::from_millis(1300)); // the baseline poll has happened
    {
        let mut u = mgr.units.lock();
        u[0] = unit("sshd.service", ActiveState::Failed, "failed");
        u.remove(1);
        u.push(unit("new.service", ActiveState::Active, "running"));
    }
    wait_until("changes seen", Duration::from_secs(6), || {
        rec.status().session.is_some_and(|s| s.records_by_kind.iter().any(|(k, n)| k == "service_change" && *n >= 3))
    });
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let changes: Vec<(String, String, String)> = all_records(&reader)
        .into_iter()
        .filter_map(|r| match r {
            Record::ServiceChange { unit, from, to, .. } => Some((unit, from, to)),
            _ => None,
        })
        .collect();
    assert!(changes.contains(&("sshd.service".into(), "active/running".into(), "failed/failed".into())), "{changes:?}");
    assert!(changes.contains(&("cups.service".into(), "active/running".into(), "absent".into())), "{changes:?}");
    assert!(
        changes.iter().any(|(u, f, t)| u == "new.service" && f == "absent" && t == "active/running"),
        "{changes:?}"
    );
    assert_eq!(changes.len(), 3, "the baseline itself is not a change: {changes:?}");
}

struct Inventory {
    fp: AtomicU64,
    snapshots: AtomicU64,
    fail: AtomicBool,
}

impl InventoryProvider for Inventory {
    fn fingerprint(&self) -> Option<u64> {
        Some(self.fp.load(Ordering::SeqCst))
    }
    fn snapshot(&self, _c: &CancelToken) -> Result<Opaque, String> {
        let n = self.snapshots.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail.load(Ordering::SeqCst) {
            return Err("lspci is not installed".into());
        }
        Ok(Opaque::new(
            "hypsicare.inventory/1",
            serde_json::json!({ "snapshot": n, "fp": self.fp.load(Ordering::SeqCst) }),
        ))
    }
}

#[test]
fn inventory_is_taken_at_start_and_again_when_the_fingerprint_changes_and_failures_are_visible() {
    let _g = serial();
    let env = TestEnv::new();
    let inv = Arc::new(Inventory { fp: AtomicU64::new(1), snapshots: AtomicU64::new(0), fail: AtomicBool::new(false) });
    let mut o = env.options();
    o.inventory = InventorySpec::Custom(inv.clone());
    o.settings.inventory_check_secs = 1;
    let rec = Recorder::start(o).expect("start");
    wait_until("first snapshot", Duration::from_secs(5), || rec.status().inventory.snapshots >= 1);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(inv.snapshots.load(Ordering::SeqCst), 1, "an unchanged machine is not re-inventoried");
    inv.fp.store(2, Ordering::SeqCst);
    wait_until("second snapshot", Duration::from_secs(5), || rec.status().inventory.snapshots >= 2);
    inv.fp.store(3, Ordering::SeqCst);
    inv.fail.store(true, Ordering::SeqCst);
    wait_until("failure shown", Duration::from_secs(5), || rec.status().inventory.last_error.is_some());
    assert!(rec.status().inventory.last_error.unwrap().contains("lspci"));
    let _ = rec.stop(EndReason::CleanStop);

    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let recs = all_records(&reader);
    let snaps: Vec<_> = recs.iter().filter(|r| matches!(r, Record::Inventory(_))).collect();
    assert_eq!(snaps.len(), 2);
    assert!(
        events_of(&recs).iter().any(|e| e.message.contains("inventory snapshot")
            && e.message.contains("failed")
            && e.message.contains("lspci")),
        "the failure is in the recording, not only in the log"
    );
}

#[test]
fn network_monitor_runs_as_a_collector_when_enabled_and_never_probes_by_default() {
    let _g = serial();
    let env = TestEnv::new();
    let mut o = env.options();
    o.settings.net_monitor = true;
    o.settings.net_monitor_probes = false;
    let rec = Recorder::start(o).expect("start");
    wait_until("netmonitor cycles", Duration::from_secs(6), || {
        rec.status().collectors.iter().any(|c| c.name == "netmonitor" && c.cycles >= 2)
    });
    let st = rec.status();
    assert!(st.collectors_unavailable.is_empty(), "{:?}", st.collectors_unavailable);
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let table = reader.metric_table();
    assert!(
        table.iter().any(|(_, d)| d.id.as_str().starts_with("net.")),
        "the monitor's metrics are in the metric table"
    );
}

#[test]
fn a_suspend_is_recorded_as_a_gap_that_says_suspend_and_a_wall_step_is_not_a_gap() {
    let _g = serial();
    let env = TestEnv::new();
    let clock = Arc::new(ManualClock::new());
    let mut o = env.options();
    o.clock = clock.clone();
    let rec = Recorder::start(o).expect("start");
    wait_until("recording", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });
    clock.suspend(Duration::from_secs(90));
    wait_until("gap recorded", Duration::from_secs(5), || rec.status().session.is_some_and(|s| s.gaps_recorded >= 1));
    clock.step_wall(-7_000);
    wait_until("wall step noticed", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.records_by_kind.iter().any(|(k, n)| k == "event" && *n >= 1))
    });
    let _ = rec.stop(EndReason::CleanStop);

    let store = env.store();
    let reader = open(&store, &newest_session(&store).id);
    let recs = all_records(&reader);
    let gaps: Vec<_> = recs
        .iter()
        .filter_map(|r| if let Record::Gap { from, to, reason } = r { Some((from, to, reason)) } else { None })
        .collect();
    let suspend = gaps.iter().find(|(_, _, r)| r.contains("suspended")).expect("a suspend gap");
    let span_s = suspend.1.wall_delta_ms(suspend.0) / 1000;
    assert!((85..=100).contains(&span_s), "the gap spans the simulated sleep: {span_s} s");
    assert!(suspend.2.contains("about 9"), "the reason names the duration: {}", suspend.2);
    assert_eq!(gaps.iter().filter(|(_, _, r)| r.contains("suspended")).count(), 1, "one suspend, one gap: {gaps:?}");
    let evs = events_of(&recs);
    assert!(evs.iter().any(|e| e.message.contains("wall clock was stepped backward")), "the step is an event");
    assert!(!gaps.iter().any(|(_, _, r)| r.contains("-7")), "a wall step is not a hole in the data");
}

#[test]
fn a_full_disk_degrades_visibly_keeps_events_and_recovers() {
    let _g = serial();
    let env = TestEnv::new();
    let (io, limits) = LimitedIo::new();
    let mut o = env.options();
    o.store = Some(Store::new(&env.paths).with_io(io));
    o.settings.recorder.min_free_bytes = 10 * 1024 * 1024;
    limits.set_free(1 << 40);
    let rec = Recorder::start(o).expect("start");
    let mode = || rec.status().session.map(|s| s.writer_mode);
    wait_until("recording normally", Duration::from_secs(5), || {
        mode() == Some(WriterMode::Normal) && rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });

    // Below the reserve but not hopeless: events only.
    limits.set_free(8 * 1024 * 1024);
    wait_until("events-only", Duration::from_secs(6), || matches!(mode(), Some(WriterMode::EventsOnly(_))));
    let st = rec.status();
    let sess = st.session.as_ref().unwrap();
    assert!(!sess.degradations.is_empty(), "the status says why: {sess:?}");
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    c.annotate("written while the disk is nearly full").expect("annotation still accepted");

    // Almost nothing left: only gaps and the end marker.
    limits.set_free(1024);
    wait_until("stopped", Duration::from_secs(6), || matches!(mode(), Some(WriterMode::Stopped(_))));

    // Back to normal.
    limits.set_free(1 << 40);
    wait_until("recovered", Duration::from_secs(8), || mode() == Some(WriterMode::Normal));
    let before = rec.status().session.unwrap().records_by_kind.iter().find(|(k, _)| k == "metrics").map_or(0, |x| x.1);
    wait_until("metrics resume", Duration::from_secs(5), || {
        rec.status()
            .session
            .is_some_and(|s| s.records_by_kind.iter().find(|(k, _)| k == "metrics").is_some_and(|x| x.1 > before))
    });
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");

    let store = env.store();
    let info = newest_session(&store);
    assert_eq!(info.state(), SessionState::EndedCleanly(EndReason::CleanStop));
    let recs = all_records(&open(&store, &info.id));
    let evs = events_of(&recs);
    assert!(
        evs.iter().any(|e| e.message.contains("written while the disk is nearly full")),
        "the annotation made it to disk"
    );
    assert!(recs.iter().any(|r| matches!(r, Record::Gap { .. })), "what was lost is marked as a gap");
}

#[test]
fn a_write_failure_does_not_take_the_daemon_down() {
    let _g = serial();
    let env = TestEnv::new();
    let (io, limits) = LimitedIo::new();
    let mut o = env.options();
    o.store = Some(Store::new(&env.paths).with_io(io));
    let rec = Recorder::start(o).expect("start");
    wait_until("recording", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });
    limits.set_budget(0); // every write now fails with ENOSPC
    wait_until("the failure is visible in the status", Duration::from_secs(8), || {
        rec.status().session.is_some_and(|s| {
            s.records_buffered.value().is_some_and(|n| *n > 0)
                || s.records_dropped.value().is_some_and(|n| *n > 0)
                || !s.degradations.is_empty()
        })
    });
    let mut c = RecorderClient::connect_paths(&env.paths).unwrap();
    let st = c.status().expect("the control socket still answers");
    assert!(st.session.is_some());
    assert_eq!(st.state, hypsicare_recorder::status::DaemonState::Recording);
    limits.set_budget(u64::MAX / 2);
    let report = rec.stop(EndReason::CleanStop);
    // However the writer coped, the daemon stopped on request and said what happened.
    assert!(report.session.is_some());
}

#[test]
fn restart_reports_unterminated_sessions_never_as_a_crash_and_ignores_clean_ones() {
    let _g = serial();
    let env = TestEnv::new();
    let store = env.store();
    let new_session = |store: &Store| {
        store
            .create_session(
                hypsicare_store::NewSession {
                    session: None,
                    boot_id: fixture_boot_id(),
                    ts: Timestamp::now(),
                    app_version: "old".into(),
                    host: hypsicare_core::HostIdent::detect(&env.root()),
                    recorder_config: fast_config(),
                },
                hypsicare_store::WriterConfig::default(),
            )
            .expect("create")
    };
    // One session that ended cleanly, then two that were left without an end marker (their writers vanish).
    let clean = new_session(&store);
    clean.finish(EndReason::CleanStop).expect("finish");
    std::thread::sleep(Duration::from_millis(20));
    let lost1 = new_session(&store);
    drop(lost1);
    std::thread::sleep(Duration::from_millis(20));
    let mut lost2 = new_session(&store);
    lost2.append(&numbered_event()).expect("append");
    let lost2_id = lost2.id().clone();
    drop(lost2);

    let rec = Recorder::start(env.options()).expect("start");
    let st = rec.status();
    let prev = st.previous_session.as_ref().expect("an unterminated session is reported");
    assert_eq!(prev.id, lost2_id, "the newest one is named");
    assert_eq!(prev.unterminated_total, 2);
    assert_eq!(prev.same_boot, Reading::Value(true));
    assert!(prev.last_record_ms.value().is_some());
    assert!(prev.note.contains("does not show"), "{}", prev.note);
    assert_ne!(st.session.as_ref().unwrap().id, lost2_id, "recording continues in a new session");
    let _ = rec.stop(EndReason::CleanStop);
    // The old sessions were not modified by being reported.
    let all = sessions(&store);
    assert_eq!(all.iter().filter(|i| i.state() == SessionState::Unterminated).count(), 2);

    // Without any unterminated session there is nothing to report.
    let env2 = TestEnv::new();
    let rec = Recorder::start(env2.options()).expect("start");
    assert!(rec.status().previous_session.is_none());
    let _ = rec.stop(EndReason::CleanStop);
}

fn numbered_event() -> Record {
    Record::Event(event(Severity::Info, "x.service", "last thing recorded", 1))
}

#[test]
fn reconnecting_client_survives_a_daemon_restart_and_never_replays_writes() {
    let _g = serial();
    let env = TestEnv::new();
    let rec = Recorder::start(env.options()).expect("start");
    let mut rc = ReconnectingClient::for_paths(&env.paths);
    assert!(rc.status().is_ok());
    let _ = rec.stop(EndReason::CleanStop);
    // The daemon is gone: reads fail clearly, and a write is reported as failed rather than queued.
    assert!(rc.status().is_err());
    assert!(rc.annotate("nobody is listening").is_err());
    // A new daemon on the same paths: the same client object works again without being rebuilt.
    let rec2 = Recorder::start(env.options()).expect("restart");
    wait_until("reconnect", Duration::from_secs(5), || rc.status().is_ok());
    rc.annotate("after the restart").expect("write after reconnect");
    let _ = rec2.stop(EndReason::CleanStop);
    let store = env.store();
    let all = sessions(&store);
    assert_eq!(all.len(), 2);
    let notes: Vec<String> = all
        .iter()
        .flat_map(|i| all_records(&open(&store, &i.id)))
        .filter_map(|r| match r {
            Record::Event(e) if e.component.as_deref() == Some("annotation") => Some(e.message),
            _ => None,
        })
        .collect();
    assert_eq!(notes, vec!["after the restart".to_string()], "the failed write was not replayed later");
}

/// A cleanly ended session of about `kib` KiB, as an earlier run would have left it.
fn old_session(env: &TestEnv, kib: usize, tag: &str) -> hypsicare_core::SessionId {
    let store = env.store();
    let mut w = store
        .create_session(
            hypsicare_store::NewSession {
                session: None,
                boot_id: fixture_boot_id(),
                ts: Timestamp::now(),
                app_version: "old".into(),
                host: hypsicare_core::HostIdent::detect(&env.root()),
                recorder_config: fast_config(),
            },
            hypsicare_store::WriterConfig::default(),
        )
        .expect("create");
    let pad = "p".repeat(2000);
    for i in 0..kib / 2 {
        w.append(&Record::Event(event(Severity::Info, "old.service", &format!("{tag} {i} {pad}"), i as u64)))
            .expect("append");
    }
    let id = w.id().clone();
    w.finish(EndReason::CleanStop).expect("finish");
    std::thread::sleep(Duration::from_millis(15)); // distinct start times
    id
}

fn store_bytes(env: &TestEnv) -> u64 {
    fn walk(p: &std::path::Path) -> u64 {
        std::fs::read_dir(p)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .map(|e| match e.metadata() {
                        Ok(m) if m.is_dir() => walk(&e.path()),
                        Ok(m) => m.len(),
                        Err(_) => 0,
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    walk(&env.paths.sessions_dir())
}

#[test]
fn a_session_that_starts_on_a_full_store_makes_room_first_oldest_sessions_go() {
    let _g = serial();
    let env = TestEnv::new();
    let old: Vec<_> = (0..6).map(|i| old_session(&env, 100, &format!("old{i}"))).collect();
    assert!(store_bytes(&env) > 550 * 1024);
    let mut o = env.options();
    o.settings.recorder.max_total_bytes = Some(300 * 1024);
    o.settings.recorder.max_session_bytes = Some(300 * 1024);
    let rec = Recorder::start(o).expect("start");
    let st = rec.status();
    assert_eq!(st.session.as_ref().unwrap().writer_mode, WriterMode::Normal, "the new session is not born degraded");
    let remaining: Vec<_> = sessions(&env.store()).into_iter().map(|i| i.id).collect();
    assert!(!remaining.contains(&old[0]) && !remaining.contains(&old[1]), "the oldest went first: {remaining:?}");
    assert!(remaining.contains(&old[5]), "the newest old one is kept while it fits");
    assert!(store_bytes(&env) <= 360 * 1024, "{} B on disk", store_bytes(&env));
    // Retention never touches the session being written.
    assert!(remaining.contains(&st.session.unwrap().id));
    let _ = rec.stop(EndReason::CleanStop);
}

/// A journal-like source: its first follow delivers one entry and then fails (an outage), the second must be
/// asked to resume after that entry's cursor.
struct Flaky {
    asked: Mutex<Vec<Option<String>>>,
}

impl EventSourceReader for Flaky {
    fn name(&self) -> &str {
        "journal"
    }
    fn read(&self, _q: &EventQuery, _c: &CancelToken) -> Reading<EventBatch> {
        Reading::Unavailable(Missing::unsupported("scripted source"))
    }
    fn follow(
        &self,
        q: &EventQuery,
        cancel: &CancelToken,
        poll: Duration,
        sink: &mut dyn FnMut(Event) -> bool,
    ) -> Reading<FollowSummary> {
        let n = {
            let mut asked = self.asked.lock();
            asked.push(q.after_cursor.clone());
            asked.len()
        };
        let mk = |msg: &str, cursor: &str| {
            Event::new(
                Timestamp::now(),
                Severity::Error,
                EventSource::Journal,
                msg,
                EventOrigin::new("journal", cursor),
            )
        };
        if n == 1 {
            sink(mk("before the outage", "s=a;i=1"));
            return Reading::Unavailable(Missing::permission_denied("journalctl failed three times"));
        }
        sink(mk("after the outage", "s=a;i=2"));
        while !cancel.sleep(poll) {}
        Reading::Value(FollowSummary { delivered: 1, polls: 0, last_cursor: None, cancelled: true, malformed: 0 })
    }
}

#[test]
fn a_restarted_journal_follow_resumes_after_the_last_cursor_so_nothing_logged_in_the_outage_is_skipped() {
    let _g = serial();
    let env = TestEnv::new();
    let src = Arc::new(Flaky { asked: Mutex::new(Vec::new()) });
    let mut o = env.options();
    o.event_sources = EventSourceSpec::Custom(vec![src.clone()]);
    o.settings.recorder.record_events = true;
    let rec = Recorder::start(o).expect("start");
    wait_until("second follow started", Duration::from_secs(8), || src.asked.lock().len() >= 2);
    assert_eq!(src.asked.lock()[0], None);
    assert_eq!(src.asked.lock()[1].as_deref(), Some("s=a;i=1"), "the restart must resume, not start from now");
    let _ = rec.stop(EndReason::CleanStop);
}

#[test]
fn a_kernel_ring_overrun_is_written_as_a_counted_event_and_shown_in_status() {
    let _g = serial();
    let env = TestEnv::new();
    let ring =
        |a: u64, b: u64| -> String { (a..=b).map(|n| format!("6,{n},{},-;kernel line {n}\n", n * 1000)).collect() };
    let put = |text: &str| std::fs::write(env.root_dir.path().join("dev/kmsg"), text).unwrap();
    std::fs::create_dir_all(env.root_dir.path().join("dev")).unwrap();
    std::fs::write(env.root_dir.path().join("proc/stat"), "cpu 1 2 3\nbtime 1700000000\n").unwrap();
    put(&ring(1, 5));
    let mut o = env.options();
    o.event_sources = EventSourceSpec::System;
    // Only the kernel ring: journalctl is replaced by a runner that does not have it.
    let runner = hypsicare_core::ScriptedCommandRunner::new();
    runner.absent("journalctl");
    o.runner = Arc::new(runner);
    o.settings.recorder.record_events = true;
    let rec = Recorder::start(o).expect("start");
    wait_until("kmsg followed", Duration::from_secs(5), || {
        rec.status().event_sources.iter().any(|s| s.name == "kmsg" && s.following)
    });
    std::thread::sleep(Duration::from_millis(300));
    put(&ring(500, 502));
    wait_until("loss counted", Duration::from_secs(8), || {
        rec.status().event_sources.iter().any(|s| s.name == "kmsg" && s.missed == 494)
    });
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let recs = all_records(&open(&store, &newest_session(&store).id));
    assert!(
        events_of(&recs).iter().any(|e| e.message.contains("494 kernel event(s) were not recorded")),
        "the recording itself says kernel lines are missing"
    );
}

#[test]
fn an_old_unterminated_session_followed_by_clean_ones_is_not_called_the_previous_session() {
    let _g = serial();
    let env = TestEnv::new();
    let store = env.store();
    let new_session = || {
        store
            .create_session(
                hypsicare_store::NewSession {
                    session: None,
                    boot_id: fixture_boot_id(),
                    ts: Timestamp::now(),
                    app_version: "old".into(),
                    host: hypsicare_core::HostIdent::detect(&env.root()),
                    recorder_config: fast_config(),
                },
                hypsicare_store::WriterConfig::default(),
            )
            .expect("create")
    };
    let mut lost = new_session();
    lost.append(&numbered_event()).expect("append");
    drop(lost); // unterminated, long ago
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(20));
        let mut clean = new_session();
        clean.append(&numbered_event()).expect("append");
        clean.finish(EndReason::CleanStop).expect("finish");
    }
    std::thread::sleep(Duration::from_millis(20));
    let rec = Recorder::start(env.options()).expect("start");
    assert!(
        rec.status().previous_session.is_none(),
        "the session before this one ended cleanly: {:?}",
        rec.status().previous_session
    );
    let _ = rec.stop(EndReason::CleanStop);
}

#[test]
fn an_overload_stall_of_the_recorder_is_recorded_as_a_gap_that_does_not_say_suspend() {
    let _g = serial();
    let env = TestEnv::new();
    let clock = Arc::new(ManualClock::new());
    let mut o = env.options();
    o.clock = clock.clone();
    let rec = Recorder::start(o).expect("start");
    wait_until("recording", Duration::from_secs(5), || {
        rec.status().session.is_some_and(|s| s.last_sample.value().is_some())
    });
    // Every clock jumps, the monotonic one too: the recorder did not run, the machine did not sleep.
    clock.stall(Duration::from_secs(12));
    wait_until("gap recorded", Duration::from_secs(5), || rec.status().session.is_some_and(|s| s.gaps_recorded >= 1));
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let recs = all_records(&open(&store, &newest_session(&store).id));
    let gaps: Vec<_> = recs
        .iter()
        .filter_map(|r| if let Record::Gap { from, to, reason } = r { Some((from, to, reason)) } else { None })
        .collect();
    let stall = gaps.iter().find(|(_, _, r)| r.contains("did not run")).expect("a stall gap");
    assert!(stall.2.contains("overload or scheduling stall, not a suspend"), "{}", stall.2);
    assert!(!stall.2.contains("suspended"));
    let span_s = stall.1.wall_delta_ms(stall.0) / 1000;
    assert!((11..=14).contains(&span_s), "the gap spans the stall: {span_s} s");
    assert!(
        !events_of(&recs).iter().any(|e| e.message.contains("wall clock was stepped")),
        "a stall moves wall and boot time together: no wall step"
    );
}

/// A collector whose every sample takes far longer than the sampling interval.
struct SlowCollector;

impl hypsicare_collect::Collector for SlowCollector {
    fn name(&self) -> &'static str {
        "slow"
    }
    fn describe(&self) -> Vec<hypsicare_core::MetricDesc> {
        vec![hypsicare_core::MetricDesc {
            id: hypsicare_core::MetricId::new("slow.value"),
            unit: hypsicare_core::Unit::Count,
            label: "slow".into(),
            source: "test".into(),
            mapping_confidence: hypsicare_core::Confidence::Verified,
        }]
    }
    fn sample(&mut self) -> Vec<hypsicare_core::Sample> {
        std::thread::sleep(Duration::from_millis(700));
        vec![hypsicare_core::Sample::new(Timestamp::now(), "slow.value", Reading::Value(1.0))]
    }
}

#[test]
fn a_collector_overload_gap_is_stamped_with_the_injected_clock() {
    let _g = serial();
    let env = TestEnv::new();
    let clock = Arc::new(ManualClock::new());
    clock.step_wall(3_600_000); // the recorder's wall clock is an hour ahead of the real one
    let mut o = env.options();
    o.clock = clock.clone();
    o.collector_factory = Arc::new(|kind, _root| {
        (kind == hypsicare_recorder::config::CollectorKind::Cpu)
            .then(|| Box::new(SlowCollector) as Box<dyn hypsicare_collect::Collector>)
    });
    let rec = Recorder::start(o).expect("start");
    wait_until("overload gap", Duration::from_secs(10), || rec.status().session.is_some_and(|s| s.gaps_recorded >= 1));
    let _ = rec.stop(EndReason::CleanStop);
    let store = env.store();
    let recs = all_records(&open(&store, &newest_session(&store).id));
    let gap_to = recs
        .iter()
        .find_map(|r| match r {
            Record::Gap { to, reason, .. } if reason.contains("overload") && reason.contains("slow") => Some(*to),
            _ => None,
        })
        .expect("an overload gap for the slow collector");
    let ahead_ms = gap_to.wall_ms - Timestamp::now().wall_ms;
    assert!(ahead_ms > 3_000_000, "the gap end comes from the injected clock, not the system clock: {ahead_ms} ms");
}

fn annotate_kib(rec: &Recorder, text: &str) -> bool {
    use hypsicare_recorder::proto::{Request, Response};
    matches!(rec.dispatch(Request::Annotate { text: text.to_string() }), Response::Ok { .. })
}

#[test]
fn segments_rotate_through_the_daemon_and_nothing_is_lost_or_reordered() {
    let _g = serial();
    let env = TestEnv::new();
    let mut o = env.options();
    o.segment_bytes = Some(64 * 1024);
    let rec = Recorder::start(o).expect("start");
    let pad = "r".repeat(900);
    let mut sent = 0;
    for i in 0..400 {
        if annotate_kib(&rec, &format!("rot {i:05} {pad}")) {
            sent += 1;
        } else {
            std::thread::sleep(Duration::from_millis(20)); // queue full: let the writer catch up
        }
    }
    assert!(sent > 300, "only {sent} annotations were accepted");
    let id = rec.status().session.unwrap().id;
    let report = rec.stop(EndReason::CleanStop);
    assert!(report.session_end_written, "{report:?}");
    let dir = env.store().session_dir(&id);
    let segments = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|x| x == "hyc"))
        .count();
    assert!(segments >= 4, "{segments} segment(s) for ~{sent} KiB at 64 KiB per segment");
    let recs = all_records(&open(&env.store(), &id));
    let nums: Vec<u32> = events_of(&recs)
        .iter()
        .filter_map(|e| e.message.strip_prefix("rot ")?.split(' ').next()?.parse().ok())
        .collect();
    assert_eq!(nums.len(), sent, "every accepted annotation is in the store");
    assert!(nums.windows(2).all(|w| w[0] < w[1]), "in order across segment boundaries");
    assert_eq!(open(&env.store(), &id).clean_end(), Some(EndReason::CleanStop));
}

#[test]
fn a_session_that_fills_the_store_while_recording_gets_room_from_the_housekeeping_sweep() {
    let _g = serial();
    let env = TestEnv::new();
    let old: Vec<_> = (0..2).map(|i| old_session(&env, 100, &format!("old{i}"))).collect();
    let mut o = env.options();
    o.settings.recorder.max_total_bytes = Some(600 * 1024);
    o.settings.recorder.max_session_bytes = Some(500 * 1024);
    o.housekeeping = hypsicare_recorder::recorder::HousekeepingTiming {
        first_sweep: Duration::from_millis(100),
        cap_check: Duration::from_millis(100),
        cap_sweep_min_gap: Duration::from_millis(300),
    };
    let rec = Recorder::start(o).expect("start");
    std::thread::sleep(Duration::from_millis(500)); // the start-up sweeps have run
    let ids = || sessions(&env.store()).into_iter().map(|i| i.id).collect::<Vec<_>>();
    assert!(old.iter().all(|i| ids().contains(i)), "the old sessions fit beside a new one and are kept");
    let pad = "s".repeat(1000);
    // About 700 KiB into a store capped at 600 KiB that already holds about 200 KiB of old sessions.
    for i in 0..700 {
        if !annotate_kib(&rec, &format!("fill {i} {pad}")) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // Only the housekeeping's cap-hit sweep can remove them now: the periodic one is a minute away.
    // (The store re-reads other sessions' sizes only every ten seconds, so the writer itself may take that
    // long to notice the room; what the recorder owes is the sweep, promptly.)
    wait_until("old sessions swept", Duration::from_secs(5), || old.iter().all(|i| !ids().contains(i)));
    assert!(store_bytes(&env) <= 600 * 1024, "{} B on disk", store_bytes(&env));
    assert_eq!(ids().len(), 1, "only the open session is left");
    let _ = rec.stop(EndReason::CleanStop);
}
