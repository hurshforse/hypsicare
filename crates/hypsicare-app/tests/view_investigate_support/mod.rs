//! Support for the Timeline, Previous run and Incident view tests: a single view inside an `egui_kittest`
//! harness (no window, no display server) with demo or store-backed data under a temporary home, and a small
//! writer of synthetic recordings built on the real store writer. Nothing here touches the machine's real
//! journal, home directory or network.
#![allow(dead_code, unreachable_pub, missing_docs, clippy::unwrap_used, clippy::too_many_arguments)]

use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use hypsicare_app::services::demo::ManualClock;
use hypsicare_app::services::{ServiceParts, Services};
use hypsicare_app::state::{AppState, LoadedSettings, Settings};
use hypsicare_app::views::{View, ViewCtx};
use hypsicare_core::{
    BootId, Confidence, EndReason, Event, EventOrigin, EventSource, EventTag, HostIdent, MetricDesc, MetricId, Missing,
    Paths, Reading, Record, RecorderConfig, SessionId, Severity, TestKind, TestResult, TestRunId, TestSpec, Timestamp,
    Unavailable, Unit, Verdict,
};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use std::collections::BTreeMap;
use std::time::Duration;

/// A fixed "now" for the demo clock: 2026-12-20 03:00:00 UTC.
pub const NOW_MS: i64 = 1_797_735_600_000;
/// One minute.
pub const MIN: i64 = 60_000;
/// One second.
pub const SEC: i64 = 1000;
/// Start of the synthetic recordings (2025-10-09T08:53:20Z).
pub const T0: i64 = 1_760_000_000_000;

/// A temporary home.
pub struct Home {
    pub dir: tempfile::TempDir,
    pub paths: Paths,
}

impl Home {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        Self { dir, paths }
    }

    pub fn store(&self) -> Store {
        Store::new(&self.paths)
    }
}

/// One view with its state and services.
pub struct Rig<V> {
    pub state: AppState,
    pub services: Services,
    pub view: V,
    shown: bool,
    applied: Option<hypsicare_app::theme::ThemeKind>,
}

impl<V> Rig<V> {
    /// Makes the next frame call the view's `on_show` again, as navigating to it would (the harness has
    /// already drawn one frame when a test gets hold of the rig).
    pub fn reshow(&mut self) {
        self.shown = false;
    }
}

/// A harness showing `view` alone. With `synthetic` the demo provider is used; without it the view reads
/// the recordings under `home`.
pub fn rig<V: View + 'static>(view: V, home: &Home, synthetic: bool, size: (f32, f32)) -> Harness<'static, Rig<V>> {
    rig_with(view, home, synthetic, size, false)
}

/// Like [`rig`]; with `lenient` a character no bundled font can draw becomes a placeholder box instead of
/// a panic (the way the shipped application treats untrusted text).
pub fn rig_with<V: View + 'static>(
    view: V,
    home: &Home,
    synthetic: bool,
    size: (f32, f32),
    lenient: bool,
) -> Harness<'static, Rig<V>> {
    rig_full(view, home, synthetic, size, lenient, false)
}

/// Like [`rig_with`]; with `render` the harness can produce images (software adapter, no display).
pub fn rig_full<V: View + 'static>(
    view: V,
    home: &Home,
    synthetic: bool,
    size: (f32, f32),
    lenient: bool,
    render: bool,
) -> Harness<'static, Rig<V>> {
    let clock = ManualClock::new(NOW_MS);
    let loaded = LoadedSettings { settings: Settings::default(), first_run: false, warning: None };
    let mut state = AppState::new(home.paths.clone(), loaded);
    state.synthetic = synthetic;
    let services = Services::new(ServiceParts::demo(clock.as_clock()), Duration::from_secs(1), None);
    let rig = Rig { state, services, view, shown: false, applied: None };
    let mut builder = Harness::builder().with_size(egui::vec2(size.0, size.1));
    if render {
        builder = builder.wgpu_setup(hypsicare_app::headless::software_setup());
    }
    if lenient {
        builder = builder.allow_missing_glyphs();
    }
    builder.build_ui_state(
        |ui, r: &mut Rig<V>| {
            if r.applied != Some(r.state.theme.kind) {
                r.state.theme.apply(ui.ctx());
                r.applied = Some(r.state.theme.kind);
            }
            // the root ui took its style before the theme was applied
            ui.set_style(ui.ctx().global_style());
            let mut ctx = ViewCtx::new(&mut r.state, &mut r.services);
            if !r.shown {
                r.view.on_show(&mut ctx);
                r.shown = true;
            }
            r.view.ui(ui, &mut ctx);
        },
        rig,
    )
}

