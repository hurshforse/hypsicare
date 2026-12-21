//! Shared helpers for the headless integration tests. Every test runs the whole application inside an
//! `egui_kittest` harness: no window, no display server, demo data on a manual clock, all state under a
//! temporary home directory.
#![allow(dead_code, unreachable_pub, missing_docs)]

use egui_kittest::Harness;
use egui_kittest::kittest::{By, NodeT, Queryable};
use hypsicare_app::app::AppInit;
use hypsicare_app::headless::{Shell, harness, settle};
use hypsicare_app::services::ServiceParts;
use hypsicare_app::services::demo::{DemoSource, ManualClock};
use hypsicare_app::services::recorder::FakeRecorder;
use hypsicare_app::services::source::{
    Capability, DataSource, EventSource, PreviousRunNotice, SamplerLink, SamplerStats, SourceInfo, TopProcess,
};
use hypsicare_app::state::Settings;
use hypsicare_core::Paths;
use hypsicare_core::{CancelToken, Missing, Reading};
use std::sync::Arc;
use std::time::Duration;

/// A fixed "now" for the demo clock: 2026-12-20 03:00:00 UTC.
pub const NOW_MS: i64 = 1_797_735_600_000;

/// A temp home that stays alive as long as the returned guard.
pub struct Home {
    pub dir: tempfile::TempDir,
    pub paths: Paths,
}

impl Home {
    /// An empty home, optionally with the welcome panel already dismissed.
    pub fn new(welcome_dismissed: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(dir.path());
        if welcome_dismissed {
            let s = Settings { welcome_dismissed: true, ..Settings::default() };
            s.save(&paths).expect("save settings");
        }
        Self { dir, paths }
    }
}

/// Demo init on a manual clock under `home`.
pub fn demo_init(home: &Home) -> (AppInit, ManualClock) {
    let clock = ManualClock::new(NOW_MS);
    let mut init = AppInit::new(home.paths.clone());
    init.demo = true;
    init.parts = Some(ServiceParts::demo(clock.as_clock()));
    init.clock = Some(clock.as_clock());
    (init, clock)
}

/// Like [`demo_init`] but with a given recorder fake.
pub fn init_with_recorder(home: &Home, rec: Arc<FakeRecorder>) -> AppInit {
    let (mut init, _) = demo_init(home);
    let mut parts = ServiceParts::demo(ManualClock::new(NOW_MS).as_clock());
    parts.recorder = rec;
    init.parts = Some(parts);
    init
}

/// A settled harness at 1280x720 (no renderer).
pub fn settled(init: AppInit) -> Harness<'static, Shell> {
    let mut h = harness(init, (1280.0, 720.0), false);
    assert!(settle(&mut h, Duration::from_secs(10)), "the demo data did not arrive in time");
    h
}

/// Every non-empty accessible label and value in the tree.
pub fn all_texts(h: &Harness<'static, Shell>) -> Vec<String> {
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

/// The demo source dressed as a *real* one: `synthetic()` is false (so settings are persisted like in a live
/// run) and the busiest process has an arbitrary name.
pub struct RealisticSource {
    inner: DemoSource,
    top_name: String,
}

impl RealisticSource {
    pub fn new(clock: &ManualClock, top_name: &str) -> Arc<Self> {
        Arc::new(Self { inner: DemoSource::with_clock(clock.as_clock()), top_name: top_name.to_string() })
    }
}

struct NamedLink {
    inner: Box<dyn SamplerLink>,
    name: String,
}

impl SamplerLink for NamedLink {
    fn drain(&self) -> Vec<hypsicare_collect::Batch> {
        self.inner.drain()
    }
    fn set_interval(&self, d: Duration) {
        self.inner.set_interval(d);
    }
    fn interval(&self) -> Duration {
        self.inner.interval()
    }
    fn stats(&self) -> SamplerStats {
        self.inner.stats()
    }
    fn top_processes(&self, n: usize) -> Reading<Vec<TopProcess>> {
        self.inner.top_processes(n).map(|mut v| {
            if let Some(first) = v.first_mut() {
                first.name = self.name.clone();
            }
            v
        })
    }
    fn info(&self) -> SourceInfo {
        self.inner.info()
    }
    fn stop(self: Box<Self>) {
        self.inner.stop();
    }
}

impl DataSource for RealisticSource {
    fn label(&self) -> &'static str {
        "live"
    }
    fn synthetic(&self) -> bool {
        false
    }
    fn now_ms(&self) -> i64 {
        self.inner.now_ms()
    }
    fn start_sampler(&self, i: Duration, c: &CancelToken) -> Result<Box<dyn SamplerLink>, Missing> {
        let inner = self.inner.start_sampler(i, c)?;
        Ok(Box::new(NamedLink { inner, name: self.top_name.clone() }))
    }
    fn probe_tools(&self) -> Vec<Capability> {
        self.inner.probe_tools()
    }
    fn previous_run(&self) -> Option<PreviousRunNotice> {
        None
    }
    fn events(&self) -> Arc<dyn EventSource> {
        self.inner.events()
    }
}

/// An init whose source looks real (see [`RealisticSource`]) under `home`.
pub fn realistic_init(home: &Home, top_name: &str) -> AppInit {
    let clock = ManualClock::new(NOW_MS);
    let mut init = AppInit::new(home.paths.clone());
    let mut parts = ServiceParts::demo(clock.as_clock());
    parts.source = RealisticSource::new(&clock, top_name);
    init.parts = Some(parts);
    init.clock = Some(clock.as_clock());
    init
}

/// Writes `text` as the home's `config.toml`.
pub fn write_config(home: &Home, text: &str) {
    std::fs::create_dir_all(home.paths.config_dir()).expect("mkdir");
    std::fs::write(home.paths.config_file(), text).expect("write config");
}
