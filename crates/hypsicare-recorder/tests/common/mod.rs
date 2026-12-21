//! Shared helpers for the integration tests. Nothing here touches the real machine's state: every path is
//! under a temporary directory and collectors are fakes or read a fixture tree.
#![allow(unreachable_pub)]
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use hypsicare_collect::Collector;
use hypsicare_core::{
    BootId, CancelToken, Confidence, MetricDesc, MetricId, Paths, Reading, Record, RecorderConfig, Sample, SessionId,
    SysRoot, Timestamp, Unit,
};
use hypsicare_recorder::collectors::CollectorFactory;
use hypsicare_recorder::config::CollectorKind;
use hypsicare_recorder::ipc::IpcLimits;
use hypsicare_recorder::proto::ReadLimits;
use hypsicare_recorder::recorder::RecorderOptions;
use hypsicare_store::{KindSet, SessionInfo, SessionReader, Store};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Daemon tests run one at a time: they are timing-sensitive and the budget is two worker threads.
static SERIAL: Mutex<()> = Mutex::new(());

pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct TestEnv {
    pub dir: tempfile::TempDir,
    pub paths: Paths,
    pub root_dir: tempfile::TempDir,
}

impl TestEnv {
    pub fn new() -> Self {
        // Short, predictable location: unix socket paths are limited to 107 bytes.
        let dir = tempfile::Builder::new().prefix("hy").tempdir_in("/tmp").expect("tempdir");
        let paths = Paths::under(dir.path());
        paths.ensure_dirs().expect("dirs");
        let root_dir = tempfile::Builder::new().prefix("hr").tempdir_in("/tmp").expect("root");
        write_fixture_root(root_dir.path());
        Self { dir, paths, root_dir }
    }

    pub fn root(&self) -> SysRoot {
        SysRoot::new(self.root_dir.path())
    }

    pub fn store(&self) -> Store {
        Store::new(&self.paths)
    }

    /// Options: nothing real is touched, fake collector, fast timings.
    pub fn options(&self) -> RecorderOptions {
        let mut o = RecorderOptions::new(self.paths.clone()).hermetic();
        o.sys_root = self.root();
        o.collector_factory = fake_factory();
        o.event_poll = Duration::from_millis(50);
        o.settings.collectors = vec![CollectorKind::Cpu];
        o.settings.recorder = fast_config();
        o.settings.service_poll_secs = 0;
        o.settings.inventory_check_secs = 0;
        o.ipc = IpcLimits {
            max_connections: 8,
            read: ReadLimits { max_frame: 1 << 20, idle: Duration::from_secs(10), frame: Duration::from_millis(500) },
            write_timeout: Duration::from_secs(2),
        };
        o
    }
}

pub fn fast_config() -> RecorderConfig {
    RecorderConfig {
        metrics_interval_ms: 250,
        checkpoint_interval_secs: 1,
        record_events: false,
        record_metrics: true,
        max_session_bytes: Some(64 * 1024 * 1024),
        max_total_bytes: Some(128 * 1024 * 1024),
        retention_days: None,
        min_free_bytes: 0,
    }
}

pub fn write_fixture_root(root: &Path) {
    let put = |p: &str, text: &str| {
        let f = root.join(p.trim_start_matches('/'));
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    };
    put("/proc/sys/kernel/random/boot_id", "0123abcd-4567-89ab-cdef-0123456789ab\n");
    put("/etc/os-release", "PRETTY_NAME=\"Fixture Linux\"\n");
    put("/proc/sys/kernel/hostname", "fixture\n");
    put("/proc/sys/kernel/osrelease", "6.0.0-fixture\n");
}

pub fn fixture_boot_id() -> BootId {
    BootId("0123abcd456789abcdef0123456789ab".into())
}

/// A deterministic collector: a counter and a constant.
pub struct FakeCollector {
    n: u32,
}

impl Collector for FakeCollector {
    fn name(&self) -> &'static str {
        "fake"
    }
    fn describe(&self) -> Vec<MetricDesc> {
        ["fake.counter", "fake.const"]
            .into_iter()
            .map(|id| MetricDesc {
                id: MetricId::new(id),
                unit: Unit::Count,
                label: id.to_string(),
                source: "test".into(),
                mapping_confidence: Confidence::Verified,
            })
            .collect()
    }
    fn sample(&mut self) -> Vec<Sample> {
        self.n += 1;
        let ts = Timestamp::now();
        vec![
            Sample::new(ts, "fake.counter", Reading::Value(f64::from(self.n))),
            Sample::new(ts, "fake.const", Reading::Value(42.0)),
        ]
    }
}

pub fn fake_factory() -> CollectorFactory {
    Arc::new(|kind, _root| (kind == CollectorKind::Cpu).then(|| Box::new(FakeCollector { n: 0 }) as Box<dyn Collector>))
}

pub fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {what}");
}

/// Every record of a session, in order.
pub fn all_records(reader: &SessionReader) -> Vec<Record> {
    reader.records(None, KindSet::ALL).map(|r| r.expect("readable").record).collect()
}

pub fn kinds(records: &[Record]) -> Vec<&'static str> {
    records.iter().map(Record::kind_name).collect()
}

/// The newest session of the store.
pub fn newest_session(store: &Store) -> SessionInfo {
    let mut v = store.list_sessions().expect("list");
    v.sort_by_key(|i| (i.start_ms, i.id.clone()));
    v.pop().expect("at least one session")
}

pub fn sessions(store: &Store) -> Vec<SessionInfo> {
    let mut v = store.list_sessions().expect("list");
    v.sort_by_key(|i| (i.start_ms, i.id.clone()));
    v
}

pub fn open(store: &Store, id: &SessionId) -> SessionReader {
    store.open_session_with(id, &CancelToken::new()).expect("open")
}

pub fn position(kinds: &[&str], k: &str) -> usize {
    kinds.iter().position(|x| *x == k).unwrap_or_else(|| panic!("no `{k}` record in {kinds:?}"))
}