/// Steps until `done` holds (at most about 5 s), then a few frames more. Returns whether it held.
pub fn pump<S>(h: &mut Harness<'static, S>, mut done: impl FnMut(&Harness<'static, S>) -> bool) -> bool {
    let mut ok = false;
    for _ in 0..400 {
        h.step();
        if done(h) {
            ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..4 {
        h.step();
    }
    ok
}

/// Steps `n` frames with a short pause so background jobs can finish.
pub fn steps<S>(h: &mut Harness<'static, S>, n: usize) {
    for _ in 0..n {
        h.step();
        std::thread::sleep(Duration::from_millis(8));
    }
}

/// Every non-empty accessible label and value in the tree.
pub fn texts<S>(h: &Harness<'static, S>) -> Vec<String> {
    let mut out = Vec::new();
    for n in h.query_all(By::new()) {
        let a = n.accesskit_node();
        if let Some(l) = a.label() {
            out.push(l.to_string());
        }
        if let Some(v) = a.value() {
            out.push(v.to_string());
        }
    }
    out
}

/// A primary click at `pos` (press and release, the cursor stays).
pub fn click_at<S>(h: &mut Harness<'static, S>, pos: egui::Pos2) {
    h.hover_at(pos);
    h.step();
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    steps(h, 3);
}

/// `true` when some text equals `t`.
pub fn has<S>(h: &Harness<'static, S>, t: &str) -> bool {
    texts(h).iter().any(|x| x == t)
}

/// `true` when some text contains `t`.
pub fn has_part<S>(h: &Harness<'static, S>, t: &str) -> bool {
    texts(h).iter().any(|x| x.contains(t))
}

// ---- synthetic recordings through the real store writer ----

pub fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms, u64::try_from((ms - T0).max(0)).unwrap_or(0) * 1_000_000)
}

pub fn boot(c: char) -> BootId {
    BootId(c.to_string().repeat(32))
}

pub fn sid(n: u32) -> SessionId {
    SessionId::new(T0 + i64::from(n) * 1000, n)
}

fn cfg() -> WriterConfig {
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
    runs: u32,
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
                host: HostIdent {
                    hostname: Reading::Value("testhost".into()),
                    kernel_release: Reading::Value("6.0.0-test".into()),
                    os_pretty_name: Reading::Value("Test Linux".into()),
                    arch: "x86_64".into(),
                },
                recorder_config: RecorderConfig::default(),
            },
            cfg(),
        )
        .unwrap();
        Rec { w, id, boot: b, idx: BTreeMap::new(), next_idx: 0, runs: 0, last_ms: start_ms }
    }

    pub fn declare(&mut self, metrics: &[(&str, Unit)]) {
        for (id, unit) in metrics {
            let i = self.next_idx;
            self.next_idx += 1;
            self.w
                .append(&Record::MetricTable {
                    index: i,
                    desc: MetricDesc {
                        id: MetricId::new(*id),
                        unit: *unit,
                        label: (*id).into(),
                        source: format!("/sys/test/{id}"),
                        mapping_confidence: Confidence::Verified,
                    },
                })
                .unwrap();
            self.idx.insert((*id).to_string(), i);
        }
    }

    pub fn sample(&mut self, ms: i64, values: &[(&str, f64)]) {
        self.last_ms = self.last_ms.max(ms);
        let vals = values.iter().map(|(id, v)| (self.idx[*id], Reading::Value(*v))).collect();
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

    pub fn sample_missing(&mut self, ms: i64, values: &[(&str, f64)], missing: &[(&str, Unavailable)]) {
        self.last_ms = self.last_ms.max(ms);
        let mut vals: Vec<(u32, Reading<f64>)> =
            values.iter().map(|(id, v)| (self.idx[*id], Reading::Value(*v))).collect();
        vals.extend(
            missing.iter().map(|(id, u)| (self.idx[*id], Reading::Unavailable(Missing::with_detail(*u, "test")))),
        );
        self.w.append(&Record::Metrics { ts: ts(ms), values: vals }).unwrap();
    }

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

    pub fn next_run(&mut self) -> TestRunId {
        self.runs += 1;
        TestRunId(format!("run-{}-{}", self.id.as_str().chars().rev().take(4).collect::<String>(), self.runs))
    }

    pub fn test_started(&mut self, run: &TestRunId, kind: TestKind, name: &str, ms: i64) {
        self.last_ms = self.last_ms.max(ms);
        self.w.append(&Record::TestStarted { run: run.clone(), spec: TestSpec::new(kind, name), ts: ts(ms) }).unwrap();
    }

    pub fn test_finished(&mut self, run: &TestRunId, kind: TestKind, name: &str, a: i64, b: i64, verdict: Verdict) {
        self.last_ms = self.last_ms.max(b);
        let r = TestResult::with_verdict(run.clone(), TestSpec::new(kind, name), ts(a), ts(b), verdict);
        self.w.append(&Record::TestFinished(r)).unwrap();
    }

    /// Ends the session with a stop record just after the last record.
    pub fn finish(mut self, reason: EndReason) -> SessionId {
        let id = self.id.clone();
        let at = self.last_ms + 1;
        self.w.append(&Record::SessionEnd { ts: ts(at), reason }).unwrap();
        id
    }

    /// Drops the writer without an end record: the session is honestly unterminated.
    pub fn abandon(self) -> SessionId {
        self.id.clone()
    }
}

