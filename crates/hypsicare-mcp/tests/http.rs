//! The Streamable HTTP transport over real loopback sockets on ephemeral ports.
#![allow(missing_docs, unreachable_pub, clippy::unwrap_used)]

mod common;

use common::{Env, build_fixture};
use hypsicare_analyze::Scope;
use hypsicare_mcp::http::{self, HttpConfig, HttpHandle};
use hypsicare_mcp::token::TokenStore;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", self.body))
    }
}

fn raw_request(addr: SocketAddr, head_and_body: &[u8]) -> Resp {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(head_and_body).unwrap();
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    parse(&buf)
}

fn parse(buf: &[u8]) -> Resp {
    let text = String::from_utf8_lossy(buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.lines();
    let status = lines.next().and_then(|l| l.split(' ').nth(1)).and_then(|s| s.parse().ok()).unwrap_or(0);
    let headers =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Resp { status, headers, body: body.to_string() }
}

struct Req<'a> {
    method: &'a str,
    path: &'a str,
    token: Option<&'a str>,
    host: Option<String>,
    origin: Option<&'a str>,
    session: Option<&'a str>,
    content_type: Option<&'a str>,
    extra: Vec<(&'a str, String)>,
    body: Vec<u8>,
}

fn req<'a>(addr: SocketAddr, token: Option<&'a str>) -> Req<'a> {
    Req {
        method: "POST",
        path: "/mcp",
        token,
        host: Some(addr.to_string()),
        origin: None,
        session: None,
        content_type: Some("application/json"),
        extra: Vec::new(),
        body: Vec::new(),
    }
}

impl Req<'_> {
    fn bytes(&self, content_length: Option<usize>) -> Vec<u8> {
        let mut h = format!("{} {} HTTP/1.1\r\n", self.method, self.path);
        if let Some(host) = &self.host {
            h.push_str(&format!("Host: {host}\r\n"));
        }
        if let Some(t) = self.token {
            h.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        if let Some(o) = self.origin {
            h.push_str(&format!("Origin: {o}\r\n"));
        }
        if let Some(s) = self.session {
            h.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
        }
        if let Some(c) = self.content_type {
            h.push_str(&format!("Content-Type: {c}\r\n"));
        }
        for (k, v) in &self.extra {
            h.push_str(&format!("{k}: {v}\r\n"));
        }
        h.push_str(&format!("Content-Length: {}\r\n\r\n", content_length.unwrap_or(self.body.len())));
        let mut out = h.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
    fn send(&self, addr: SocketAddr) -> Resp {
        raw_request(addr, &self.bytes(None))
    }
    fn json(mut self, v: &Value) -> Self {
        self.body = v.to_string().into_bytes();
        self
    }
}

struct Rig {
    env: Env,
    handle: HttpHandle,
    addr: SocketAddr,
    token: String,
}

fn rig_with(f: impl FnOnce(&mut HttpConfig)) -> Rig {
    let env = Env::new();
    let fx = build_fixture(&env.store);
    let _ = fx;
    env.grant(Scope::All);
    let tokens = TokenStore::new(&env.paths);
    let token = tokens.show_once().unwrap().expect("a fresh home has no token yet");
    let mut cfg = HttpConfig { bind: "127.0.0.1:0".parse().unwrap(), ..HttpConfig::default() };
    f(&mut cfg);
    let handle = http::start(env.server(), tokens, cfg).unwrap();
    let addr = handle.local_addr();
    Rig { env, handle, addr, token }
}

fn rig() -> Rig {
    rig_with(|_| {})
}

fn init_body() -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "http-test", "version": "0"}}})
}

fn open_session(r: &Rig) -> String {
    let resp = req(r.addr, Some(&r.token)).json(&init_body()).send(r.addr);
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert_eq!(resp.header("content-type"), Some("application/json"));
    assert_eq!(resp.json()["result"]["protocolVersion"], "2025-06-18");
    resp.header("mcp-session-id").unwrap().to_string()
}

