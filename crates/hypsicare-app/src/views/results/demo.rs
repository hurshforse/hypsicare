//! The demo source of the Results view. It is not a canned list: it writes a small synthetic store into a
//! private temporary directory (four recordings with every verdict, scores, baseline marks, metrics and
//! inventory changes) and then runs the real query and comparison code over it, so the demo exercises the
//! same path as the real source. Everything in it is invented; the view says so.

// The module is private to the view; its items are documented but not exported.
#![allow(unreachable_pub)]

use super::model::{ResultsData, RunKey};
use super::provider::{Comparison, ResultsProvider, compare_in, load_from};
use hypsicare_core::{
    BootId, CancelToken, Confidence, Coverage, EndReason, Event, EventOrigin, EventSource, HostIdent, MetricDesc,
    MetricId, Missing, Reading, Record, RecorderConfig, Score, ScriptedCommandRunner, SessionId, Severity, SysRoot,
    TestKind, TestMismatch, TestProgress, TestResult, TestRunId, TestSpec, Timestamp, Unit, Verdict,
};
use hypsicare_inventory::{Gpu, GpuDriver, InventoryCollector, InventoryOptions, InventorySnapshot};
use hypsicare_store::{NewSession, SessionWriter, Store, WriterConfig};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 2026-12-01T00:00:00Z: every demo timestamp is an offset from here, so the demo never changes.
const BASE_MS: i64 = 1_796_083_200_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const GIB: u64 = 1 << 30;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// The synthetic results.
#[derive(Debug)]
pub struct DemoProvider {
    dir: PathBuf,
    store: OnceLock<Result<Store, Missing>>,
}

impl Default for DemoProvider {
    fn default() -> Self {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        Self {
            dir: std::env::temp_dir().join(format!("hypsicare-demo-results-{}-{n}", std::process::id())),
            store: OnceLock::new(),
        }
    }
}

impl Drop for DemoProvider {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl DemoProvider {
    fn store(&self) -> Result<Store, Missing> {
        self.store
            .get_or_init(|| {
                build(&self.dir).map_err(|e| Missing::error(format!("the demo recordings could not be written: {e}")))
            })
            .clone()
    }
}

impl ResultsProvider for DemoProvider {
    fn load(&self, cancel: &CancelToken) -> Result<ResultsData, Missing> {
        load_from(&self.store()?, cancel)
    }

    fn compare(&self, baseline: &RunKey, candidate: &RunKey, cancel: &CancelToken) -> Result<Comparison, Missing> {
        compare_in(&self.store()?, baseline, candidate, cancel)
    }

    fn mark_baseline(
        &self,
        key: &RunKey,
        _started_ms: Option<i64>,
        label: &str,
        _cancel: &CancelToken,
    ) -> Result<(), Missing> {
        crate::services::results_store::mark_baseline_in(&self.store()?, &key.session, label, super::provider::now_ms())
    }

    fn markdown(
        &self,
        keys: &[RunKey],
        redactor: &hypsicare_core::Redactor,
        cancel: &CancelToken,
    ) -> Result<String, Missing> {
        super::provider::markdown_in(&self.store()?, keys, redactor, cancel)
    }
}

type Res<T> = Result<T, String>;

fn ts(ms: i64) -> Timestamp {
    Timestamp::new(ms, u64::try_from((ms - BASE_MS).max(0)).unwrap_or(0) * 1_000_000)
}

fn host() -> HostIdent {
    HostIdent {
        hostname: Reading::Value("demo-host".into()),
        kernel_release: Reading::Value("6.12.4-demo".into()),
        os_pretty_name: Reading::Value("Demo Linux".into()),
        arch: "x86_64".into(),
    }
}

fn cfg() -> WriterConfig {
    WriterConfig {
        checkpoint_interval: Duration::from_secs(3600),
        limits_check_interval: Duration::from_millis(1),
        ..WriterConfig::default()
    }
}

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

/// A synthetic recording being written.
struct Rec {
    w: SessionWriter,
    idx: BTreeMap<&'static str, u32>,
    boot: BootId,
    last_ms: i64,
    runs: u32,
    id: SessionId,
}

impl Rec {
    fn start(store: &Store, n: u32, start_ms: i64) -> Res<Self> {
        let id = SessionId::new(start_ms, 0xDE_0000 + n);
        let boot = BootId("d".repeat(32));
        let w = SessionWriter::create(
            store,
            NewSession {
                session: Some(id.clone()),
                boot_id: boot.clone(),
                ts: ts(start_ms),
                app_version: "demo".into(),
                host: host(),
                recorder_config: RecorderConfig::default(),
            },
            cfg(),
        )
        .map_err(e)?;
        Ok(Self { w, idx: BTreeMap::new(), boot, last_ms: start_ms, runs: 0, id })
    }

