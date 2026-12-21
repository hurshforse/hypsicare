//! The Streamable HTTP transport. **Off by default**: it only runs under `hypsicare-mcp serve-http`.
//!
//! A deliberately small, synchronous server: `std::net::TcpListener`, one bounded thread per connection,
//! `httparse` for the request head. Every limit is explicit and enforced *before* the cost is paid.
//!
//! # Protocol (MCP Streamable HTTP, JSON responses only)
//!
//! * `POST /mcp` carries one JSON-RPC message. A request is answered `200 application/json`; a
//!   notification or response is answered `202`. `initialize` creates a session: the reply carries an
//!   `Mcp-Session-Id` (128 random bits) which every later request must send (`400` if missing, `404` if
//!   unknown or expired). `MCP-Protocol-Version`, when sent, must be a supported version (`400`).
//! * `DELETE /mcp` ends a session. `GET /mcp` is `405` (no server-initiated stream is offered).
//! * Responses are never streamed; there is no SSE. The specification lets a server answer `GET` with `405`
//!   when it offers no server-initiated stream, and this server never initiates a message (its tool list is
//!   fixed and it sends no notifications). Request bodies may use `Content-Length` or a single `chunked`
//!   transfer encoding (bounded by the body limit); a request that carries both is refused (`400`).
//!   `MCP-Protocol-Version`, when sent, must equal the version negotiated for the session (`400`).
//!
//! # Defences, in the order they are applied
//!
//! 1. connection cap (`503`), read/write timeouts and an overall deadline for the request (slow-loris);
//! 2. head size cap (`431`) and strict single `Host`, `Content-Length`;
//! 3. **`Host` check** against the addresses the server is reachable under (DNS-rebinding defence), then
//!    **`Origin` check**: a request that carries an `Origin` is refused unless that origin was allow-listed
//!    (browsers always send one; MCP clients do not) (`403`). These refusals cost almost nothing and are
//!    not charged to any budget;
//! 4. **bearer token**, compared in constant time and re-read from disk on every request so that
//!    `token rotate` takes effect immediately (`401`, `429` after repeated failures: a separate failure
//!    bucket, so failed attempts cannot use up the budget of authenticated clients). The token is never
//!    logged;
//! 5. **request rate limit** (`429`), charged only to authenticated requests;
//! 6. method/path (`405`/`404`), `Content-Type` (`415`), body size cap checked from `Content-Length`
//!    before any body byte is read (`413`).
//!
//! No CORS headers are ever sent. The listener is bound to `127.0.0.1` unless the user passes an explicit
//! `--bind`, which prints a loud warning (see [`crate::cli`]). TLS is not provided: put a tunnel or reverse
//! proxy in front for remote use.

use crate::jsonrpc::{self, Incoming};
use crate::server::{Connection, McpServer, SUPPORTED_PROTOCOLS, Transport};
use crate::token::TokenStore;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The only path served.
pub const MCP_PATH: &str = "/mcp";
/// Default listening port.
pub const DEFAULT_PORT: u16 = 7421;
/// Largest request head accepted.
const MAX_HEAD: usize = 16 * 1024;

/// HTTP transport settings.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Address to bind. Default `127.0.0.1:7421`.
    pub bind: SocketAddr,
    /// Extra `Host` header values to accept (a tunnel's public name, for example `mcp.example.org`).
    pub allowed_hosts: Vec<String>,
    /// `Origin` values to accept. Empty (default): any request that carries an `Origin` is refused.
    pub allowed_origins: Vec<String>,
    /// Largest request body in bytes.
    pub max_body: usize,
    /// Most simultaneous connections.
    pub max_connections: usize,
    /// Most live MCP sessions.
    pub max_sessions: usize,
    /// A session that was not used for this long is dropped.
    pub session_idle: Duration,
    /// Most requests per second, all clients together.
    pub rate_per_sec: u32,
    /// Failed authentications per minute after which failures get `429` instead of `401`.
    pub auth_failures_per_min: u32,
    /// Timeout of each socket read and write, and of reading one whole request.
    pub io_timeout: Duration,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_PORT),
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            max_body: 1024 * 1024,
            max_connections: 16,
            max_sessions: 64,
            session_idle: Duration::from_secs(3600),
            rate_per_sec: 50,
            auth_failures_per_min: 20,
            io_timeout: Duration::from_secs(10),
        }
    }
}

