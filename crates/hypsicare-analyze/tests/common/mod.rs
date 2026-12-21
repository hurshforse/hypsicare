//! Synthetic-session builders shared by the integration tests. Every session is written through the real
//! store writer into a temp directory; nothing here touches the machine's real journal or data.
#![allow(dead_code, missing_docs, unreachable_pub, clippy::unwrap_used, clippy::too_many_arguments)]

use hypsicare_analyze::previous_run::JournalBatch;
use hypsicare_core::{
    BootId, CancelToken, Confidence, EndReason, Event, EventOrigin, EventSource, EventTag, HostIdent, MetricDesc,
    MetricId, Missing, Reading, Record, RecorderConfig, ScriptedCommandRunner, SessionId, Severity, SysRoot, TestKind,
    TestMismatch, TestProgress, TestResult, TestRunId, TestSpec, Timestamp, Unavailable, Unit, Verdict,
};
use hypsicare_inventory::{InventoryCollector, InventoryOptions, InventorySnapshot};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// A fixed start of all scenarios (2025-10-09T08:53:20Z).
pub const T0: i64 = 1_760_000_000_000;
pub const MIN: i64 = 60_000;
pub const SEC: i64 = 1000;

pub fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms, u64::try_from((ms - T0).max(0)).unwrap_or(0) * 1_000_000)
}

pub fn boot(c: char) -> BootId {
    BootId(c.to_string().repeat(32))
}

pub fn sid(n: u32) -> SessionId {
    SessionId::new(T0 + i64::from(n) * 1000, n)
}

pub fn host() -> HostIdent {
    HostIdent {
        hostname: Reading::Value("testhost".into()),
        kernel_release: Reading::Value("6.0.0-test".into()),
        os_pretty_name: Reading::Value("Test Linux".into()),
        arch: "x86_64".into(),
    }
}

pub struct Env {
    pub tmp: tempfile::TempDir,
    pub store: Store,
}

pub fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::at(tmp.path().join("sessions"));
    Env { tmp, store }
}

pub fn cfg() -> WriterConfig {
    WriterConfig {
        checkpoint_interval: Duration::from_secs(3600),
        limits_check_interval: Duration::from_millis(1),
        ..WriterConfig::default()
    }
}

/// Writes one session.
pub struct Rec {
    pub w: SessionWriter,
    pub id: SessionId,
    pub boot: BootId,
    idx: BTreeMap<String, u32>,
    next_idx: u32,
    run_counter: u32,
    pub last_ms: i64,
}

impl Rec {
    pub fn start(store: &Store, n: u32, start_ms: i64, boot_char: char) -> Rec {
        let id = sid(n);
        let b = boot(boot_char);
        let w = SessionWriter::create(
            store,
            NewSession {
                session: Some(id.clone()),
                boot_id: b.clone(),
                ts: ts(start_ms),
                app_version: "0.0.0-test".into(),
                host: host(),
                recorder_config: RecorderConfig::default(),
            },
            cfg(),
        )
        .unwrap();
        Rec { w, id, boot: b, idx: BTreeMap::new(), next_idx: 0, run_counter: 0, last_ms: start_ms }
    }

    /// Reopens an existing session for append in a new boot (writes a Gap and a new SessionStart).
    pub fn reopen(store: &Store, id: &SessionId, boot_char: char) -> Rec {
        let b = boot(boot_char);
        let w = SessionWriter::open_append(store, id, b.clone(), cfg()).unwrap();
        Rec { w, id: id.clone(), boot: b, idx: BTreeMap::new(), next_idx: 100, run_counter: 0, last_ms: 0 }
    }

    /// Starts a new boot inside this session at `ms`: a recorded Gap from the last record and a new
    /// `SessionStart` (what the recorder writes when it resumes the session after a reboot), with
    /// controlled timestamps (the store's `open_append` would stamp them with the real clock).
    pub fn new_boot(&mut self, ms: i64, boot_char: char) {
        let from = self.last_ms;
        self.gap(from, ms, "recorder resumed in a new boot");
        self.boot = boot(boot_char);
        self.w
            .append(&Record::SessionStart {
                session: self.id.clone(),
                boot_id: self.boot.clone(),
                ts: ts(ms),
                app_version: "0.0.0-test".into(),
                host: host(),
                recorder_config: RecorderConfig::default(),
            })
            .unwrap();
        self.last_ms = self.last_ms.max(ms);
    }

    pub fn metric(&mut self, id: &str, unit: Unit) -> u32 {
        if let Some(i) = self.idx.get(id) {
            return *i;
        }
        let i = self.next_idx;
        self.next_idx += 1;
        self.w
            .append(&Record::MetricTable {
                index: i,
                desc: MetricDesc {
                    id: MetricId::new(id),
                    unit,
                    label: id.into(),
                    source: format!("/sys/test/{id}"),
                    mapping_confidence: Confidence::Verified,
                },
            })
            .unwrap();
        self.idx.insert(id.to_string(), i);
        i
    }

