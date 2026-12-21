//! The real provider: `hypsicare-net` against the running system.
//!
//! Reading the snapshot sends no packet. The two tests send probes only when the user confirmed them in the
//! view; their targets are the machine's own gateway and resolvers plus the endpoints the user typed.

use super::provider::{GuidedOutcome, NetProvider, ThroughputOutcome};
use hypsicare_core::{CancelToken, CommandRunner, DiagnosticTest, Missing, RealCommandRunner, SysRoot, TestSink};
use hypsicare_net::{GuidedConfig, NetGuidedTest, NetThroughputTest, NetworkSnapshot, ThroughputConfig};
use std::sync::Arc;

/// The real machine (or a fixture tree in the tests).
pub(crate) struct LiveNet {
    root: SysRoot,
    runner: Arc<dyn CommandRunner>,
    guided: GuidedConfig,
    throughput: ThroughputConfig,
}

impl LiveNet {
    /// The running system: the real `/proc`, `/sys`, `/etc` and real tool spawning.
    pub(crate) fn real() -> Self {
        Self::with_environment(
            SysRoot::real(),
            Arc::new(RealCommandRunner::new()),
            GuidedConfig::default(),
            ThroughputConfig::default(),
        )
    }

    /// A provider over another root and runner, with base configurations (the tests pin the gateway and
    /// the resolvers to loopback addresses this way).
    pub(crate) fn with_environment(
        root: SysRoot,
        runner: Arc<dyn CommandRunner>,
        guided: GuidedConfig,
        throughput: ThroughputConfig,
    ) -> Self {
        Self { root, runner, guided, throughput }
    }
}

impl NetProvider for LiveNet {
    fn label(&self) -> &'static str {
        "live"
    }

    fn snapshot(&self) -> Result<NetworkSnapshot, Missing> {
        Ok(NetworkSnapshot::read(&self.root, &*self.runner, true))
    }

    fn guided_base(&self) -> GuidedConfig {
        self.guided.clone()
    }

    fn throughput_base(&self) -> ThroughputConfig {
        self.throughput.clone()
    }

    fn run_guided(
        &self,
        cfg: GuidedConfig,
        cancel: &CancelToken,
        sink: &dyn TestSink,
    ) -> Result<GuidedOutcome, Missing> {
        let mut test = NetGuidedTest::with_environment(cfg, self.root.clone(), Arc::clone(&self.runner));
        let result = test.run(cancel, sink);
        GuidedOutcome::new(result, test.last_report().cloned())
    }

    fn run_throughput(
        &self,
        cfg: ThroughputConfig,
        cancel: &CancelToken,
        sink: &dyn TestSink,
    ) -> Result<ThroughputOutcome, Missing> {
        let mut test = NetThroughputTest::with_environment(cfg, self.root.clone(), Arc::clone(&self.runner));
        let result = test.run(cancel, sink);
        ThroughputOutcome::new(result, test.last_report().cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::views::network::provider::Progress;
    use hypsicare_core::{ScriptedCommandRunner, Verdict};
    use hypsicare_net::probe::ProbeMethod;
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, TcpListener};

    /// A loopback HTTP server that answers every request with a tiny 200 until dropped.
    struct Server {
        port: u16,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Server {
        fn start() -> Self {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind loopback");
            listener.set_nonblocking(true).expect("nonblocking");
            let port = listener.local_addr().expect("addr").port();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut s, _)) => {
                            let _ = s.set_read_timeout(Some(std::time::Duration::from_millis(200)));
                            let mut buf = [0u8; 512];
                            let _ = s.read(&mut buf);
                            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                    }
                }
            });
            Self { port, stop, handle: Some(handle) }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn quiet_runner() -> Arc<dyn CommandRunner> {
        let r = ScriptedCommandRunner::new();
        r.absent("iw");
        r.absent("resolvectl");
        Arc::new(r)
    }

    #[test]
    fn the_snapshot_of_an_empty_machine_is_all_unavailable_and_sends_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let live = LiveNet::with_environment(
            SysRoot::new(dir.path()),
            quiet_runner(),
            GuidedConfig::default(),
            ThroughputConfig::default(),
        );
        let s = live.snapshot().expect("snapshot");
        assert!(s.interfaces.is_unavailable() && s.default_gateway.is_unavailable());
    }

    #[test]
    fn the_guided_test_runs_against_loopback_only_and_reports_lanes() {
        let server = Server::start();
        let dir = tempfile::tempdir().expect("tempdir");
        let base = GuidedConfig {
            gateway: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            gateway_tcp_port: server.port,
            probe_method: ProbeMethod::Tcp,
            probe_interval_ms: 100,
            duration_secs: 2.0,
            ..GuidedConfig::default()
        };
        let live =
            LiveNet::with_environment(SysRoot::new(dir.path()), quiet_runner(), base, ThroughputConfig::default());
        let mut cfg = live.guided_base();
        cfg.destination = Some(format!("http://127.0.0.1:{}/", server.port));
        let progress = Progress::default();
        let out = live.run_guided(cfg, &CancelToken::new(), &progress).expect("outcome");
        assert!(out.report.gateway.is_value(), "the gateway lane has data: {:?}", out.report.gateway);
        assert!(out.report.destination.is_value());
        assert!(out.report.dns_unavailable.is_some(), "no resolver is configured in the fixture root");
        assert!(!out.report.findings.is_empty());
        assert!(!matches!(out.result.verdict, Verdict::Failed { .. }));
    }

    #[test]
    fn a_test_without_endpoints_explains_instead_of_reporting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let live = LiveNet::with_environment(
            SysRoot::new(dir.path()),
            quiet_runner(),
            GuidedConfig::default(),
            ThroughputConfig::default(),
        );
        let e = live
            .run_throughput(ThroughputConfig::default(), &CancelToken::new(), &Progress::default())
            .expect_err("nothing configured");
        assert!(e.detail.contains("Nothing was contacted"), "{e:?}");
    }
}