struct Session {
    conn: Connection,
    last_used: Instant,
}

#[derive(Default)]
struct Rates {
    second_start: Option<Instant>,
    in_second: u32,
    minute_start: Option<Instant>,
    failures: u32,
}

struct Shared {
    server: McpServer,
    tokens: TokenStore,
    cfg: HttpConfig,
    hosts: Vec<String>,
    origins: Vec<String>,
    sessions: Mutex<HashMap<String, Session>>,
    rates: Mutex<Rates>,
    refusals: Mutex<Refusals>,
    active: AtomicUsize,
    stop: AtomicBool,
}

/// Requests refused before they reached a tool, waiting for their aggregate audit line.
#[derive(Default)]
struct Refusals {
    counts: std::collections::BTreeMap<u16, u64>,
    last_flush_ms: Option<i64>,
}

/// A running HTTP server.
pub struct HttpHandle {
    addr: SocketAddr,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl HttpHandle {
    /// The address actually bound (useful with port 0).
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting connections and waits for the accept loop to end.
    pub fn shutdown(mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.shared.flush_refusals();
    }

    /// Blocks until the server is shut down (never, in the binary).
    pub fn wait(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for HttpHandle {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.flush_refusals();
    }
}

/// `true` if the address is a loopback address.
#[must_use]
pub fn is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Binds and starts serving on a background thread.
///
/// # Errors
/// The bind error.
pub fn start(server: McpServer, tokens: TokenStore, cfg: HttpConfig) -> std::io::Result<HttpHandle> {
    let listener = TcpListener::bind(cfg.bind)?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let port = addr.port();
    let mut hosts: Vec<String> = Vec::new();
    if addr.ip().is_loopback() {
        for h in ["127.0.0.1", "localhost", "[::1]"] {
            hosts.push(format!("{h}:{port}"));
        }
    } else if addr.ip().is_unspecified() {
        // Reachable under any local address: the operator names the accepted Host values explicitly.
    } else {
        hosts.push(match addr.ip() {
            IpAddr::V4(a) => format!("{a}:{port}"),
            IpAddr::V6(a) => format!("[{a}]:{port}"),
        });
    }
    hosts.extend(cfg.allowed_hosts.iter().map(|h| h.to_ascii_lowercase()));
    let origins = cfg.allowed_origins.iter().map(|o| o.to_ascii_lowercase()).collect();
    let shared = Arc::new(Shared {
        server,
        tokens,
        cfg,
        hosts,
        origins,
        sessions: Mutex::new(HashMap::new()),
        rates: Mutex::new(Rates::default()),
        refusals: Mutex::new(Refusals::default()),
        active: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
    });
    let s2 = shared.clone();
    let thread =
        std::thread::Builder::new().name("mcp-http-accept".into()).spawn(move || accept_loop(&listener, &s2))?;
    Ok(HttpHandle { addr, shared, thread: Some(thread) })
}

fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    while !shared.stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(shared.cfg.io_timeout));
                let _ = stream.set_write_timeout(Some(shared.cfg.io_timeout));
                if shared.active.fetch_add(1, Ordering::SeqCst) >= shared.cfg.max_connections {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                    let mut s = stream;
                    let _ = write_response(&mut s, 503, &[("Retry-After", "1")], None);
                    continue;
                }
                let sh = shared.clone();
                let spawned = std::thread::Builder::new().name("mcp-http-conn".into()).spawn(move || {
                    let _guard = ActiveGuard(sh.clone());
                    handle_connection(stream, &sh);
                });
                if spawned.is_err() {
                    shared.active.fetch_sub(1, Ordering::SeqCst);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

struct ActiveGuard(Arc<Shared>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> std::io::Result<()> {
    let body_bytes = body.unwrap_or("").as_bytes();
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        body_bytes.len()
    ));
    stream.write_all(head.as_bytes())?;
    stream.write_all(body_bytes)?;
    stream.flush()
}

fn fail(stream: &mut TcpStream, status: u16, message: &str) {
    let body = serde_json::json!({"error": message}).to_string();
    let extra: &[(&str, &str)] = match status {
        401 => &[("WWW-Authenticate", "Bearer realm=\"hypsicare-mcp\"")],
        405 => &[("Allow", "POST, DELETE")],
        429 => &[("Retry-After", "1")],
        _ => &[],
    };
    let _ = write_response(stream, status, extra, Some(&body));
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    /// Bytes of the body that arrived together with the head.
    leftover: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn count(&self, name: &str) -> usize {
        self.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).count()
    }
}