/// A finished one-hour recording with CPU load, a finished test, an annotation, a service change and a gap.
pub fn finished_session(store: &Store, n: u32) -> SessionId {
    let mut r = Rec::start(store, n, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent), ("cpu.temp", Unit::Celsius)]);
    r.run(T0, T0 + 20 * MIN, 5 * SEC, |t| {
        vec![("cpu.total.util", 20.0 + ((t / SEC) % 7) as f64), ("cpu.temp", 50.0 + ((t / SEC) % 5) as f64)]
    });
    r.gap(T0 + 20 * MIN, T0 + 21 * MIN, "sampling stalled");
    r.run(T0 + 21 * MIN, T0 + 40 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 30.0), ("cpu.temp", 55.0)]);
    r.annotation(T0 + 5 * MIN, "started the workload");
    r.service_change(T0 + 7 * MIN, "demo.service", "running", "failed");
    r.event(T0 + 9 * MIN, Severity::Warning, EventSource::Journal, "something looked odd", &[]);
    let run = r.next_run();
    r.test_started(&run, TestKind::CpuStress, "CPU stress", T0 + 10 * MIN);
    r.test_finished(&run, TestKind::CpuStress, "CPU stress", T0 + 10 * MIN, T0 + 15 * MIN, Verdict::CompletedNoErrors);
    r.finish(EndReason::CleanStop)
}

/// An unterminated recording: a GPU test left running, a GPU fault report, and a CPU sensor the user may
/// not read.
pub fn unterminated_session(store: &Store, n: u32, start: i64) -> SessionId {
    let end = start + 30 * MIN;
    let mut r = Rec::start(store, n, start, 'b');
    r.declare(&[("cpu.total.util", Unit::Percent), ("cpu.rapl.package_0.power", Unit::Watts)]);
    let mut ms = start;
    while ms < end {
        r.sample_missing(
            ms,
            &[("cpu.total.util", 40.0)],
            &[("cpu.rapl.package_0.power", Unavailable::PermissionDenied)],
        );
        ms += 5 * SEC;
    }
    let run = r.next_run();
    r.test_started(&run, TestKind::GpuCompute, "GPU compute", end - 5 * MIN);
    r.kernel(
        end - 15 * SEC,
        Severity::Error,
        "NVRM: Xid (PCI:0000:01:00): 79, pid=1, GPU has fallen off the bus.",
        &[EventTag::GpuReset],
    );
    r.abandon()
}

/// Nothing that is drawn reaches past the sides of a window `width` points wide.
pub fn assert_fits<V: 'static>(h: &Harness<'static, Rig<V>>, width: f32) {
    for n in h.query_all(By::new()) {
        if let Some(r) = n.accesskit_node().bounding_box()
            && r.x1 > r.x0
        {
            let width = f64::from(width);
            assert!(r.x0 >= -1.0 && r.x1 <= width + 1.0, "{r:?} is outside {width}: {:?}", n.accesskit_node());
        }
    }
}

/// Seven warnings a minute apart in a ten minute recording of the CPU load.
pub fn seven_warnings(store: &Store) -> SessionId {
    let mut r = Rec::start(store, 1, T0, 'a');
    r.declare(&[("cpu.total.util", Unit::Percent)]);
    for i in 0..7 {
        r.event(T0 + i * MIN, Severity::Warning, EventSource::Journal, "warn", &[]);
    }
    r.run(T0, T0 + 10 * MIN, 5 * SEC, |_| vec![("cpu.total.util", 10.0)]);
    r.abandon()
}

/// Removes every file of the temporary home, so that the next reading of a recording fails (as when the
/// retention limit removes it).
pub fn wipe(dir: &std::path::Path) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.path().is_dir() {
            wipe(&e.path());
        } else {
            std::fs::remove_file(e.path()).unwrap();
        }
    }
}
