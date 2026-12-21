//! Loopback test servers. Everything binds `127.0.0.1` on an ephemeral port; nothing here ever leaves the host.
//!
//! * [`FakeDns`]: UDP DNS server with a name table, NXDOMAIN, silent, noisy and SERVFAIL modes.
//! * [`LossyUdpProxy`]: forwards datagrams to an upstream with controllable loss, delay and blackhole.
//! * [`LossyTcpProxy`]: forwards TCP streams with controllable delay, truncation, resets and a blackhole.
//! * [`StallableListener`]: a TCP listener that can be made to swallow SYNs (a real connect timeout on loopback).
//! * [`TcpServer`]: accept loop that hands each connection to a closure (optionally behind TLS).
//! * [`http_handler`]: a tiny HTTP/1.1 server behaviour (HEAD/GET/PUT/POST, throttling, first-byte delay).
//! * [`TestPki`]: an `rcgen` certificate trusted only by the test that builds the client config from it.

use crate::dns::{RecordType, build_query};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Behaviour switches shared between a test and its server thread.
#[derive(Debug, Default)]
pub(crate) struct Knobs {
    /// Drop everything.
    pub blackhole: AtomicBool,
    /// Answer SERVFAIL (DNS only).
    pub servfail: AtomicBool,
    /// Delay each response by this many milliseconds.
    pub delay_ms: AtomicU64,
    /// Extra delay added to every second response (alternating latency, i.e. jitter).
    pub jitter_ms: AtomicU64,
    /// Drop every Nth datagram (0 = never).
    pub drop_every: AtomicU64,
    /// Datagrams/queries/connections seen.
    pub seen: AtomicU64,
}

/// A fake authoritative+recursive DNS server.
pub(crate) struct FakeDns {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Live behaviour switches.
    pub knobs: Arc<Knobs>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, PartialEq)]
enum DnsMode {
    Normal,
    Silent,
    Noisy,
}

impl FakeDns {
    /// A server that knows `table` (name to IPv4) and answers NXDOMAIN for anything else.
    pub(crate) fn start(table: &[(&str, Ipv4Addr)]) -> Self {
        Self::spawn(table, DnsMode::Normal)
    }

    /// A server that receives queries and never answers.
    pub(crate) fn start_silent() -> Self {
        Self::spawn(&[], DnsMode::Silent)
    }

    /// Like [`FakeDns::start`] but first sends a datagram with a wrong id (a stray/spoofed reply).
    pub(crate) fn start_noisy(table: &[(&str, Ipv4Addr)]) -> Self {
        Self::spawn(table, DnsMode::Noisy)
    }

    /// Like [`FakeDns::start`] but listening on the IPv6 loopback; `None` where the host has no `::1`.
    pub(crate) fn start_v6(table: &[(&str, Ipv4Addr)]) -> Option<Self> {
        let sock = UdpSocket::bind((std::net::Ipv6Addr::LOCALHOST, 0)).ok()?;
        Some(Self::spawn_on(sock, table, DnsMode::Normal))
    }

    fn spawn(table: &[(&str, Ipv4Addr)], mode: DnsMode) -> Self {
        let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind fake dns");
        Self::spawn_on(sock, table, mode)
    }

