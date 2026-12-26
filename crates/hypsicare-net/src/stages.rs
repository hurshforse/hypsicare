//! Application connection stages for one destination: DNS, TCP connect, TLS handshake, first response byte.
//!
//! Each stage is timed and reported separately, so "the site is slow" can be localised to the stage that is
//! actually slow or failing. A failed stage ends the pipeline; later stages are reported as skipped with the
//! reason. Certificate problems are recorded as data ([`crate::tls::TlsInfo`]).

use crate::dns::{ResolveResult, resolve_host};
use crate::http::{MAX_HEAD_BYTES, Method, ResponseHead, Url, build_request, head_end, parse_response_head};
use crate::netio::{CancellableStream, ConnectError, connect_tcp};
use crate::tls::{TlsInfo, TrustConfig, build_roots, client_config, is_certificate_error, record_only_config};
use crate::util::dur_ms;
use hypsicare_core::{CancelToken, Missing, Reading, Unavailable};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The four stages, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Stage {
    /// Name resolution.
    Dns,
    /// TCP three-way handshake.
    Tcp,
    /// TLS handshake.
    Tls,
    /// Time from sending the request to the first response byte.
    FirstByte,
}

impl Stage {
    /// Lowercase label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Dns => "DNS",
            Self::Tcp => "TCP connect",
            Self::Tls => "TLS handshake",
            Self::FirstByte => "first byte",
        }
    }
}

/// How a stage ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StageStatus {
    /// Completed.
    Ok,
    /// Attempted and failed.
    Failed,
    /// Not attempted (earlier stage failed, or not applicable such as TLS on plain HTTP).
    Skipped,
}

/// Result of one stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageResult {
    /// Which stage.
    pub stage: Stage,
    /// Status.
    pub status: StageStatus,
    /// Duration (`Unavailable` unless the stage ran to a conclusion).
    pub elapsed_ms: Reading<f64>,
    /// What happened, in words (errors, server used, skip reason).
    pub detail: String,
}

impl StageResult {
    fn skipped(stage: Stage, why: impl Into<String>) -> Self {
        Self {
            stage,
            status: StageStatus::Skipped,
            elapsed_ms: Reading::missing_with(Unavailable::NotSampled, "stage not run"),
            detail: why.into(),
        }
    }

    fn ok(stage: Stage, d: Duration, detail: impl Into<String>) -> Self {
        Self { stage, status: StageStatus::Ok, elapsed_ms: Reading::Value(dur_ms(d)), detail: detail.into() }
    }

    fn failed(stage: Stage, d: Duration, detail: impl Into<String>) -> Self {
        Self { stage, status: StageStatus::Failed, elapsed_ms: Reading::Value(dur_ms(d)), detail: detail.into() }
    }
}

/// The complete report for one destination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StageReport {
    /// Host from the URL.
    pub host: String,
    /// Port from the URL.
    pub port: u16,
    /// `https`?
    pub tls_requested: bool,
    /// Stage results in order (always four entries).
    pub stages: Vec<StageResult>,
    /// Addresses DNS returned (or the literal).
    pub addresses: Vec<IpAddr>,
    /// The address actually connected to.
    pub connected_addr: Option<IpAddr>,
    /// TLS details, present once a handshake got far enough to learn them.
    pub tls: Option<TlsInfo>,
    /// HTTP status line result.
    pub http_status: Option<u16>,
    /// First failed stage, if any.
    pub failed_stage: Option<Stage>,
    /// Diagnostics about the trust store used.
    pub notes: Vec<String>,
    /// Raw DNS attempts (resolver, outcome, time) for the DNS stage.
    pub dns_attempts: Vec<crate::dns::DnsQueryResult>,
}

impl StageReport {
    /// A stage's result.
    #[must_use]
    pub fn stage(&self, s: Stage) -> &StageResult {
        // Constructed with all four stages; fall back to the first on a hand-edited report.
        self.stages.iter().find(|r| r.stage == s).unwrap_or(&self.stages[0])
    }