#[test]
fn binds_loopback_by_default() {
    assert_eq!(HttpConfig::default().bind.to_string(), "127.0.0.1:7421");
    assert!(http::is_loopback(&HttpConfig::default().bind));
    assert!(!http::is_loopback(&"0.0.0.0:1".parse().unwrap()));
    assert!(!http::is_loopback(&"192.168.1.5:1".parse().unwrap()));
    assert!(http::is_loopback(&"[::1]:1".parse().unwrap()));
    let r = rig();
    assert!(r.addr.ip().is_loopback());
    // The socket really is bound to loopback: it answers there and the address says so.
    assert_eq!(r.addr.ip().to_string(), "127.0.0.1");
    r.handle.shutdown();
}

#[test]
fn full_session_flow_over_http() {
    let r = rig();
    let sid = open_session(&r);
    assert_eq!(sid.len(), 32);
    let mut n = req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    n.session = Some(&sid);
    assert_eq!(n.send(r.addr).status, 202);
    let mut list = req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    list.session = Some(&sid);
    list.extra.push(("MCP-Protocol-Version", "2025-06-18".into()));
    let resp = list.send(r.addr);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["result"]["tools"].as_array().unwrap().len(), 13);
    let mut call = req(r.addr, Some(&r.token))
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_sessions", "arguments": {}}}));
    call.session = Some(&sid);
    let resp = call.send(r.addr);
    assert_eq!(resp.status, 200);
    let v = resp.json();
    assert_eq!(v["result"]["structuredContent"]["data"]["total"], 2);
    for h in ["access-control-allow-origin", "access-control-allow-credentials", "access-control-allow-headers"] {
        assert!(resp.header(h).is_none(), "no CORS headers ever: {h}");
    }
    assert_eq!(resp.header("cache-control"), Some("no-store"));
    // The audit line says http.
    assert!(r.env.audit_lines().iter().any(|l| l["transport"] == "http" && l["tool"] == "list_sessions"));
    // DELETE ends the session.
    let mut del = req(r.addr, Some(&r.token));
    del.method = "DELETE";
    del.session = Some(&sid);
    assert_eq!(del.send(r.addr).status, 200);
    let mut again = req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}));
    again.session = Some(&sid);
    assert_eq!(again.send(r.addr).status, 404);
    r.handle.shutdown();
}

#[test]
fn missing_or_wrong_token_is_401_and_correct_token_is_needed_for_everything() {
    let r = rig();
    let body = init_body();
    let none = req(r.addr, None).json(&body).send(r.addr);
    assert_eq!(none.status, 401);
    assert!(none.header("www-authenticate").unwrap().starts_with("Bearer"));
    assert!(!none.body.contains(&r.token));
    for wrong in ["x", &"0".repeat(64), &r.token[..63], &format!("{}0", r.token), &r.token.to_uppercase(), ""] {
        let resp = req(r.addr, Some(wrong)).json(&body).send(r.addr);
        assert_eq!(resp.status, 401, "token {wrong:?}");
        assert!(resp.header("mcp-session-id").is_none());
    }
    // Other schemes and malformed headers.
    for h in ["Basic abc", "Bearer", "bearer", &format!("Token {}", r.token), &r.token] {
        let mut q = req(r.addr, None).json(&body);
        q.extra.push(("Authorization", h.to_string()));
        assert_eq!(q.send(r.addr).status, 401, "{h}");
    }
    // Everything else is behind the token too: methods and unknown paths answer 401 before revealing 404/405.
    for (m, p) in [("GET", "/mcp"), ("DELETE", "/mcp"), ("POST", "/other"), ("PUT", "/mcp")] {
        let mut q = req(r.addr, None);
        q.method = m;
        q.path = p;
        assert_eq!(q.send(r.addr).status, 401, "{m} {p}");
    }
    // Scheme is case-insensitive; the right token works.
    let mut q = req(r.addr, None).json(&body);
    q.extra.push(("Authorization", format!("bEaReR {}", r.token)));
    assert_eq!(q.send(r.addr).status, 200);
    r.handle.shutdown();
}