enum HeadError {
    TooLarge,
    Malformed,
    Gone,
}

fn read_head(stream: &mut TcpStream, deadline: Instant) -> Result<Request, HeadError> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 2048];
    loop {
        if Instant::now() > deadline {
            return Err(HeadError::Gone);
        }
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(n)) => {
                let method = req.method.unwrap_or("").to_string();
                let path = req.path.unwrap_or("").to_string();
                let headers = req
                    .headers
                    .iter()
                    .map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).trim().to_string()))
                    .collect();
                return Ok(Request { method, path, headers, leftover: buf[n..].to_vec() });
            }
            Ok(httparse::Status::Partial) => {}
            Err(httparse::Error::TooManyHeaders) => return Err(HeadError::TooLarge),
            Err(_) => return Err(HeadError::Malformed),
        }
        if buf.len() >= MAX_HEAD {
            return Err(HeadError::TooLarge);
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return Err(HeadError::Gone),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn session_id() -> Option<String> {
    let mut raw = [0_u8; 16];
    getrandom::fill(&mut raw).ok()?;
    Some(crate::grants::hex_encode(&raw))
}

impl Shared {
    /// Counts one refused request and writes the aggregate audit line when one is due (the first refusal, then
    /// at most every [`HTTP_REFUSAL_FLUSH_MS`](crate::audit::HTTP_REFUSAL_FLUSH_MS); the rest at shutdown).
    fn refused(&self, status: u16) {
        let now = self.server.now_ms();
        let mut r = self.refusals.lock();
        *r.counts.entry(status).or_insert(0) += 1;
        if r.last_flush_ms.is_none_or(|t| now.saturating_sub(t) >= crate::audit::HTTP_REFUSAL_FLUSH_MS) {
            r.last_flush_ms = Some(now);
            let counts = std::mem::take(&mut r.counts);
            drop(r);
            self.server.audit_http_refusals(now, &counts);
        }
    }

    fn flush_refusals(&self) {
        let counts = std::mem::take(&mut self.refusals.lock().counts);
        self.server.audit_http_refusals(self.server.now_ms(), &counts);
    }

    fn host_ok(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        self.hosts.contains(&h)
    }

    fn origin_ok(&self, origin: &str) -> bool {
        let o = origin.to_ascii_lowercase();
        self.origins.contains(&o)
    }

    /// `true` if the request may proceed.
    fn rate_ok(&self) -> bool {
        let mut r = self.rates.lock();
        let now = Instant::now();
        if r.second_start.is_none_or(|s| now.duration_since(s) >= Duration::from_secs(1)) {
            r.second_start = Some(now);
            r.in_second = 0;
        }
        r.in_second += 1;
        r.in_second <= self.cfg.rate_per_sec
    }

    /// Records one failed authentication; `true` if failures are now over the limit.
    fn note_auth_failure(&self) -> bool {
        let mut r = self.rates.lock();
        let now = Instant::now();
        if r.minute_start.is_none_or(|s| now.duration_since(s) >= Duration::from_secs(60)) {
            r.minute_start = Some(now);
            r.failures = 0;
        }
        r.failures = r.failures.saturating_add(1);
        r.failures > self.cfg.auth_failures_per_min
    }

    fn get_session(&self, id: &str) -> Option<Connection> {
        let mut map = self.sessions.lock();
        let idle = self.cfg.session_idle;
        map.retain(|_, s| s.last_used.elapsed() < idle);
        let s = map.get_mut(id)?;
        s.last_used = Instant::now();
        Some(s.conn.clone())
    }

    fn add_session(&self, conn: Connection) -> Option<String> {
        let id = session_id()?;
        let mut map = self.sessions.lock();
        let idle = self.cfg.session_idle;
        map.retain(|_, s| s.last_used.elapsed() < idle);
        while map.len() >= self.cfg.max_sessions.max(1) {
            let oldest = map.iter().min_by_key(|(_, s)| s.last_used).map(|(k, _)| k.clone())?;
            if let Some(s) = map.remove(&oldest) {
                s.conn.cancel_all();
            }
        }
        map.insert(id.clone(), Session { conn, last_used: Instant::now() });
        Some(id)
    }

    fn end_session(&self, id: &str) -> bool {
        match self.sessions.lock().remove(id) {
            Some(s) => {
                s.conn.cancel_all();
                true
            }
            None => false,
        }
    }
}

fn bearer(req: &Request) -> Option<&str> {
    let v = req.header("authorization")?;
    let (scheme, rest) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
}

fn handle_connection(mut stream: TcpStream, sh: &Arc<Shared>) {
    let deadline = Instant::now() + sh.cfg.io_timeout.saturating_mul(2);
    let req = match read_head(&mut stream, deadline) {
        Ok(r) => r,
        Err(HeadError::TooLarge) => return fail(&mut stream, 431, "request head too large"),
        Err(HeadError::Malformed) => return fail(&mut stream, 400, "malformed request"),
        Err(HeadError::Gone) => return,
    };
    // DNS-rebinding defences first: they need no secret and cost nothing. They are deliberately *not*
    // charged to the request budget: a web page the user visits can send refused cross-origin requests
    // at any rate, and must not be able to use up the budget of the legitimate client.
    if req.count("host") != 1 || !req.header("host").is_some_and(|h| sh.host_ok(h)) {
        sh.refused(403);
        return fail(&mut stream, 403, "host not allowed");
    }
    if let Some(origin) = req.header("origin")
        && !sh.origin_ok(origin)
    {
        sh.refused(403);
        return fail(&mut stream, 403, "origin not allowed");
    }
    // Authentication. Failures have their own bucket (see `note_auth_failure`).
    let authed = bearer(&req).is_some_and(|t| sh.tokens.verify(t));
    if !authed {
        if sh.note_auth_failure() {
            sh.refused(429);
            return fail(&mut stream, 429, "too many failed attempts");
        }
        sh.refused(401);
        return fail(&mut stream, 401, "missing or invalid bearer token");
    }
    // Only authenticated requests use the shared request budget.
    if !sh.rate_ok() {
        sh.refused(429);
        return fail(&mut stream, 429, "rate limit exceeded");
    }
    let path = req.path.split('?').next().unwrap_or("");
    if path != MCP_PATH {
        return fail(&mut stream, 404, "not found");
    }
    match req.method.as_str() {
        "POST" => handle_post(&mut stream, sh, &req, deadline),
        "DELETE" => {
            let Some(id) = req.header("mcp-session-id") else {
                return fail(&mut stream, 400, "missing Mcp-Session-Id");
            };
            if sh.end_session(id) {
                let _ = write_response(&mut stream, 200, &[], None);
            } else {
                fail(&mut stream, 404, "unknown session");
            }
        }
        _ => fail(&mut stream, 405, "method not allowed"),
    }
}

fn read_body(stream: &mut TcpStream, req: &Request, len: usize, deadline: Instant) -> Option<Vec<u8>> {
    let mut body = req.leftover.clone();
    if body.len() > len {
        body.truncate(len);
    }
    let mut chunk = [0_u8; 8192];
    while body.len() < len {
        if Instant::now() > deadline {
            return None;
        }
        let want = (len - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) | Err(_) => return None,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    Some(body)
}

/// Why a chunked body was not accepted.
#[derive(Debug, PartialEq, Eq)]
enum ChunkError {
    TooLarge,
    Malformed,
    Gone,
}

/// A byte source for the chunked decoder: what already arrived with the head, then the socket.
struct ChunkSource<'a, R: Read> {
    buf: Vec<u8>,
    pos: usize,
    stream: &'a mut R,
    deadline: Instant,
}

impl<R: Read> ChunkSource<'_, R> {
    fn fill(&mut self) -> Result<(), ChunkError> {
        if Instant::now() > self.deadline {
            return Err(ChunkError::Gone);
        }
        if self.pos > 0 && self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        let mut tmp = [0_u8; 4096];
        match self.stream.read(&mut tmp) {
            Ok(0) | Err(_) => Err(ChunkError::Gone),
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                Ok(())
            }
        }
    }

    /// One line ended by CRLF (the CRLF is consumed, not returned), at most `max` bytes long.
    fn line(&mut self, max: usize) -> Result<Vec<u8>, ChunkError> {
        loop {
            if let Some(i) = self.buf[self.pos..].windows(2).position(|w| w == b"\r\n") {
                let line = self.buf[self.pos..self.pos + i].to_vec();
                self.pos += i + 2;
                return Ok(line);
            }
            if self.buf.len() - self.pos > max {
                return Err(ChunkError::Malformed);
            }
            self.fill()?;
        }
    }

    fn take(&mut self, n: usize, out: &mut Vec<u8>) -> Result<(), ChunkError> {
        let mut left = n;
        while left > 0 {
            if self.pos == self.buf.len() {
                self.fill()?;
            }
            let k = left.min(self.buf.len() - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + k]);
            self.pos += k;
            left -= k;
        }
        Ok(())
    }
}