    fn spawn_on(sock: UdpSocket, table: &[(&str, Ipv4Addr)], mode: DnsMode) -> Self {
        sock.set_read_timeout(Some(Duration::from_millis(20))).expect("timeout");
        let addr = sock.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let knobs = Arc::new(Knobs::default());
        let table: Vec<(String, Ipv4Addr)> = table.iter().map(|(n, a)| ((*n).to_string(), *a)).collect();
        let (s2, k2) = (stop.clone(), knobs.clone());
        let handle = std::thread::spawn(move || {
            let mut buf = [0_u8; 1500];
            while !s2.load(Ordering::Relaxed) {
                let Ok((n, peer)) = sock.recv_from(&mut buf) else { continue };
                k2.seen.fetch_add(1, Ordering::Relaxed);
                if mode == DnsMode::Silent || k2.blackhole.load(Ordering::Relaxed) || n < 12 {
                    continue;
                }
                let q = &buf[..n];
                let Ok((qname, pos)) = crate::dns::read_name_pub(q, 12) else { continue };
                let qtype = u16::from_be_bytes([q[pos], q[pos + 1]]);
                let mut resp = q[..pos + 4].to_vec();
                resp[2] = 0x81;
                resp[3] = 0x80;
                resp[6..12].fill(0);
                let known = table.iter().find(|(nm, _)| nm.eq_ignore_ascii_case(&qname));
                if k2.servfail.load(Ordering::Relaxed) {
                    resp[3] |= 2;
                } else if known.is_none() {
                    resp[3] |= 3;
                } else if let (Some((_, ip)), 1) = (known, qtype) {
                    resp[6..8].copy_from_slice(&1_u16.to_be_bytes());
                    resp.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                    resp.extend_from_slice(&ip.octets());
                }
                let delay = k2.delay_ms.load(Ordering::Relaxed);
                if delay > 0 {
                    std::thread::sleep(Duration::from_millis(delay));
                }
                if mode == DnsMode::Noisy {
                    let mut bad = resp.clone();
                    bad[0] ^= 0xFF;
                    let _ = sock.send_to(&bad, peer);
                }
                let _ = sock.send_to(&resp, peer);
            }
        });
        Self { addr, stop, knobs, handle: Some(handle) }
    }

    /// Server address.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for FakeDns {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// UDP proxy with loss, delay and blackhole, used to simulate a bad path to a resolver.
pub(crate) struct LossyUdpProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Live behaviour switches (`blackhole`, `delay_ms`, `drop_every`).
    pub knobs: Arc<Knobs>,
    handle: Option<JoinHandle<()>>,
}

impl LossyUdpProxy {
    /// Forwards to `upstream`.
    pub(crate) fn start(upstream: SocketAddr) -> Self {
        let front = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind proxy");
        front.set_read_timeout(Some(Duration::from_millis(20))).expect("timeout");
        let addr = front.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let knobs = Arc::new(Knobs::default());
        let (s2, k2) = (stop.clone(), knobs.clone());
        let handle = std::thread::spawn(move || {
            let mut buf = [0_u8; 1500];
            while !s2.load(Ordering::Relaxed) {
                let Ok((n, peer)) = front.recv_from(&mut buf) else { continue };
                let seen = k2.seen.fetch_add(1, Ordering::Relaxed) + 1;
                let every = k2.drop_every.load(Ordering::Relaxed);
                if k2.blackhole.load(Ordering::Relaxed) || (every > 0 && seen % every == 0) {
                    continue;
                }
                let Ok(back) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else { continue };
                let _ = back.set_read_timeout(Some(Duration::from_millis(500)));
                if back.send_to(&buf[..n], upstream).is_err() {
                    continue;
                }
                let mut rb = [0_u8; 1500];
                if let Ok((m, _)) = back.recv_from(&mut rb) {
                    let d = k2.delay_ms.load(Ordering::Relaxed)
                        + if seen % 2 == 0 { k2.jitter_ms.load(Ordering::Relaxed) } else { 0 };
                    if d > 0 {
                        std::thread::sleep(Duration::from_millis(d));
                    }
                    let _ = front.send_to(&rb[..m], peer);
                }
            }
        });
        Self { addr, stop, knobs, handle: Some(handle) }
    }

    /// Proxy address.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for LossyUdpProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Behaviour switches of [`LossyTcpProxy`].
#[derive(Debug, Default)]
pub(crate) struct TcpProxyKnobs {
    /// Accept connections but never forward a byte in either direction (a stalled path).
    pub blackhole: AtomicBool,
    /// Delay each forwarded chunk (both directions) by this many milliseconds.
    pub delay_ms: AtomicU64,
    /// Close the connection after this many upstream-to-client bytes (0 = never): a truncated response.
    pub cut_after_bytes: AtomicU64,
    /// Immediately close every Nth accepted connection (0 = never): connection resets.
    pub reset_every: AtomicU64,
    /// Connections accepted.
    pub accepted: AtomicU64,
}

/// TCP proxy that forwards to an upstream with controllable delay, truncation, resets and a blackhole.
pub(crate) struct LossyTcpProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Live behaviour switches.
    pub knobs: Arc<TcpProxyKnobs>,
    handle: Option<JoinHandle<()>>,
}