    /// Sum of the completed stages' durations.
    #[must_use]
    pub fn total_ms(&self) -> Reading<f64> {
        let v: Vec<f64> = self.stages.iter().filter_map(|s| s.elapsed_ms.value().copied()).collect();
        if v.is_empty() {
            Reading::missing_with(Unavailable::NotSampled, "no stage ran")
        } else {
            Reading::Value(v.iter().sum())
        }
    }
}

/// Knobs for the pipeline. Nothing here has a default pointing at a public service.
#[derive(Debug, Clone)]
pub struct StageOptions {
    /// Resolvers (address and port) to query directly. Ignored when the host is an IP literal.
    pub resolvers: Vec<SocketAddr>,
    /// Per DNS query timeout.
    pub dns_timeout: Duration,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// TLS handshake timeout.
    pub tls_timeout: Duration,
    /// Timeout for the first byte and response head.
    pub http_timeout: Duration,
    /// Certificate trust configuration.
    pub trust: TrustConfig,
}

impl Default for StageOptions {
    fn default() -> Self {
        Self {
            resolvers: Vec::new(),
            dns_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(3),
            tls_timeout: Duration::from_secs(5),
            http_timeout: Duration::from_secs(5),
            trust: TrustConfig::default(),
        }
    }
}

/// An established connection, plain or TLS.
pub(crate) enum Conn {
    /// Plain TCP.
    Plain(CancellableStream),
    /// TLS over TCP.
    Tls(Box<StreamOwned<ClientConnection, CancellableStream>>),
}