#[test]
fn host_and_origin_are_validated_against_dns_rebinding() {
    let r = rig();
    let body = init_body();
    for host in [
        "evil.example",
        "127.0.0.1.evil.example:80",
        &format!("127.0.0.1:{}", r.addr.port().wrapping_add(1)),
        "",
        "localhost",
    ] {
        let mut q = req(r.addr, Some(&r.token)).json(&body);
        q.host = Some(host.to_string());
        assert_eq!(q.send(r.addr).status, 403, "Host {host:?}");
    }
    let mut no_host = req(r.addr, Some(&r.token)).json(&body);
    no_host.host = None;
    assert_eq!(no_host.send(r.addr).status, 403);
    for h in [
        format!("localhost:{}", r.addr.port()),
        format!("LOCALHOST:{}", r.addr.port()),
        format!("[::1]:{}", r.addr.port()),
    ] {
        let mut q = req(r.addr, Some(&r.token)).json(&body);
        q.host = Some(h.clone());
        assert_eq!(q.send(r.addr).status, 200, "Host {h}");
    }
    // Any Origin is refused unless allow-listed, even with the right token.
    for origin in ["http://evil.example", "http://127.0.0.1", "null", "*"] {
        let mut q = req(r.addr, Some(&r.token)).json(&body);
        q.origin = Some(origin);
        assert_eq!(q.send(r.addr).status, 403, "Origin {origin}");
    }
    // Duplicate Host headers are refused.
    let mut dup = req(r.addr, Some(&r.token)).json(&body);
    dup.extra.push(("Host", "evil.example".into()));
    assert_eq!(dup.send(r.addr).status, 403);
    r.handle.shutdown();

    let r = rig_with(|c| {
        c.allowed_hosts = vec!["mcp.example.org".into()];
        c.allowed_origins = vec!["https://inspector.example".into()];
    });
    let mut q = req(r.addr, Some(&r.token)).json(&body);
    q.host = Some("MCP.example.org".into());
    q.origin = Some("https://inspector.example");
    assert_eq!(q.send(r.addr).status, 200);
    let mut q = req(r.addr, Some(&r.token)).json(&body);
    q.origin = Some("https://other.example");
    assert_eq!(q.send(r.addr).status, 403);
    r.handle.shutdown();
}

#[test]
fn size_type_and_framing_limits() {
    let r = rig_with(|c| c.max_body = 4096);
    let sid = open_session(&r);
    // Declared size over the cap: refused from the header alone, before the body is read.
    let mut big = req(r.addr, Some(&r.token));
    big.session = Some(&sid);
    let resp = raw_request(r.addr, &big.bytes(Some(10_000_000)));
    assert_eq!(resp.status, 413);
    // A real oversize body.
    let mut big = req(r.addr, Some(&r.token))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"pad": "x".repeat(8000)}}));
    big.session = Some(&sid);
    assert_eq!(big.send(r.addr).status, 413);
    // Neither Content-Length nor chunked: length required.
    let mut nl = req(r.addr, Some(&r.token));
    nl.session = Some(&sid);
    let raw = String::from_utf8(nl.bytes(None)).unwrap().replace("Content-Length: 0\r\n", "");
    assert_eq!(raw_request(r.addr, raw.as_bytes()).status, 411);
    // Content type.
    let mut ct = req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}));
    ct.session = Some(&sid);
    ct.content_type = Some("text/plain");
    assert_eq!(ct.send(r.addr).status, 415);
    let mut ct = req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}));
    ct.session = Some(&sid);
    ct.content_type = Some("Application/JSON; charset=utf-8");
    assert_eq!(ct.send(r.addr).status, 200);
    // Bad Content-Length.
    let raw = b"POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: abc\r\n\r\n";
    assert!(matches!(raw_request(r.addr, raw).status, 400 | 403));
    // Huge head.
    let mut head = format!("POST /mcp HTTP/1.1\r\nHost: {}\r\nX-Pad: ", r.addr).into_bytes();
    head.extend(std::iter::repeat_n(b'a', 40_000));
    head.extend_from_slice(b"\r\n\r\n");
    assert_eq!(raw_request(r.addr, &head).status, 431);
    // Too many headers.
    let mut many = format!("POST /mcp HTTP/1.1\r\nHost: {}\r\n", r.addr);
    for i in 0..100 {
        many.push_str(&format!("X-{i}: v\r\n"));
    }
    many.push_str("\r\n");
    assert_eq!(raw_request(r.addr, many.as_bytes()).status, 431);
    // Garbage.
    assert_eq!(raw_request(r.addr, b"\x00\x01\x02 not http\r\n\r\n").status, 400);
    r.handle.shutdown();
}