/// Decodes a `Transfer-Encoding: chunked` body of at most `max` bytes. `already` holds what followed the
/// request head. Chunk extensions are ignored; trailers are read (at most 16 lines) and discarded.
fn decode_chunked<R: Read>(
    stream: &mut R,
    already: &[u8],
    max: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ChunkError> {
    let mut src = ChunkSource { buf: already.to_vec(), pos: 0, stream, deadline };
    let mut body: Vec<u8> = Vec::new();
    loop {
        let line = src.line(64)?;
        let size_text = line.split(|b| *b == b';').next().unwrap_or(&[]);
        let size_text = std::str::from_utf8(size_text).map_err(|_| ChunkError::Malformed)?.trim();
        if size_text.is_empty() || size_text.len() > 8 || !size_text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ChunkError::Malformed);
        }
        let size = usize::from_str_radix(size_text, 16).map_err(|_| ChunkError::Malformed)?;
        if size == 0 {
            for _ in 0..16 {
                if src.line(1024)?.is_empty() {
                    return Ok(body);
                }
            }
            return Err(ChunkError::Malformed);
        }
        if body.len().saturating_add(size) > max {
            return Err(ChunkError::TooLarge);
        }
        src.take(size, &mut body)?;
        if !src.line(2)?.is_empty() {
            return Err(ChunkError::Malformed);
        }
    }
}