    pub fn declare(&mut self, metrics: &[(&str, Unit)]) {
        for (id, unit) in metrics {
            self.metric(id, *unit);
        }
    }

    /// One metrics batch at `ms`; all metrics must be declared.
    pub fn sample(&mut self, ms: i64, values: &[(&str, f64)]) {
        self.last_ms = self.last_ms.max(ms);
        let vals = values.iter().map(|(id, v)| (self.idx[*id], Reading::Value(*v))).collect();
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    pub fn sample_missing(&mut self, ms: i64, values: &[(&str, Unavailable)]) {
        self.last_ms = self.last_ms.max(ms);
        let vals = values
            .iter()
            .map(|(id, u)| (self.idx[*id], Reading::Unavailable(Missing::with_detail(*u, "test"))))
            .collect();
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    /// One batch with both values and unavailable readings.
    pub fn sample_mixed(&mut self, ms: i64, values: &[(&str, f64)], missing: &[(&str, Unavailable)]) {
        self.last_ms = self.last_ms.max(ms);
        let mut vals: Vec<(u32, Reading<f64>)> =
            values.iter().map(|(id, v)| (self.idx[*id], Reading::Value(*v))).collect();
        vals.extend(
            missing.iter().map(|(id, u)| (self.idx[*id], Reading::Unavailable(Missing::with_detail(*u, "test")))),
        );
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    /// Calls `f(ms)` for every `step` ms in `from..to`.
    pub fn run(&mut self, from: i64, to: i64, step: i64, f: impl Fn(i64) -> Vec<(&'static str, f64)>) {
        let mut ms = from;
        while ms < to {
            let v = f(ms);
            self.sample(ms, &v);
            ms += step;
        }
    }

    pub fn event(&mut self, ms: i64, sev: Severity, source: EventSource, msg: &str, tags: &[EventTag]) -> String {
        self.last_ms = self.last_ms.max(ms);
        let loc = format!("{}-{}", self.id, ms);
        let mut e = Event::new(ts(ms), sev, source, msg, EventOrigin::new("journal", loc.clone()));
        e.boot_id = Some(self.boot.clone());
        e.tags = tags.to_vec();
        self.w.append(&Record::Event(e)).unwrap();
        loc
    }

    pub fn kernel(&mut self, ms: i64, sev: Severity, msg: &str, tags: &[EventTag]) -> String {
        self.event(ms, sev, EventSource::Kernel, msg, tags)
    }

    pub fn info(&mut self, ms: i64, msg: &str) {
        self.event(ms, Severity::Info, EventSource::Journal, msg, &[]);
    }

    pub fn annotation(&mut self, ms: i64, text: &str) {
        self.last_ms = self.last_ms.max(ms);
        let mut e = Event::new(
            ts(ms),
            Severity::Notice,
            EventSource::Recorder,
            text,
            EventOrigin::new("annotation", format!("a-{ms}")),
        );
        e.boot_id = Some(self.boot.clone());
        self.w.append(&Record::Event(e)).unwrap();
    }

    pub fn service_change(&mut self, ms: i64, unit: &str, from: &str, to: &str) {
        self.last_ms = self.last_ms.max(ms);
        self.w
            .append(&Record::ServiceChange { ts: ts(ms), unit: unit.into(), from: from.into(), to: to.into() })
            .unwrap();
    }

    pub fn gap(&mut self, from: i64, to: i64, reason: &str) {
        self.last_ms = self.last_ms.max(to);
        self.w.append(&Record::Gap { from: ts(from), to: ts(to), reason: reason.into() }).unwrap();
    }

    pub fn inventory(&mut self, snap: &InventorySnapshot) {
        self.w.append(&Record::Inventory(snap.to_opaque().unwrap())).unwrap();
    }

    pub fn checkpoint(&mut self) {
        self.w.checkpoint().unwrap();
    }

    pub fn next_run(&mut self) -> TestRunId {
        self.run_counter += 1;
        TestRunId(format!("run-{}-{}", self.id.as_str().chars().rev().take(4).collect::<String>(), self.run_counter))
    }

    pub fn test_started(&mut self, run: &TestRunId, kind: TestKind, name: &str, ms: i64) {
        self.last_ms = self.last_ms.max(ms);
        self.w.append(&Record::TestStarted { run: run.clone(), spec: TestSpec::new(kind, name), ts: ts(ms) }).unwrap();
    }

    pub fn test_progress(&mut self, run: &TestRunId, ms: i64, errors: u64) {
        self.last_ms = self.last_ms.max(ms);
        self.w
            .append(&Record::TestProgress(TestProgress {
                run: run.clone(),
                ts: ts(ms),
                fraction: Some(0.5),
                phase: "pass 1".into(),
                errors,
                metrics: vec![],
            }))
            .unwrap();
    }

    pub fn test_mismatch(&mut self, run: &TestRunId, ms: i64, location: &str) {
        self.last_ms = self.last_ms.max(ms);
        self.w
            .append(&Record::TestMismatch {
                run: run.clone(),
                m: TestMismatch {
                    ts: ts(ms),
                    worker: 0,
                    location: location.into(),
                    expected: "0xAA".into(),
                    actual: "0xAB".into(),
                    detail: String::new(),
                },
            })
            .unwrap();
    }

    pub fn test_finished(
        &mut self,
        run: &TestRunId,
        kind: TestKind,
        name: &str,
        start_ms: i64,
        end_ms: i64,
        verdict: Verdict,
    ) {
        self.last_ms = self.last_ms.max(end_ms);
        let r = TestResult::with_verdict(run.clone(), TestSpec::new(kind, name), ts(start_ms), ts(end_ms), verdict);
        self.w.append(&Record::TestFinished(r)).unwrap();
    }

    pub fn test_finished_result(&mut self, r: TestResult) {
        self.w.append(&Record::TestFinished(r)).unwrap();
    }

    /// Ends the session cleanly, with the end record stamped just after the last record written (not "now",
    /// so synthetic sessions have a sane time span).
    pub fn finish(self, reason: EndReason) -> SessionId {
        let at = self.last_ms + 1;
        self.finish_at(at, reason)
    }

    pub fn finish_at(mut self, ms: i64, reason: EndReason) -> SessionId {
        let id = self.id.clone();
        self.w.append(&Record::SessionEnd { ts: ts(ms), reason }).unwrap();
        id
    }

    /// Drops the writer without an end record (kill-like): the session is honestly unterminated.
    pub fn abandon(self) -> SessionId {
        self.id.clone()
    }
}

/// Cuts `bytes` off the end of the newest segment of a session (a torn final write).
pub fn tear_tail(store: &Store, id: &SessionId, bytes: u64) {
    let dir = store.session_dir(id);
    let mut segs: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "hyc"))
        .collect();
    segs.sort();
    let last = segs.last().unwrap();
    let len = std::fs::metadata(last).unwrap().len();
    let f = std::fs::OpenOptions::new().write(true).open(last).unwrap();
    f.set_len(len.saturating_sub(bytes)).unwrap();
}

/// An inventory snapshot of an empty fake machine with a few fields set.
pub fn snapshot(at_ms: i64, kernel: &str, bios: &str, nvidia: Option<&str>) -> InventorySnapshot {
    let tmp = tempfile::tempdir().unwrap();
    let root = SysRoot::new(tmp.path());
    let mut opts = InventoryOptions::default();
    opts.query_fwupd = false;
    let c = InventoryCollector::new(&root).with_runner(Arc::new(ScriptedCommandRunner::new())).with_options(opts);
    let mut s = c.snapshot_at(ts(at_ms), &CancelToken::new()).unwrap();
    s.sections.kernel.release = Reading::Value(kernel.to_string());
    s.sections.bios.version = Reading::Value(bios.to_string());
    if let Some(v) = nvidia {
        s.sections.gpus = Reading::Value(vec![gpu(v)]);
    }
    s
}

fn na<T>() -> Reading<T> {
    Reading::missing(Unavailable::NotSampled)
}

fn gpu(driver: &str) -> hypsicare_inventory::Gpu {
    use hypsicare_inventory::{Gpu, GpuDriver};
    Gpu {
        pci_address: "0000:08:00.0".into(),
        vendor_id: Reading::Value("10de".into()),
        device_id: Reading::Value("2208".into()),
        vendor_name: na(),
        device_name: na(),
        subsystem_name: na(),
        model: Reading::Value("Test GPU".into()),
        vram_total_bytes: na(),
        vbios_version: na(),
        drm_card: na(),
        boot_vga: na(),
        driver: GpuDriver {
            kernel_driver: Reading::Value("nvidia".into()),
            module_version: na(),
            module_srcversion: na(),
            in_tree: na(),
            module_taint: na(),
            nvidia_flavor: na(),
            nvidia_driver_version: Reading::Value(driver.into()),
            nvml_driver_version: na(),
            mesa_version: na(),
            vulkan: na(),
            opengl_renderer: na(),
            firmware_files: na(),
            cmdline_params: na(),
            package: na(),
            update_available: na(),
            package_version: na(),
            candidate_version: na(),
            update_note: na(),
            last_module_load: na(),
            last_reset: na(),
        },
    }
}

pub fn journal_event(
    boot: &BootId,
    ms: i64,
    sev: Severity,
    source: EventSource,
    msg: &str,
    tags: &[EventTag],
) -> Event {
    let mut e = Event::new(ts(ms), sev, source, msg, EventOrigin::new("journal", format!("j-{ms}")));
    e.boot_id = Some(boot.clone());
    e.tags = tags.to_vec();
    e
}

pub fn batch(events: Vec<Event>) -> Reading<JournalBatch> {
    Reading::Value(JournalBatch { events, truncated: false, malformed: 0, notes: vec![] })
}