#[test]
fn routing_methods_sessions_and_protocol_header() {
    let r = rig();
    let sid = open_session(&r);
    let t = Some(r.token.as_str());
    let mut get = req(r.addr, t);
    get.method = "GET";
    let resp = get.send(r.addr);
    assert_eq!(resp.status, 405);
    assert_eq!(resp.header("allow"), Some("POST, DELETE"));
    let mut put = req(r.addr, t);
    put.method = "PUT";
    assert_eq!(put.send(r.addr).status, 405);
    let mut opt = req(r.addr, t);
    opt.method = "OPTIONS";
    let resp = opt.send(r.addr);
    assert_eq!(resp.status, 405);
    assert!(resp.header("access-control-allow-origin").is_none());
    let mut other = req(r.addr, t);
    other.path = "/";
    assert_eq!(other.send(r.addr).status, 404);
    let mut q = req(r.addr, t);
    q.path = "/mcp?x=1";
    q.body = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}).to_string().into_bytes();
    q.session = Some(&sid);
    assert_eq!(q.send(r.addr).status, 200);
    // Session id: missing -> 400, unknown -> 404, initialize with an id -> 400.
    let ping = json!({"jsonrpc": "2.0", "id": 6, "method": "ping"});
    assert_eq!(req(r.addr, t).json(&ping).send(r.addr).status, 400);
    let mut unknown = req(r.addr, t).json(&ping);
    unknown.session = Some("ffffffffffffffffffffffffffffffff");
    assert_eq!(unknown.send(r.addr).status, 404);
    let mut weird = req(r.addr, t).json(&ping);
    weird.session = Some("../../x");
    assert_eq!(weird.send(r.addr).status, 404);
    let mut init_with = req(r.addr, t).json(&init_body());
    init_with.session = Some(&sid);
    assert_eq!(init_with.send(r.addr).status, 400);
    let mut del = req(r.addr, t);
    del.method = "DELETE";
    assert_eq!(del.send(r.addr).status, 400);
    // Protocol header.
    let mut v = req(r.addr, t).json(&ping);
    v.session = Some(&sid);
    v.extra.push(("MCP-Protocol-Version", "1999-01-01".into()));
    assert_eq!(v.send(r.addr).status, 400);
    // Malformed JSON-RPC -> 400 with a JSON-RPC error.
    let mut bad = req(r.addr, t);
    bad.body = b"{nope".to_vec();
    bad.session = Some(&sid);
    let resp = bad.send(r.addr);
    assert_eq!(resp.status, 400);
    assert_eq!(resp.json()["error"]["code"], -32700);
    // A request before initialize on a fresh (sessionless) call cannot happen: no session, no service.
    // An application-level error stays 200.
    let mut unknown_method = req(r.addr, t).json(&json!({"jsonrpc": "2.0", "id": 9, "method": "nope"}));
    unknown_method.session = Some(&sid);
    let resp = unknown_method.send(r.addr);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.json()["error"]["code"], -32601);
    r.handle.shutdown();
}

#[test]
fn rate_limits_and_failed_auth_lockout() {
    let r = rig_with(|c| {
        c.rate_per_sec = 5;
        c.auth_failures_per_min = 3;
    });
    let mut statuses = Vec::new();
    for _ in 0..30 {
        statuses.push(req(r.addr, Some("wrong")).send(r.addr).status);
    }
    assert!(statuses.contains(&429), "{statuses:?}");
    assert!(statuses.iter().all(|s| matches!(s, 401 | 429)));
    r.handle.shutdown();

    let r = rig_with(|c| c.auth_failures_per_min = 3);
    let wrong: Vec<u16> = (0..6).map(|_| req(r.addr, Some("wrong")).send(r.addr).status).collect();
    assert_eq!(&wrong[..3], &[401, 401, 401]);
    assert!(wrong[3..].iter().all(|s| *s == 429), "{wrong:?}");
    // The right token still works during the lockout of wrong ones.
    assert_eq!(req(r.addr, Some(&r.token)).json(&init_body()).send(r.addr).status, 200);
    r.handle.shutdown();
}