    fn append(&mut self, r: &Record) -> Res<()> {
        self.w.append(r).map(|_| ()).map_err(e)
    }

    fn declare(&mut self, metrics: &[(&'static str, Unit)]) -> Res<()> {
        for (id, unit) in metrics {
            let index = u32::try_from(self.idx.len()).unwrap_or(u32::MAX);
            self.append(&Record::MetricTable {
                index,
                desc: MetricDesc {
                    id: MetricId::new(*id),
                    unit: *unit,
                    label: (*id).into(),
                    source: format!("demo:{id}"),
                    mapping_confidence: Confidence::Verified,
                },
            })?;
            self.idx.insert(id, index);
        }
        Ok(())
    }

    fn sample(&mut self, ms: i64, values: &[(&'static str, f64)]) -> Res<()> {
        self.last_ms = self.last_ms.max(ms);
        let vals = values.iter().filter_map(|(id, v)| Some((*self.idx.get(id)?, Reading::Value(*v)))).collect();
        self.append(&Record::Metrics { ts: ts(ms), values: vals })
    }

    fn annotation(&mut self, ms: i64, text: &str) -> Res<()> {
        self.last_ms = self.last_ms.max(ms);
        let mut ev = Event::new(
            ts(ms),
            Severity::Notice,
            EventSource::Recorder,
            text,
            EventOrigin::new("annotation", format!("demo-a-{ms}")),
        );
        ev.boot_id = Some(self.boot.clone());
        self.append(&Record::Event(ev))
    }

    fn inventory(&mut self, at_ms: i64, kernel: &str, bios: &str, driver: &str, root: &Path) -> Res<()> {
        let snap = snapshot(at_ms, kernel, bios, driver, root)?;
        let opaque = snap.to_opaque().map_err(e)?;
        self.append(&Record::Inventory(opaque))
    }

    fn run_id(&mut self) -> TestRunId {
        self.runs += 1;
        TestRunId(format!("demo-run-{}-{}", self.id.0.chars().rev().take(4).collect::<String>(), self.runs))
    }

    fn started(&mut self, run: &TestRunId, spec: &TestSpec, ms: i64) -> Res<()> {
        self.last_ms = self.last_ms.max(ms);
        self.append(&Record::TestStarted { run: run.clone(), spec: spec.clone(), ts: ts(ms) })
    }

    fn progress(&mut self, run: &TestRunId, ms: i64, fraction: f32, errors: u64) -> Res<()> {
        self.last_ms = self.last_ms.max(ms);
        self.append(&Record::TestProgress(TestProgress {
            run: run.clone(),
            ts: ts(ms),
            fraction: Some(fraction),
            phase: "pattern pass".into(),
            errors,
            metrics: Vec::new(),
        }))
    }

    fn mismatch(&mut self, run: &TestRunId, ms: i64, n: u32) -> Res<TestMismatch> {
        self.last_ms = self.last_ms.max(ms);
        let m = TestMismatch {
            ts: ts(ms),
            worker: n % 4,
            location: format!("worker {}, iteration {}", n % 4, 9_000 + u64::from(n) * 131),
            expected: "0x9e3779b97f4a7c15".into(),
            actual: "0x9e3779b97f4a7c17".into(),
            detail: String::new(),
        };
        self.append(&Record::TestMismatch { run: run.clone(), m: m.clone() })?;
        Ok(m)
    }

    fn finished(&mut self, r: TestResult) -> Res<()> {
        self.last_ms = self.last_ms.max(r.ended.wall_ms);
        self.append(&Record::TestFinished(r))
    }

    fn end(mut self) -> Res<()> {
        let at = self.last_ms + 1;
        self.append(&Record::SessionEnd { ts: ts(at), reason: EndReason::CleanStop })
    }
}

fn na<T>() -> Reading<T> {
    Reading::missing(hypsicare_core::Unavailable::NotSampled)
}

fn gpu(driver: &str) -> Gpu {
    Gpu {
        pci_address: "0000:08:00.0".into(),
        vendor_id: Reading::Value("10de".into()),
        device_id: Reading::Value("2208".into()),
        vendor_name: na(),
        device_name: na(),
        subsystem_name: na(),
        model: Reading::Value("Demo GPU 12 GB (synthetic)".into()),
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

/// An inventory snapshot of an empty fake machine with the three facts a comparison cares about set.
fn snapshot(at_ms: i64, kernel: &str, bios: &str, driver: &str, root: &Path) -> Res<InventorySnapshot> {
    std::fs::create_dir_all(root).map_err(e)?;
    let sys = SysRoot::new(root);
    let mut opts = InventoryOptions::default();
    opts.query_fwupd = false;
    let c =
        InventoryCollector::new(&sys).with_runner(std::sync::Arc::new(ScriptedCommandRunner::new())).with_options(opts);
    let mut s = c.snapshot_at(ts(at_ms), &CancelToken::new()).map_err(e)?;
    s.sections.kernel.release = Reading::Value(kernel.to_string());
    s.sections.bios.version = Reading::Value(bios.to_string());
    s.sections.gpus = Reading::Value(vec![gpu(driver)]);
    Ok(s)
}

/// A triangle-and-sine signal: deterministic texture for the synthetic metrics.
fn wobble(i: i64, period: f64) -> f64 {
    ((i as f64) * std::f64::consts::TAU / period).sin()
}

/// What a recording's machine looked like while it was loaded.
#[derive(Clone, Copy)]
struct Load {
    /// CPU package temperature at full load, deg C.
    temp: f64,
    /// CPU core clock under load, Hz.
    clock: f64,
    /// CPU package power under load, W.
    power: f64,
    /// Record the throttle counter.
    throttle: bool,
}

fn metrics(rec: &mut Rec, from: i64, to: i64, step: i64, load_from: i64, load_to: i64, l: Load) -> Res<()> {
    let mut table = vec![
        ("cpu.package.0.temp", Unit::Celsius),
        ("gpu.0.temp", Unit::Celsius),
        ("cpu.rapl.package_0.power", Unit::Watts),
        ("gpu.0.power", Unit::Watts),
        ("cpu.core.0.freq", Unit::Hertz),
    ];
    if l.throttle {
        table.push(("thermal.throttle.core.count", Unit::Count));
    }
    rec.declare(&table)?;
    let mut ms = from;
    let mut i = 0i64;
    let mut throttled = 0.0;
    while ms < to {
        let loaded = ms >= load_from && ms < load_to;
        let ramp = if loaded { (((ms - load_from) as f64) / (3.0 * MIN as f64)).min(1.0) } else { 0.0 };
        let w = wobble(i, 17.0);
        let mut vals = vec![
            ("cpu.package.0.temp", 38.0 + (l.temp - 38.0) * ramp + w),
            ("gpu.0.temp", 40.0 + 2.0 * wobble(i, 29.0)),
            ("cpu.rapl.package_0.power", 18.0 + (l.power - 18.0) * ramp + 2.0 * w),
            ("gpu.0.power", 24.0 + 3.0 * wobble(i, 23.0)),
            ("cpu.core.0.freq", if loaded { l.clock + 20.0e6 * w } else { 1.8e9 + 30.0e6 * w }),
        ];
        if l.throttle {
            if loaded && l.temp > 80.0 && ramp >= 1.0 && i % 9 == 0 {
                throttled += 1.0;
            }
            vals.push(("thermal.throttle.core.count", throttled));
        }
        rec.sample(ms, &vals)?;
        ms += step;
        i += 1;
    }
    Ok(())
}

fn cpu_stress(preset: &str, working_set: &str, dwell: u64) -> TestSpec {
    let mut s = TestSpec::new(TestKind::CpuStress, format!("CPU stress \u{b7} {preset}"));
    s.params = json!({"threads": 16, "mode": "sustained", "working_set": working_set, "dwell_ms": dwell});
    s.duration_limit = Some(Duration::from_secs(300));
    s
}

fn simple_result(spec: &TestSpec, run: &TestRunId, from: i64, to: i64, v: Verdict) -> TestResult {
    TestResult::with_verdict(run.clone(), spec.clone(), ts(from), ts(to), v)
}

fn build(dir: &Path) -> Res<Store> {
    let store = Store::at(dir.join("sessions"));
    let root = dir.join("empty-root");

    // 1. The stock-settings recording of the first of December.
    let t = BASE_MS + 9 * HOUR;
    let mut r = Rec::start(&store, 1, t)?;
    r.inventory(t + 1000, "6.12.4-demo", "F5", "550.54.14", &root)?;
    r.annotation(t + 10_000, "baseline: stock")?;
    metrics(
        &mut r,
        t,
        t + 12 * MIN,
        5_000,
        t + 4 * MIN,
        t + 9 * MIN,
        Load { temp: 72.0, clock: 4.55e9, power: 95.0, throttle: false },
    )?;
    let mut bench = TestSpec::new(TestKind::CpuBench, "CPU benchmark \u{b7} Custom");
    bench.params = json!({"threads": 16, "mode": "sustained", "working_set": "blend"});
    let run = r.run_id();
    r.started(&run, &bench, t + MIN)?;
    let mut res = simple_result(&bench, &run, t + MIN, t + 3 * MIN, Verdict::CompletedNoErrors);
    res.scores = vec![
        Score { name: "Multi-core".into(), value: 18450.0, unit: "points".into(), higher_is_better: true },
        Score { name: "Single-core".into(), value: 2310.0, unit: "points".into(), higher_is_better: true },
    ];
    r.finished(res)?;
    let stress = cpu_stress("Quick check", "blend", 400);
    let run = r.run_id();
    r.started(&run, &stress, t + 4 * MIN)?;
    r.progress(&run, t + 6 * MIN, 0.4, 0)?;
    r.finished(simple_result(&stress, &run, t + 4 * MIN, t + 9 * MIN, Verdict::CompletedNoErrors))?;
    let mut ram = TestSpec::new(TestKind::Ram, "RAM test \u{b7} Quick check");
    ram.params = json!({"amount": "25%", "patterns": 10});
    ram.duration_limit = Some(Duration::from_secs(300));
    let run = r.run_id();
    r.started(&run, &ram, t + 4 * MIN)?;
    let mut res = simple_result(&ram, &run, t + 4 * MIN, t + 9 * MIN, Verdict::CompletedNoErrors);
    res.coverage = Some(Coverage {
        requested_bytes: 8 * GIB,
        covered_bytes: 8 * GIB,
        inaccessible_bytes: Reading::Value(24 * GIB),
        note: "demo".into(),
    });
    r.finished(res)?;
    r.end()?;

    // 2. An overclocking attempt three days later: different working set, new driver, errors.
    let t = BASE_MS + 3 * 24 * HOUR + 20 * HOUR;
    let mut r = Rec::start(&store, 2, t)?;
    r.inventory(t + 1000, "6.12.6-demo", "F7", "555.42.02", &root)?;
    metrics(
        &mut r,
        t,
        t + 12 * MIN,
        5_000,
        t + 4 * MIN,
        t + 9 * MIN,
        Load { temp: 88.0, clock: 4.95e9, power: 142.0, throttle: true },
    )?;
    let run = r.run_id();
    r.started(&run, &bench, t + MIN)?;
    let mut res = simple_result(&bench, &run, t + MIN, t + 3 * MIN, Verdict::CompletedNoErrors);
    res.scores = vec![
        Score { name: "Multi-core".into(), value: 19320.0, unit: "points".into(), higher_is_better: true },
        Score { name: "Single-core".into(), value: 2288.0, unit: "points".into(), higher_is_better: true },
    ];
    r.finished(res)?;
    let stress = cpu_stress("Quick check", "large", 400);
    let run = r.run_id();
    r.started(&run, &stress, t + 4 * MIN)?;
    let first = t + 4 * MIN + 142_000;
    let mut found = Vec::new();
    for n in 0..4u32 {
        found.push(r.mismatch(&run, first + i64::from(n) * 11_000, n)?);
    }
    r.progress(&run, t + 7 * MIN, 0.6, 4)?;
    let mut res = simple_result(&stress, &run, t + 4 * MIN, t + 9 * MIN, Verdict::VerifiedErrors { count: 4 });
    res.time_to_first_error = Some(Duration::from_secs(142));
    res.mismatches = found;
    r.finished(res)?;
    let run = r.run_id();
    r.started(&run, &ram, t + 4 * MIN)?;
    let mut res = simple_result(&ram, &run, t + 4 * MIN, t + 9 * MIN, Verdict::CompletedNoErrors);
    res.coverage = Some(Coverage {
        requested_bytes: 8 * GIB,
        covered_bytes: 8 * GIB,
        inaccessible_bytes: Reading::Value(24 * GIB),
        note: "demo".into(),
    });
    r.finished(res)?;
    let mut read = TestSpec::new(TestKind::StorageRead, "Storage read \u{b7} Custom");
    read.params = json!({"path": "/dev/demo-nvme0n1"});
    let run = r.run_id();
    r.started(&run, &read, t + 10 * MIN)?;
    r.finished(simple_result(
        &read,
        &run,
        t + 10 * MIN,
        t + 10 * MIN + 1000,
        Verdict::Unsupported { reason: "the raw device needs the privileged helper".into() },
    ))?;
    r.end()?;

    // 3. A long run the user stopped, a GPU test that could not start, a network check with findings.
    let t = BASE_MS + 5 * 24 * HOUR + 22 * HOUR;
    let mut r = Rec::start(&store, 3, t)?;
    metrics(
        &mut r,
        t,
        t + 50 * MIN,
        30_000,
        t + 2 * MIN,
        t + 47 * MIN,
        Load { temp: 76.0, clock: 4.7e9, power: 110.0, throttle: false },
    )?;
    let sustained = cpu_stress("Sustained", "blend", 400);
    let run = r.run_id();
    r.started(&run, &sustained, t + 2 * MIN)?;
    r.progress(&run, t + 30 * MIN, 0.5, 0)?;
    r.finished(simple_result(
        &sustained,
        &run,
        t + 2 * MIN,
        t + 47 * MIN,
        Verdict::Interrupted { reason: "stopped by user".into() },
    ))?;
    let gpu_spec = TestSpec::new(TestKind::GpuCompute, "GPU compute \u{b7} Custom");
    let run = r.run_id();
    r.started(&run, &gpu_spec, t + 48 * MIN)?;
    r.finished(simple_result(
        &gpu_spec,
        &run,
        t + 48 * MIN,
        t + 48 * MIN + 1000,
        Verdict::Failed { reason: "no usable GPU: the demo has none to launch".into() },
    ))?;
    let net = TestSpec::new(TestKind::NetGuided, "Network check \u{b7} Custom");
    let run = r.run_id();
    r.started(&run, &net, t + 49 * MIN)?;
    r.finished(simple_result(&net, &run, t + 49 * MIN, t + 49 * MIN + 30_000, Verdict::ProblemsDetected { count: 2 }))?;
    r.end()?;

    // 4. A recording that stopped without an end record while a test was going.
    let t = BASE_MS + 8 * 24 * HOUR + 13 * HOUR;
    let mut r = Rec::start(&store, 4, t)?;
    metrics(
        &mut r,
        t,
        t + 4 * MIN,
        10_000,
        t + MIN,
        t + 4 * MIN,
        Load { temp: 70.0, clock: 4.5e9, power: 90.0, throttle: false },
    )?;
    let stress = cpu_stress("Quick check", "blend", 400);
    let run = r.run_id();
    r.started(&run, &stress, t + MIN)?;
    r.progress(&run, t + 3 * MIN, 0.4, 0)?;
    drop(r);
    Ok(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hypsicare_analyze::query::UNFINISHED_TEST_REASON;
    use std::time::Instant;

    #[test]
    fn the_demo_store_holds_every_verdict_and_state() {
        let t0 = Instant::now();
        let p = DemoProvider::default();
        let d = p.load(&CancelToken::new()).expect("loads");
        assert_eq!(d.sessions, 4);
        assert_eq!(d.rows.len(), 11, "rows: {:#?}", d.rows.iter().map(|r| (&r.test, &r.verdict)).collect::<Vec<_>>());
        assert!(d.notes.is_empty(), "{:?}", d.notes);
        let has = |f: fn(&Verdict) -> bool| d.rows.iter().any(|r| f(&r.verdict));
        assert!(has(|v| matches!(v, Verdict::CompletedNoErrors)));
        assert!(has(|v| matches!(v, Verdict::VerifiedErrors { .. })));
        assert!(has(|v| matches!(v, Verdict::ProblemsDetected { .. })));
        assert!(has(|v| matches!(v, Verdict::Interrupted { .. })));
        assert!(has(|v| matches!(v, Verdict::Failed { .. })));
        assert!(has(|v| matches!(v, Verdict::Unsupported { .. })));
        assert!(
            d.rows
                .iter()
                .any(|r| matches!(&r.verdict, Verdict::Interrupted { reason } if reason == UNFINISHED_TEST_REASON))
        );
        assert!(d.rows.iter().any(|r| r.score.is_some()));
        assert!(d.rows.iter().any(|r| r.tag.as_deref() == Some("baseline: stock")));
        assert!(d.rows.iter().any(|r| r.duration_open), "the unfinished run has an open duration");
        // newest first
        assert!(d.rows.windows(2).all(|w| w[0].started_ms >= w[1].started_ms));
        assert!(t0.elapsed() < Duration::from_secs(20), "took {:?}", t0.elapsed());
    }

    #[test]
    fn the_demo_comparison_has_scores_settings_errors_drivers_and_graphs() {
        let p = DemoProvider::default();
        let d = p.load(&CancelToken::new()).expect("loads");
        let find = |f: &dyn Fn(&crate::views::results::model::ResultRow) -> bool| {
            d.rows.iter().find(|r| r.test == "CPU stress" && f(r)).map(|r| r.key.clone()).expect("row")
        };
        let base = find(&|r| r.tag.is_some());
        let cand = find(&|r| r.errors > 0);
        let c = p.compare(&base, &cand, &CancelToken::new()).expect("compares");
        assert!(c.report.baseline_mark.is_some(), "the baseline carries the stock mark");
        assert_eq!(c.report.errors.candidate_errors, Some(4));
        assert_eq!(c.report.errors.baseline_errors, Some(0));
        assert_eq!(c.report.errors.candidate_first_error_ms, Some(142_000));
        assert!(c.report.params.iter().any(|d| d.path.contains("working_set")), "{:?}", c.report.params);
        let inv = c.report.inventory.as_ref().expect("inventory on both sides");
        assert!(inv.iter().any(|ch| ch.path.contains("nvidia_driver_version") && ch.notable), "{inv:?}");
        assert_eq!(c.graphs.len(), 4);
        let temp = &c.graphs[0];
        assert!(
            matches!(temp.series[0].baseline, Reading::Value(_))
                && matches!(temp.series[0].candidate, Reading::Value(_))
        );
        // the throttle counter exists on one side only: the other side says so, it is not zero
        let throttle = &c.graphs[3].series[0];
        assert!(matches!(throttle.baseline, Reading::Unavailable(_)), "{:?}", throttle.baseline);
        assert!(matches!(throttle.candidate, Reading::Value(_)));
        assert!(c.stock.is_none() || c.stock.as_ref().is_some_and(|s| !s.session.is_empty()));
    }

    #[test]
    fn scores_compare_when_both_runs_are_benchmarks() {
        let p = DemoProvider::default();
        let d = p.load(&CancelToken::new()).expect("loads");
        let benches: Vec<_> = d.rows.iter().filter(|r| r.test == "CPU benchmark").collect();
        assert_eq!(benches.len(), 2);
        let (older, newer) = (&benches[1].key, &benches[0].key);
        let c = p.compare(older, newer, &CancelToken::new()).expect("compares");
        let multi = c.report.scores.iter().find(|s| s.name == "Multi-core").expect("multi-core");
        assert!(multi.delta > 800.0 && multi.improved == Some(true));
        let single = c.report.scores.iter().find(|s| s.name == "Single-core").expect("single-core");
        assert_eq!(single.improved, Some(false), "a drop in a higher-is-better score is worse");
    }

    #[test]
    fn comparing_a_run_that_is_not_recorded_is_an_honest_error() {
        let p = DemoProvider::default();
        let d = p.load(&CancelToken::new()).expect("loads");
        let mut ghost = d.rows[0].key.clone();
        ghost.run = TestRunId("not-there".into());
        let err = p.compare(&d.rows[0].key, &ghost, &CancelToken::new()).expect_err("unknown run");
        assert!(err.detail.contains("not-there"), "{err:?}");
    }

    #[test]
    fn dropping_the_provider_removes_its_files() {
        let p = DemoProvider::default();
        let dir = p.dir.clone();
        p.load(&CancelToken::new()).expect("loads");
        assert!(dir.exists());
        drop(p);
        assert!(!dir.exists());
    }
}