fn handle_post(stream: &mut TcpStream, sh: &Arc<Shared>, req: &Request, deadline: Instant) {
    if !req.header("content-type").is_some_and(|c| c.trim_start().to_ascii_lowercase().starts_with("application/json"))
    {
        return fail(stream, 415, "Content-Type must be application/json");
    }
    let chunked = match req.header("transfer-encoding") {
        None => false,
        Some(te) if req.count("transfer-encoding") == 1 && te.eq_ignore_ascii_case("chunked") => true,
        Some(_) => return fail(stream, 400, "unsupported Transfer-Encoding (only a single `chunked` is accepted)"),
    };
    if chunked && req.header("content-length").is_some() {
        // Both framings present is a request-smuggling shape: refuse it outright.
        return fail(stream, 400, "Content-Length and Transfer-Encoding must not be combined");
    }
    let content_length = if chunked {
        None
    } else {
        if req.count("content-length") != 1 {
            return fail(stream, 411, "exactly one Content-Length (or Transfer-Encoding: chunked) is required");
        }
        let Some(len) = req.header("content-length").and_then(|v| v.parse::<usize>().ok()) else {
            return fail(stream, 400, "invalid Content-Length");
        };
        if len > sh.cfg.max_body {
            sh.refused(413);
            return fail(stream, 413, "request body too large");
        }
        Some(len)
    };
    if let Some(v) = req.header("mcp-protocol-version")
        && !SUPPORTED_PROTOCOLS.contains(&v)
    {
        return fail(stream, 400, "unsupported MCP-Protocol-Version");
    }
    if req.header("expect").is_some_and(|e| e.eq_ignore_ascii_case("100-continue")) {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
    }
    let body = match content_length {
        Some(len) => {
            let Some(body) = read_body(stream, req, len, deadline) else { return };
            body
        }
        None => match decode_chunked(stream, &req.leftover, sh.cfg.max_body, deadline) {
            Ok(b) => b,
            Err(ChunkError::TooLarge) => {
                sh.refused(413);
                return fail(stream, 413, "request body too large");
            }
            Err(ChunkError::Malformed) => return fail(stream, 400, "malformed chunked body"),
            Err(ChunkError::Gone) => return,
        },
    };
    let session_header = req.header("mcp-session-id");
    let parsed = jsonrpc::parse(&body);
    let is_initialize = matches!(&parsed, Incoming::Request { method, .. } if method == "initialize");

    if is_initialize {
        if session_header.is_some() {
            return fail(stream, 400, "initialize must not carry Mcp-Session-Id");
        }
        let conn = sh.server.connection(Transport::Http);
        let resp = conn.handle(&body);
        let ok =
            resp.as_deref().is_some_and(|r| serde_json::from_str::<Value>(r).is_ok_and(|v| v.get("result").is_some()));
        let Some(resp) = resp else { return fail(stream, 400, "no response") };
        if !ok {
            return respond_json(stream, &resp, &[]);
        }
        let Some(id) = sh.add_session(conn) else { return fail(stream, 503, "cannot create a session") };
        return respond_json(stream, &resp, &[("Mcp-Session-Id", id.as_str())]);
    }

    let Some(id) = session_header else { return fail(stream, 400, "missing Mcp-Session-Id") };
    let Some(conn) = sh.get_session(id) else { return fail(stream, 404, "unknown or expired session") };
    if let Some(v) = req.header("mcp-protocol-version")
        && conn.protocol().is_some_and(|negotiated| negotiated != v)
    {
        return fail(stream, 400, "MCP-Protocol-Version does not match the version negotiated for this session");
    }
    match parsed {
        Incoming::Request { .. } | Incoming::Invalid(_) => match conn.handle(&body) {
            Some(resp) => respond_json(stream, &resp, &[]),
            None => {
                let _ = write_response(stream, 202, &[], None);
            }
        },
        Incoming::Notification { .. } | Incoming::Response | Incoming::Blank => {
            let _ = conn.handle(&body);
            let _ = write_response(stream, 202, &[], None);
        }
    }
}

fn respond_json(stream: &mut TcpStream, body: &str, extra: &[(&str, &str)]) {
    // A message that could not even be parsed has no request id to answer: HTTP 400 carries the error.
    let status = match serde_json::from_str::<Value>(body) {
        Ok(v) if v.get("id").is_some_and(Value::is_null) && v.get("error").is_some() => 400,
        _ => 200,
    };
    let _ = write_response(stream, status, extra, Some(body));
}