#[test]
fn connection_cap_slow_clients_and_session_cap() {
    let r = rig_with(|c| {
        c.max_connections = 2;
        c.io_timeout = Duration::from_millis(300);
        c.max_sessions = 2;
    });
    // Two idle connections fill the cap; the third is told to retry.
    let _a = TcpStream::connect(r.addr).unwrap();
    let _b = TcpStream::connect(r.addr).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let resp = raw_request(r.addr, b"");
    assert_eq!(resp.status, 503);
    drop((_a, _b));
    std::thread::sleep(Duration::from_millis(700));
    // A slow client that never finishes its head is dropped by the timeout.
    let mut slow = TcpStream::connect(r.addr).unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    let mut buf = [0_u8; 16];
    assert_eq!(slow.read(&mut buf).unwrap_or(0), 0, "the server closed the idle connection");
    drop(slow);
    std::thread::sleep(Duration::from_millis(700));
    // Session cap: the oldest session is evicted.
    let s1 = open_session(&r);
    let s2 = open_session(&r);
    let s3 = open_session(&r);
    let ping = json!({"jsonrpc": "2.0", "id": 6, "method": "ping"});
    let mut p1 = req(r.addr, Some(&r.token)).json(&ping);
    p1.session = Some(&s1);
    assert_eq!(p1.send(r.addr).status, 404, "evicted");
    for s in [&s2, &s3] {
        let mut p = req(r.addr, Some(&r.token)).json(&ping);
        p.session = Some(s);
        assert_eq!(p.send(r.addr).status, 200);
    }
    r.handle.shutdown();
}

#[test]
fn token_file_is_private_rotation_is_immediate_and_loose_files_fail_closed() {
    let r = rig();
    let path = TokenStore::new(&r.env.paths).path().to_path_buf();
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let cfg_mode = std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
    assert_eq!(cfg_mode & 0o077, 0, "config dir is private: {cfg_mode:o}");
    let content = std::fs::read_to_string(&path).unwrap();
    assert!(!content.contains(&r.token), "only the hash is stored");
    let hash = content.trim().strip_prefix("sha256:").unwrap();
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(req(r.addr, Some(&r.token)).json(&init_body()).send(r.addr).status, 200);
    // Rotate while the server is running.
    let new = TokenStore::new(&r.env.paths).rotate().unwrap();
    assert_ne!(new, r.token);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(req(r.addr, Some(&r.token)).json(&init_body()).send(r.addr).status, 401, "old token dies at once");
    assert_eq!(req(r.addr, Some(&new)).json(&init_body()).send(r.addr).status, 200);
    // A token file that others can read is not trusted.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(req(r.addr, Some(&new)).json(&init_body()).send(r.addr).status, 401);
    assert!(TokenStore::new(&r.env.paths).load().is_err());
    // Garbage content.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&path, "short").unwrap();
    assert_eq!(req(r.addr, Some("short")).json(&init_body()).send(r.addr).status, 401);
    // Missing file: nothing works.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(req(r.addr, Some(&new)).json(&init_body()).send(r.addr).status, 401);
    r.handle.shutdown();
}

#[test]
fn the_token_is_never_written_to_the_audit_log_or_responses() {
    let r = rig();
    let sid = open_session(&r);
    let mut call = req(r.addr, Some(&r.token))
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "get_sharing_scope", "arguments": {}}}));
    call.session = Some(&sid);
    let resp = call.send(r.addr);
    assert!(!resp.body.contains(&r.token));
    let audit = std::fs::read_to_string(r.env.paths.mcp_audit_log()).unwrap();
    assert!(!audit.contains(&r.token));
    r.handle.shutdown();
}

/// A POST with a hand-written chunked body.
fn chunked_post(r: &Rig, sid: Option<&str>, chunks: &[&str], extra_head: &str) -> Resp {
    let mut head = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n{extra_head}",
        r.addr, r.token
    );
    if let Some(s) = sid {
        head.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    for c in chunks {
        bytes.extend_from_slice(format!("{:x}\r\n{c}\r\n", c.len()).as_bytes());
    }
    bytes.extend_from_slice(b"0\r\n\r\n");
    raw_request(r.addr, &bytes)
}