impl LossyTcpProxy {
    /// Forwards to `upstream`.
    pub(crate) fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind tcp proxy");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let knobs = Arc::new(TcpProxyKnobs::default());
        let (s2, k2) = (stop.clone(), knobs.clone());
        let handle = std::thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !s2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let n = k2.accepted.fetch_add(1, Ordering::Relaxed) + 1;
                        let every = k2.reset_every.load(Ordering::Relaxed);
                        if every > 0 && n % every == 0 {
                            drop(client);
                            continue;
                        }
                        let _ = client.set_nonblocking(false);
                        let (k, s) = (k2.clone(), s2.clone());
                        workers.push(std::thread::spawn(move || proxy_connection(client, upstream, &k, &s)));
                        workers.retain(|w| !w.is_finished());
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self { addr, stop, knobs, handle: Some(handle) }
    }

    /// Proxy address.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for LossyTcpProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn proxy_connection(client: TcpStream, upstream: SocketAddr, k: &Arc<TcpProxyKnobs>, stop: &Arc<AtomicBool>) {
    let slice = Some(Duration::from_millis(50));
    let _ = client.set_read_timeout(slice);
    if k.blackhole.load(Ordering::Relaxed) {
        // Hold the connection open and swallow whatever arrives until the client leaves or the test ends.
        let mut c = &client;
        let mut sink = [0_u8; 1024];
        while !stop.load(Ordering::Relaxed) {
            match c.read(&mut sink) {
                Ok(0) => return,
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
        }
        return;
    }
    let Ok(up) = TcpStream::connect(upstream) else { return };
    let _ = up.set_read_timeout(slice);
    let (Ok(client_w), Ok(up_w)) = (client.try_clone(), up.try_clone()) else { return };
    let (k1, s1) = (k.clone(), stop.clone());
    let to_up = std::thread::spawn(move || pump(&client, &up_w, &k1, &s1, false));
    pump(&up, &client_w, k, stop, true);
    let _ = to_up.join();
}

/// Copies `from` to `to` until EOF, error or stop. `downstream` marks the upstream-to-client direction, which is
/// the one `cut_after_bytes` truncates.
fn pump(from: &TcpStream, to: &TcpStream, k: &TcpProxyKnobs, stop: &AtomicBool, downstream: bool) {
    let (mut r, mut w) = (from, to);
    let mut buf = [0_u8; 8192];
    let mut forwarded = 0_u64;
    while !stop.load(Ordering::Relaxed) {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => break,
        };
        let d = k.delay_ms.load(Ordering::Relaxed);
        if d > 0 {
            std::thread::sleep(Duration::from_millis(d));
        }
        let cut = k.cut_after_bytes.load(Ordering::Relaxed);
        let mut n_send = n;
        let mut cutting = false;
        if downstream && cut > 0 {
            let left = cut.saturating_sub(forwarded);
            if left <= n as u64 {
                n_send = usize::try_from(left).unwrap_or(n);
                cutting = true;
            }
        }
        if w.write_all(&buf[..n_send]).is_err() {
            break;
        }
        forwarded += n_send as u64;
        if cutting {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Both);
    let _ = from.shutdown(std::net::Shutdown::Both);
}

