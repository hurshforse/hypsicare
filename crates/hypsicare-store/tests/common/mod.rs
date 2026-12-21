//! Helpers shared by the integration tests.
#![allow(dead_code, missing_docs, unreachable_pub, clippy::unwrap_used)]

use hypsicare_core::{
    BootId, Event, EventOrigin, EventSource, HostIdent, MetricDesc, MetricId, Reading, Record, RecorderConfig,
    SessionId, Severity, Timestamp, Unit,
};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig, format};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const T0: i64 = 1_700_000_000_000;

pub fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms, u64::try_from(ms - T0).unwrap_or(0) * 1_000_000)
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
        kernel_release: Reading::Value("6.0".into()),
        os_pretty_name: Reading::Value("Test Linux".into()),
        arch: "x86_64".into(),
    }
}

pub fn new_session(n: u32) -> NewSession {
    NewSession {
        session: Some(sid(n)),
        boot_id: boot('a'),
        ts: ts(T0 + i64::from(n) * 1000),
        app_version: "0.0.0-test".into(),
        host: host(),
        recorder_config: RecorderConfig::default(),
    }
}

/// Small, deterministic config: explicit checkpoints only.
pub fn cfg() -> WriterConfig {
    WriterConfig {
        checkpoint_interval: Duration::from_secs(3600),
        limits_check_interval: Duration::from_millis(1),
        ..WriterConfig::default()
    }
}

pub fn store_in(root: &Path) -> Store {
    Store::at(root.join("sessions"))
}

pub fn event(ms: i64, msg: &str) -> Record {
    Record::Event(Event::new(
        ts(ms),
        Severity::Info,
        EventSource::Journal,
        msg,
        EventOrigin::new("journal", format!("c-{ms}")),
    ))
}

pub fn event_sev(ms: i64, sev: Severity, msg: &str) -> Record {
    Record::Event(Event::new(ts(ms), sev, EventSource::Kernel, msg, EventOrigin::new("kmsg", format!("k-{ms}"))))
}

pub fn desc(id: &str) -> MetricDesc {
    MetricDesc {
        id: MetricId::new(id),
        unit: Unit::Percent,
        label: id.into(),
        source: "/proc/test".into(),
        mapping_confidence: hypsicare_core::Confidence::Verified,
    }
}

pub fn table(index: u32, id: &str) -> Record {
    Record::MetricTable { index, desc: desc(id) }
}

pub fn metrics(ms: i64, values: &[(u32, f64)]) -> Record {
    Record::Metrics { ts: ts(ms), values: values.iter().map(|(i, v)| (*i, Reading::Value(*v))).collect() }
}

/// xorshift64*; deterministic, no dependencies.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

pub struct FrameInfo {
    pub offset: u64,
    pub end: u64,
    pub record: Record,
}

/// Frames of a segment file as the format layer sees them (the test model).
pub fn frames_of(path: &Path) -> Vec<FrameInfo> {
    let data = std::fs::read(path).unwrap();
    let mut out = Vec::new();
    for item in format::FrameScanner::new(&data, format::HEADER_LEN, data.len() as u64) {
        if let format::ScanItem::Frame(f) = item.unwrap() {
            out.push(FrameInfo { offset: f.offset, end: f.end(), record: format::decode_record(&f.payload).unwrap() });
        }
    }
    out
}

/// Writes a session of mixed records and finishes it. Returns the session directory.
pub fn make_session(root: &Path, n: u32, records: usize) -> (Store, PathBuf) {
    let store = store_in(root);
    let mut w = SessionWriter::create(&store, new_session(n), cfg()).unwrap();
    w.append(&table(0, "cpu.total.util")).unwrap();
    w.append(&table(1, "mem.used")).unwrap();
    for i in 0..records {
        let ms = T0 + 10_000 + i as i64 * 100;
        match i % 4 {
            0 => w.append(&event(ms, &format!("event number {i} with \"quotes\" and \u{1f980}"))).unwrap(),
            _ => w.append(&metrics(ms, &[(0, i as f64), (1, 1000.0 + i as f64)])).unwrap(),
        };
        if i % 10 == 9 {
            w.checkpoint().unwrap();
        }
    }
    let dir = w.dir().to_path_buf();
    w.finish(hypsicare_core::EndReason::CleanStop).unwrap();
    (store, dir)
}

pub fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

pub fn read_records(dir: &Path, id: &SessionId) -> (Vec<Record>, hypsicare_store::RecoveryReport) {
    let r = hypsicare_store::SessionReader::open_dir(id.clone(), dir).unwrap();
    let recs = r.records(None, hypsicare_store::KindSet::ALL).map(|x| x.unwrap().record).collect();
    (recs, r.recovery())
}