impl Conn {
    /// Moves the deadline of the underlying socket wrapper.
    pub(crate) fn set_deadline(&mut self, d: Instant) {
        match self {
            Self::Plain(s) => s.set_deadline(d),
            Self::Tls(s) => s.sock.set_deadline(d),
        }
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => match s.read(buf) {
                // A peer that closes without close_notify (common with `Connection: close`) is an end of stream here.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                other => other,
            },
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn rustls_error(e: &io::Error) -> Option<&rustls::Error> {
    e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>())
}

fn base_report(url: &Url) -> StageReport {
    StageReport {
        host: url.host.clone(),
        port: url.port,
        tls_requested: url.tls,
        stages: vec![
            StageResult::skipped(Stage::Dns, "not run"),
            StageResult::skipped(Stage::Tcp, "not run"),
            StageResult::skipped(Stage::Tls, "not run"),
            StageResult::skipped(Stage::FirstByte, "not run"),
        ],
        addresses: Vec::new(),
        connected_addr: None,
        tls: None,
        http_status: None,
        failed_stage: None,
        notes: Vec::new(),
        dns_attempts: Vec::new(),
    }
}

fn set(report: &mut StageReport, r: StageResult) {
    if r.status == StageStatus::Failed && report.failed_stage.is_none() {
        report.failed_stage = Some(r.stage);
    }
    if let Some(slot) = report.stages.iter_mut().find(|s| s.stage == r.stage) {
        *slot = r;
    }
}

fn skip_rest(report: &mut StageReport, from: Stage, why: &str) {
    let order = [Stage::Dns, Stage::Tcp, Stage::Tls, Stage::FirstByte];
    let start = order.iter().position(|s| *s == from).unwrap_or(0);
    for s in &order[start..] {
        set(report, StageResult::skipped(*s, why));
    }
}

/// Runs DNS, TCP and TLS for `url` and returns the live connection (if all succeeded) with the partial report.
pub(crate) fn establish(url: &Url, opts: &StageOptions, cancel: &CancelToken) -> (Option<Conn>, StageReport) {
    let mut rep = base_report(url);

    // --- DNS -------------------------------------------------------------------------------------------------
    let addrs: Vec<IpAddr> = if let Some(ip) = url.ip_literal() {
        set(&mut rep, StageResult::skipped(Stage::Dns, "host is an IP literal"));
        vec![ip]
    } else if opts.resolvers.is_empty() {
        set(
            &mut rep,
            StageResult::failed(
                Stage::Dns,
                Duration::ZERO,
                "no DNS resolver configured (resolv.conf empty and none supplied)",
            ),
        );
        skip_rest(&mut rep, Stage::Tcp, "DNS failed");
        return (None, rep);
    } else {
        let r: ResolveResult = resolve_host(&opts.resolvers, &url.host, opts.dns_timeout, cancel);
        rep.dns_attempts = r.attempts.clone();
        if r.addresses.is_empty() {
            let why = r
                .attempts
                .last()
                .map_or_else(|| "no query sent".to_string(), |a| format!("{:?} from {}", a.outcome, a.server));
            set(
                &mut rep,
                StageResult::failed(
                    Stage::Dns,
                    Duration::from_secs_f64(r.elapsed_ms / 1000.0),
                    format!("resolution failed: {why}"),
                ),
            );
            skip_rest(&mut rep, Stage::Tcp, "DNS failed");
            return (None, rep);
        }
        let srv = r.server.map_or_else(String::new, |s| format!(" via {s}"));
        set(
            &mut rep,
            StageResult::ok(
                Stage::Dns,
                Duration::from_secs_f64(r.elapsed_ms / 1000.0),
                format!("{}{srv}", crate::util::counted(r.addresses.len() as u64, "address", "addresses")),
            ),
        );
        r.addresses
    };
    rep.addresses = addrs.clone();

    // --- TCP -------------------------------------------------------------------------------------------------
    let mut last_err = String::new();
    let mut connected: Option<(std::net::TcpStream, Duration, IpAddr)> = None;
    let tcp_start = Instant::now();
    for ip in &addrs {
        match connect_tcp(SocketAddr::new(*ip, url.port), opts.connect_timeout, cancel) {
            Ok((s, d)) => {
                connected = Some((s, d, *ip));
                break;
            }
            Err(ConnectError::Cancelled) => {
                set(&mut rep, StageResult::failed(Stage::Tcp, tcp_start.elapsed(), "cancelled"));
                skip_rest(&mut rep, Stage::Tls, "cancelled");
                return (None, rep);
            }
            Err(e) => last_err = format!("{ip}: {e}"),
        }
    }
    let Some((stream, tcp_d, ip)) = connected else {
        set(&mut rep, StageResult::failed(Stage::Tcp, tcp_start.elapsed(), last_err));
        skip_rest(&mut rep, Stage::Tls, "TCP connect failed");
        return (None, rep);
    };
    set(&mut rep, StageResult::ok(Stage::Tcp, tcp_d, format!("connected to {ip}:{}", url.port)));
    rep.connected_addr = Some(ip);

    // --- TLS -------------------------------------------------------------------------------------------------
    if !url.tls {
        set(&mut rep, StageResult::skipped(Stage::Tls, "plain http"));
        let cs = CancellableStream::new(stream, cancel.clone(), Instant::now() + opts.http_timeout);
        return (Some(Conn::Plain(cs)), rep);
    }
    let (roots, notes) = build_roots(&opts.trust);
    rep.notes.extend(notes);
    let cfg = match client_config(roots) {
        Ok(c) => c,
        Err(m) => {
            set(&mut rep, StageResult::failed(Stage::Tls, Duration::ZERO, m.detail));
            skip_rest(&mut rep, Stage::FirstByte, "TLS setup failed");
            return (None, rep);
        }
    };
    let Ok(name) = ServerName::try_from(url.host.clone()) else {
        set(&mut rep, StageResult::failed(Stage::Tls, Duration::ZERO, "host is not a valid TLS server name"));
        skip_rest(&mut rep, Stage::FirstByte, "TLS failed");
        return (None, rep);
    };
    let tls_start = Instant::now();
    let conn = match ClientConnection::new(cfg, name.clone()) {
        Ok(c) => c,
        Err(e) => {
            set(&mut rep, StageResult::failed(Stage::Tls, tls_start.elapsed(), format!("TLS setup failed: {e}")));
            skip_rest(&mut rep, Stage::FirstByte, "TLS failed");
            return (None, rep);
        }
    };
    let cs = CancellableStream::new(stream, cancel.clone(), tls_start + opts.tls_timeout);
    let mut tls = StreamOwned::new(conn, cs);
    while tls.conn.is_handshaking() {
        if let Err(e) = tls.conn.complete_io(&mut tls.sock) {
            let elapsed = tls_start.elapsed();
            if let Some(re) = rustls_error(&e).filter(|re| is_certificate_error(re)) {
                // Verification failure is data. Re-handshake without verification (no application data is sent)
                // to learn what the server negotiates.
                let msg = re.to_string();
                let info = probe_unverified(SocketAddr::new(ip, url.port), name, opts.tls_timeout, cancel, &msg);
                set(
                    &mut rep,
                    StageResult::failed(Stage::Tls, elapsed, format!("certificate verification failed: {msg}")),
                );
                rep.tls = Some(info);
            } else if e.kind() == io::ErrorKind::Interrupted {
                set(&mut rep, StageResult::failed(Stage::Tls, elapsed, "cancelled"));
            } else {
                set(&mut rep, StageResult::failed(Stage::Tls, elapsed, format!("handshake failed: {e}")));
            }
            skip_rest(&mut rep, Stage::FirstByte, "TLS failed");
            return (None, rep);
        }
    }
    let info = TlsInfo::from_connection(&tls.conn, true, None);
    let detail = format!(
        "{} {}",
        info.version.value().map_or("?", String::as_str),
        info.cipher.value().map_or("?", String::as_str)
    );
    set(&mut rep, StageResult::ok(Stage::Tls, tls_start.elapsed(), detail));
    rep.tls = Some(info);
    (Some(Conn::Tls(Box::new(tls))), rep)
}

/// Diagnostic handshake with verification disabled; returns what was negotiated, flagged unverified.
fn probe_unverified(
    addr: SocketAddr,
    name: ServerName<'static>,
    timeout: Duration,
    cancel: &CancelToken,
    verification_error: &str,
) -> TlsInfo {
    let unknown = |why: &str| TlsInfo {
        version: Reading::Unavailable(Missing::with_detail(Unavailable::Error, why)),
        cipher: Reading::Unavailable(Missing::with_detail(Unavailable::Error, why)),
        alpn: None,
        verified: false,
        verification_error: Some(verification_error.to_string()),
    };
    let Ok(cfg) = record_only_config() else { return unknown("could not build diagnostic TLS config") };
    let Ok((stream, _)) = connect_tcp(addr, timeout, cancel) else {
        return unknown("second connection for diagnostics failed");
    };
    let Ok(conn) = ClientConnection::new(cfg, name) else { return unknown("diagnostic TLS setup failed") };
    let mut s = StreamOwned::new(conn, CancellableStream::new(stream, cancel.clone(), Instant::now() + timeout));
    while s.conn.is_handshaking() {
        if s.conn.complete_io(&mut s.sock).is_err() {
            return unknown("diagnostic handshake failed");
        }
    }
    let info = TlsInfo::from_connection(&s.conn, false, Some(verification_error.to_string()));
    s.conn.send_close_notify();
    let _ = s.conn.complete_io(&mut s.sock);
    info
}

/// Reads a response head from `conn`, returning `(first_byte_at, head_bytes, leftover_body_bytes)`.
///
/// `first_byte_at` is the instant the first byte arrived. Errors carry a human message.
pub(crate) fn read_head(conn: &mut Conn) -> Result<(Instant, Vec<u8>, Vec<u8>), String> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 2048];
    let mut first: Option<Instant> = None;
    loop {
        match conn.read(&mut chunk) {
            Ok(0) => {
                return Err(if first.is_none() {
                    "connection closed before any response byte".to_string()
                } else {
                    "connection closed inside the response head".to_string()
                });
            }
            Ok(n) => {
                first.get_or_insert_with(Instant::now);
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = head_end(&buf) {
                    let rest = buf.split_off(end);
                    return Ok((first.unwrap_or_else(Instant::now), buf, rest));
                }
                if buf.len() > MAX_HEAD_BYTES {
                    return Err("response head larger than 16 KiB".to_string());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err(if first.is_none() {
                    "no response byte before the timeout".to_string()
                } else {
                    "response head incomplete at the timeout".to_string()
                });
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err("cancelled".to_string()),
            Err(e) => return Err(format!("read error: {e}")),
        }
    }
}

/// Runs the full pipeline with a `HEAD` (or `GET`, headers only) request and closes the connection.
#[must_use]
pub fn run_stages(url: &Url, method: Method, opts: &StageOptions, cancel: &CancelToken) -> StageReport {
    let (conn, mut rep) = establish(url, opts, cancel);
    let Some(mut conn) = conn else { return rep };
    conn.set_deadline(Instant::now() + opts.http_timeout);
    let req = build_request(method, url, None);
    let sent = Instant::now();
    if let Err(e) = conn.write_all(&req).and_then(|()| conn.flush()) {
        set(&mut rep, StageResult::failed(Stage::FirstByte, sent.elapsed(), format!("sending request failed: {e}")));
        return rep;
    }
    match read_head(&mut conn) {
        Ok((first, head, _)) => {
            let d = first.saturating_duration_since(sent);
            match parse_response_head(&head) {
                Some(ResponseHead { status, .. }) => {
                    rep.http_status = Some(status);
                    set(&mut rep, StageResult::ok(Stage::FirstByte, d, format!("HTTP {status}")));
                }
                None => {
                    set(&mut rep, StageResult::failed(Stage::FirstByte, d, "first bytes were not an HTTP/1.x response"))
                }
            }
        }
        Err(why) => set(&mut rep, StageResult::failed(Stage::FirstByte, sent.elapsed(), why)),
    }
    rep
}

/// Shared helper: keep `Arc` in scope for config sharing in callers.
#[allow(dead_code)]
pub(crate) fn _assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Arc<rustls::ClientConfig>>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{FakeDns, HttpKnobs, TcpServer, TestPki, http_handler};
    use std::net::Ipv4Addr;
    use std::sync::atomic::Ordering;

    fn opts(dns: &FakeDns, pki: Option<&TestPki>) -> StageOptions {
        StageOptions {
            resolvers: vec![dns.addr()],
            dns_timeout: Duration::from_millis(500),
            connect_timeout: Duration::from_secs(1),
            tls_timeout: Duration::from_secs(2),
            http_timeout: Duration::from_secs(2),
            trust: TrustConfig {
                use_system_roots: false,
                extra_roots_pem: pki.map(|p| vec![p.cert_pem()]).unwrap_or_default(),
            },
        }
    }

    fn url(scheme: &str, host: &str, port: u16) -> Url {
        Url::parse(&format!("{scheme}://{host}:{port}/bytes/10")).unwrap()
    }

    #[test]
    fn plain_http_all_stages() {
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let knobs = Arc::new(HttpKnobs::default());
        knobs.first_byte_delay_ms.store(120, Ordering::Relaxed);
        let srv = TcpServer::start(http_handler(knobs));
        let rep = run_stages(
            &url("http", "web.test", srv.addr().port()),
            Method::Head,
            &opts(&dns, None),
            &CancelToken::new(),
        );
        assert_eq!(rep.failed_stage, None, "{rep:?}");
        assert_eq!(rep.stage(Stage::Dns).status, StageStatus::Ok);
        assert_eq!(rep.stage(Stage::Tcp).status, StageStatus::Ok);
        assert_eq!(rep.stage(Stage::Tls).status, StageStatus::Skipped);
        assert_eq!(rep.http_status, Some(200));
        assert_eq!(rep.connected_addr, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let fb = *rep.stage(Stage::FirstByte).elapsed_ms.value().unwrap();
        assert!((100.0..1500.0).contains(&fb), "first byte {fb}");
        assert!(rep.total_ms().is_value());
    }

    #[test]
    fn tls_trusted_by_test_root_records_version_and_cipher() {
        let dns = FakeDns::start(&[("tls.test", Ipv4Addr::LOCALHOST)]);
        let pki = TestPki::new(&["tls.test"]);
        let srv = TcpServer::start_tls(&pki, http_handler(Arc::new(HttpKnobs::default())));
        let rep = run_stages(
            &url("https", "tls.test", srv.addr().port()),
            Method::Head,
            &opts(&dns, Some(&pki)),
            &CancelToken::new(),
        );
        assert_eq!(rep.failed_stage, None, "{rep:?}");
        let tls = rep.tls.as_ref().unwrap();
        assert!(tls.verified && tls.verification_error.is_none());
        assert_eq!(tls.version.value().map(String::as_str), Some("TLSv1_3"));
        assert!(tls.cipher.value().is_some_and(|c| c.contains("TLS13")), "{:?}", tls.cipher);
        assert_eq!(rep.http_status, Some(200));
    }

    #[test]
    fn untrusted_certificate_is_data_not_a_crash() {
        let dns = FakeDns::start(&[("tls.test", Ipv4Addr::LOCALHOST)]);
        let pki = TestPki::new(&["tls.test"]);
        let srv = TcpServer::start_tls(&pki, http_handler(Arc::new(HttpKnobs::default())));
        // The client does not trust the test certificate.
        let rep = run_stages(
            &url("https", "tls.test", srv.addr().port()),
            Method::Head,
            &opts(&dns, None),
            &CancelToken::new(),
        );
        assert_eq!(rep.failed_stage, Some(Stage::Tls));
        let tls = rep.tls.as_ref().unwrap();
        assert!(!tls.verified);
        assert!(
            tls.verification_error.as_deref().is_some_and(|e| e.contains("UnknownIssuer") || e.contains("unknown")),
            "{tls:?}"
        );
        // Version/cipher still learned through the diagnostic handshake.
        assert!(tls.version.is_value() && tls.cipher.is_value());
        assert_eq!(rep.stage(Stage::FirstByte).status, StageStatus::Skipped);
        assert!(rep.http_status.is_none(), "no application data may be sent on an unverified connection");
    }

    #[test]
    fn wrong_host_name_is_a_verification_error() {
        let dns = FakeDns::start(&[("other.test", Ipv4Addr::LOCALHOST)]);
        let pki = TestPki::new(&["tls.test"]);
        let srv = TcpServer::start_tls(&pki, http_handler(Arc::new(HttpKnobs::default())));
        let rep = run_stages(
            &url("https", "other.test", srv.addr().port()),
            Method::Head,
            &opts(&dns, Some(&pki)),
            &CancelToken::new(),
        );
        assert_eq!(rep.failed_stage, Some(Stage::Tls));
        let e = rep.tls.unwrap().verification_error.unwrap();
        assert!(e.contains("not valid for name"), "{e}");
    }

    #[test]
    fn dns_failures_stop_the_pipeline_with_reason() {
        let dns = FakeDns::start(&[]);
        let rep = run_stages(&url("http", "missing.test", 80), Method::Head, &opts(&dns, None), &CancelToken::new());
        assert_eq!(rep.failed_stage, Some(Stage::Dns));
        assert!(rep.stage(Stage::Dns).detail.contains("NxDomain"), "{}", rep.stage(Stage::Dns).detail);
        assert_eq!(rep.stage(Stage::Tcp).status, StageStatus::Skipped);
        let silent = FakeDns::start_silent();
        let rep = run_stages(&url("http", "x.test", 80), Method::Head, &opts(&silent, None), &CancelToken::new());
        assert_eq!(rep.failed_stage, Some(Stage::Dns));
        assert!(rep.stage(Stage::Dns).detail.contains("Timeout"));
        let mut o = opts(&dns, None);
        o.resolvers.clear();
        assert!(
            run_stages(&url("http", "x.test", 80), Method::Head, &o, &CancelToken::new())
                .stage(Stage::Dns)
                .detail
                .contains("no DNS resolver")
        );
    }

    #[test]
    fn tcp_refused_and_literal_ip_skips_dns() {
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let rep =
            run_stages(&url("http", "127.0.0.1", closed), Method::Head, &StageOptions::default(), &CancelToken::new());
        assert_eq!(rep.stage(Stage::Dns).status, StageStatus::Skipped);
        assert_eq!(rep.failed_stage, Some(Stage::Tcp));
        assert!(rep.stage(Stage::Tcp).detail.contains("refused"));
    }

    /// Through a TCP proxy: added path latency shows up in the stages that cross it, and a stalled path (the proxy
    /// accepts and then forwards nothing) is localised to the first-byte stage, not to DNS or TCP.
    #[test]
    fn tcp_proxy_delay_and_stall_are_localised_to_the_right_stage() {
        let dns = FakeDns::start(&[("web.test", Ipv4Addr::LOCALHOST)]);
        let origin = TcpServer::start(http_handler(Arc::new(HttpKnobs::default())));
        let proxy = crate::testkit::LossyTcpProxy::start(origin.addr());
        proxy.knobs.delay_ms.store(150, Ordering::Relaxed);
        let rep = run_stages(
            &url("http", "web.test", proxy.addr().port()),
            Method::Head,
            &opts(&dns, None),
            &CancelToken::new(),
        );
        assert_eq!(rep.failed_stage, None, "{rep:?}");
        let tcp = *rep.stage(Stage::Tcp).elapsed_ms.value().unwrap();
        let fb = *rep.stage(Stage::FirstByte).elapsed_ms.value().unwrap();
        assert!(tcp < 100.0, "the handshake completes in the kernel and is not delayed: {tcp}");
        assert!(fb >= 280.0, "request and response each cross the delaying proxy once: {fb}");

        proxy.knobs.delay_ms.store(0, Ordering::Relaxed);
        proxy.knobs.blackhole.store(true, Ordering::Relaxed);
        let o = StageOptions { http_timeout: Duration::from_millis(400), ..opts(&dns, None) };
        let rep = run_stages(&url("http", "web.test", proxy.addr().port()), Method::Head, &o, &CancelToken::new());
        assert_eq!(rep.failed_stage, Some(Stage::FirstByte), "{rep:?}");
        assert_eq!(rep.stage(Stage::Tcp).status, StageStatus::Ok, "TCP connected; only the response never came");
        assert_eq!(rep.http_status, None);
    }

    #[test]
    fn non_http_server_and_silent_server_fail_first_byte() {
        let junk = TcpServer::start(|s| {
            let _ = s.write_all(b"SSH-2.0-test\r\n\r\n");
        });
        let o = StageOptions { http_timeout: Duration::from_millis(400), ..StageOptions::default() };
        let rep = run_stages(&url("http", "127.0.0.1", junk.addr().port()), Method::Head, &o, &CancelToken::new());
        assert_eq!(rep.failed_stage, Some(Stage::FirstByte));
        assert!(rep.stage(Stage::FirstByte).detail.contains("not an HTTP"));
        let mute = TcpServer::start(|s| {
            let mut b = [0_u8; 512];
            let _ = s.read(&mut b);
            std::thread::sleep(Duration::from_millis(900));
        });
        let rep = run_stages(&url("http", "127.0.0.1", mute.addr().port()), Method::Head, &o, &CancelToken::new());
        assert_eq!(rep.failed_stage, Some(Stage::FirstByte));
        assert!(rep.stage(Stage::FirstByte).detail.contains("timeout"), "{}", rep.stage(Stage::FirstByte).detail);
    }

    #[test]
    fn cancellation_interrupts_a_stalled_response() {
        let mute = TcpServer::start(|s| {
            let mut b = [0_u8; 512];
            let _ = s.read(&mut b);
            std::thread::sleep(Duration::from_millis(1500));
        });
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            c2.cancel();
        });
        let o = StageOptions { http_timeout: Duration::from_secs(30), ..StageOptions::default() };
        let t = Instant::now();
        let rep = run_stages(&url("http", "127.0.0.1", mute.addr().port()), Method::Head, &o, &cancel);
        h.join().unwrap();
        assert!(t.elapsed() < Duration::from_millis(700), "{:?}", t.elapsed());
        assert_eq!(rep.stage(Stage::FirstByte).detail, "cancelled");
    }
}