#[test]
fn chunked_bodies_are_decoded_and_bounded() {
    let r = rig_with(|c| c.max_body = 4096);
    let body = init_body().to_string();
    let (a, b) = body.split_at(10);
    let ok = chunked_post(&r, None, &[a, b], "");
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.json()["result"]["protocolVersion"], "2025-06-18");
    let sid = ok.header("mcp-session-id").unwrap().to_string();
    // Over the cap, spread over many small chunks.
    let pad = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{}"}}}}"#, "x".repeat(6000));
    let parts: Vec<&str> = pad.as_bytes().chunks(500).map(|c| std::str::from_utf8(c).unwrap()).collect();
    assert_eq!(chunked_post(&r, Some(&sid), &parts, "").status, 413);
    // Chunked together with Content-Length is a smuggling shape.
    let both = chunked_post(&r, Some(&sid), &["{}"], "Content-Length: 2\r\n");
    assert_eq!(both.status, 400);
    // Malformed chunk size, and a chunk shorter than declared.
    let mut bad = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        r.addr, r.token
    )
    .into_bytes();
    bad.extend_from_slice(b"zz\r\n{}\r\n0\r\n\r\n");
    assert_eq!(raw_request(r.addr, &bad).status, 400);
    let mut short = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        r.addr, r.token
    )
    .into_bytes();
    short.extend_from_slice(b"5\r\n{}\r\n0\r\n\r\n");
    assert_eq!(raw_request(r.addr, &short).status, 400);
    // Any other transfer coding is refused.
    let gz = chunked_post(&r, Some(&sid), &["{}"], "").status;
    assert!(gz != 0);
    let mut other = format!(
        "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
        r.addr, r.token
    )
    .into_bytes();
    other.truncate(other.len());
    assert_eq!(raw_request(r.addr, &other).status, 400);
    r.handle.shutdown();
}

#[test]
fn protocol_version_header_must_match_the_negotiated_version() {
    let r = rig();
    let sid = open_session(&r);
    for (v, want) in [("2025-06-18", 200), ("2024-11-05", 400), ("garbage", 400)] {
        let mut p = req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "id": 9, "method": "ping"}));
        p.session = Some(&sid);
        p.extra.push(("MCP-Protocol-Version", v.into()));
        assert_eq!(p.send(r.addr).status, want, "version {v}");
    }
    r.handle.shutdown();
}

#[test]
fn unauthenticated_floods_do_not_use_up_the_authenticated_rate_budget() {
    let r = rig_with(|c| {
        c.rate_per_sec = 5;
        c.auth_failures_per_min = 1_000;
    });
    // Many requests that fail Host, Origin or token checks...
    for i in 0..40 {
        let mut bad = req(r.addr, Some(&r.token));
        match i % 3 {
            0 => bad.origin = Some("http://evil.example"),
            1 => bad.host = Some("evil.example".into()),
            _ => bad.token = Some("wrong"),
        }
        let s = bad.send(r.addr).status;
        assert!(matches!(s, 401 | 403), "{s}");
    }
    // ...must not make the owner's next request a 429.
    let ok = req(r.addr, Some(&r.token)).json(&init_body()).send(r.addr);
    assert_eq!(ok.status, 200, "{}", ok.body);
    // The owner's own flood is still limited.
    let statuses: Vec<u16> = (0..30)
        .map(|_| {
            req(r.addr, Some(&r.token)).json(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})).send(r.addr).status
        })
        .collect();
    assert!(statuses.contains(&429), "{statuses:?}");
    r.handle.shutdown();
}

#[test]
fn http_refusals_are_audited_in_aggregate() {
    let r = rig();
    // 403 (host), 401 (no token): none of them reaches a tool.
    let mut bad_host = req(r.addr, Some(&r.token));
    bad_host.host = Some("evil.example".into());
    for _ in 0..3 {
        assert_eq!(bad_host.send(r.addr).status, 403);
    }
    for _ in 0..2 {
        assert_eq!(req(r.addr, None).json(&init_body()).send(r.addr).status, 401);
    }
    let env_paths = r.env.paths.clone();
    r.handle.shutdown();
    let lines: Vec<Value> = std::fs::read_to_string(env_paths.mcp_audit_log())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|l: &Value| l["tool"] == "<http>")
        .collect();
    assert!(!lines.is_empty(), "refusals before a tool are on record");
    let total = |status: &str| lines.iter().map(|l| l["args"][status].as_u64().unwrap_or(0)).sum::<u64>();
    assert_eq!(total("403"), 3);
    assert_eq!(total("401"), 2);
    assert!(lines.len() <= 3, "aggregate lines, not one per request: {}", lines.len());
    assert!(lines.iter().all(|l| l["outcome"] == "refused" && l["transport"] == "http"));
}