/// A TCP listener whose accept queue can be filled on demand. While `stalled` is set it stops accepting and
/// saturates the (one-entry) backlog, so the kernel silently drops further SYNs: clients see a connect that never
/// completes, exactly like a path that swallows packets, but entirely on loopback.
pub(crate) struct StallableListener {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// While `true` the listener is unresponsive.
    pub stalled: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StallableListener {
    pub(crate) fn start() -> Self {
        use socket2::{Domain, Socket, Type};
        let sock = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
        sock.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).expect("bind");
        sock.listen(128).expect("listen");
        sock.set_nonblocking(true).expect("nonblocking");
        let addr = sock.local_addr().expect("addr").as_socket().expect("inet");
        let (stop, stalled) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (s2, st2) = (stop.clone(), stalled.clone());
        let handle = std::thread::spawn(move || {
            let mut fillers: Vec<TcpStream> = Vec::new();
            let mut was_stalled = false;
            while !s2.load(Ordering::Relaxed) {
                if st2.load(Ordering::Relaxed) {
                    if !was_stalled {
                        was_stalled = true;
                        // A one-entry accept queue: fillers occupy it and later SYNs are dropped.
                        let _ = sock.listen(0);
                        // Fill the accept queue; later attempts are dropped by the kernel and time out here.
                        for _ in 0..3 {
                            if let Ok(f) = TcpStream::connect_timeout(&addr, Duration::from_millis(40)) {
                                fillers.push(f);
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                if was_stalled {
                    was_stalled = false;
                    fillers.clear();
                    let _ = sock.listen(128);
                }
                while sock.accept().is_ok() {}
                std::thread::sleep(Duration::from_micros(300));
            }
        });
        Self { addr, stop, stalled, handle: Some(handle) }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for StallableListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Anything a handler can read and write.
pub(crate) trait Duplex: Read + Write {}
impl<T: Read + Write> Duplex for T {}

/// Shared connection handler.
type Handler = Arc<dyn Fn(&mut dyn Duplex) + Send + Sync>;

/// A TCP accept loop; each connection runs `handler` on its own thread (optionally behind TLS).
pub(crate) struct TcpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Connections accepted so far.
    pub accepted: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl TcpServer {
    /// Plain TCP.
    pub(crate) fn start(handler: impl Fn(&mut dyn Duplex) + Send + Sync + 'static) -> Self {
        Self::spawn(None, Arc::new(handler))
    }

    /// TLS with `pki`'s certificate.
    pub(crate) fn start_tls(pki: &TestPki, handler: impl Fn(&mut dyn Duplex) + Send + Sync + 'static) -> Self {
        Self::spawn(Some(pki.server_config()), Arc::new(handler))
    }

    fn spawn(tls: Option<Arc<rustls::ServerConfig>>, handler: Handler) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind tcp");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let accepted = Arc::new(AtomicU64::new(0));
        let (s2, a2) = (stop.clone(), accepted.clone());
        let handle = std::thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !s2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        a2.fetch_add(1, Ordering::Relaxed);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let (h, t) = (handler.clone(), tls.clone());
                        workers.push(std::thread::spawn(move || serve_one(stream, t, &*h)));
                        workers.retain(|w| !w.is_finished());
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self { addr, stop, accepted, handle: Some(handle) }
    }

    /// Server address.
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

fn serve_one(
    stream: TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: &(dyn Fn(&mut dyn Duplex) + Send + Sync),
) {
    match tls {
        None => {
            let mut s = stream;
            handler(&mut s);
        }
        Some(cfg) => {
            let Ok(conn) = rustls::ServerConnection::new(cfg) else { return };
            let mut s = rustls::StreamOwned::new(conn, stream);
            // Complete the handshake first so a failing client does not run the handler.
            while s.conn.is_handshaking() {
                if s.conn.complete_io(&mut s.sock).is_err() {
                    return;
                }
            }
            handler(&mut s);
            s.conn.send_close_notify();
            let _ = s.conn.complete_io(&mut s.sock);
        }
    }
}

impl Drop for TcpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Echo behaviour for a [`TcpServer`].
pub(crate) fn echo_handler(s: &mut dyn Duplex) {
    let mut buf = [0_u8; 1024];
    while let Ok(n) = s.read(&mut buf) {
        if n == 0 || s.write_all(&buf[..n]).is_err() {
            break;
        }
    }
}

/// HTTP server behaviour knobs.
#[derive(Debug, Default)]
pub(crate) struct HttpKnobs {
    /// Sleep before sending the first response byte.
    pub first_byte_delay_ms: AtomicU64,
    /// Bytes per second cap for response bodies (0 = unthrottled).
    pub rate_bps: AtomicU64,
    /// Bytes received on upload routes.
    pub uploaded: AtomicU64,
}

/// A tiny HTTP/1.1 behaviour: `GET|HEAD /bytes/N` returns N bytes; `POST|PUT /upload` swallows the body;
/// anything else is 404. Always `Connection: close`.
pub(crate) fn http_handler(knobs: Arc<HttpKnobs>) -> impl Fn(&mut dyn Duplex) + Send + Sync + 'static {
    move |s: &mut dyn Duplex| {
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
            match s.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let mut lines = text.lines();
        let mut first = lines.next().unwrap_or("").split_whitespace();
        let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
        let content_length: usize = lines
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse().ok())
            .unwrap_or(0);
        let delay = knobs.first_byte_delay_ms.load(Ordering::Relaxed);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        match (method, path.strip_prefix("/bytes/").and_then(|n| n.parse::<usize>().ok())) {
            ("GET" | "HEAD", Some(n)) => {
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n"
                );
                if method == "GET" {
                    let rate = knobs.rate_bps.load(Ordering::Relaxed);
                    let chunk = vec![0xA5_u8; 8192];
                    let mut left = n;
                    while left > 0 {
                        let k = left.min(chunk.len());
                        if s.write_all(&chunk[..k]).is_err() {
                            return;
                        }
                        left -= k;
                        if rate > 0 {
                            std::thread::sleep(Duration::from_secs_f64(k as f64 / rate as f64));
                        }
                    }
                }
            }
            ("POST" | "PUT", _) if path == "/upload" => {
                let mut left = content_length;
                let mut buf = vec![0_u8; 16 * 1024];
                while left > 0 {
                    let want = left.min(buf.len());
                    match s.read(&mut buf[..want]) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            left -= n;
                            knobs.uploaded.fetch_add(n as u64, Ordering::Relaxed);
                            let rate = knobs.rate_bps.load(Ordering::Relaxed);
                            if rate > 0 {
                                std::thread::sleep(Duration::from_secs_f64(n as f64 / rate as f64));
                            }
                        }
                    }
                }
                let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            }
            _ => {
                let _ = write!(s, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
        let _ = s.flush();
    }
}

/// A throwaway CA-less certificate (self-signed, SAN `tls.test`) for TLS tests.
pub(crate) struct TestPki {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
}

impl TestPki {
    /// Generates a fresh certificate valid for `names`.
    pub(crate) fn new(names: &[&str]) -> Self {
        let ck = rcgen::generate_simple_self_signed(names.iter().map(|s| (*s).to_string()).collect::<Vec<_>>())
            .expect("rcgen");
        Self { cert_der: ck.cert.der().to_vec(), key_der: ck.signing_key.serialize_der() }
    }

    /// The certificate as PEM (what `GuidedConfig::tls_extra_roots_pem` takes).
    pub(crate) fn cert_pem(&self) -> String {
        pem_encode("CERTIFICATE", &self.cert_der)
    }

    /// A server configuration using this certificate.
    pub(crate) fn server_config(&self) -> Arc<rustls::ServerConfig> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let provider = crate::tls::provider();
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(self.cert_der.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone())),
            )
            .expect("cert");
        Arc::new(cfg)
    }
}

/// Minimal PEM encoder (base64 with 64-column lines).
pub(crate) fn pem_encode(label: &str, der: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::new();
    for c in der.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                b64.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                b64.push('=');
            }
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("ascii"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// Builds a query packet for tests that need raw bytes.
#[allow(dead_code)]
pub(crate) fn raw_query(name: &str) -> Vec<u8> {
    build_query(1, name, RecordType::A).expect("query")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_roundtrips_through_rustls_pem_parser() {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let pki = TestPki::new(&["tls.test"]);
        let pem = pki.cert_pem();
        let parsed: Vec<_> = CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<_, _>>().expect("pem");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].as_ref(), pki.cert_der.as_slice());
    }

    #[test]
    fn echo_server_echoes() {
        let srv = TcpServer::start(echo_handler);
        let mut c = TcpStream::connect(srv.addr()).unwrap();
        c.write_all(b"ping").unwrap();
        let mut b = [0_u8; 4];
        c.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"ping");
    }
}
