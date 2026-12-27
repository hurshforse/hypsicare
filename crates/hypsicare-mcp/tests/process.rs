//! The real binary as a child process: stdio bridge and command line.
#![allow(missing_docs, unreachable_pub, clippy::unwrap_used)]

mod common;

use common::{Env, build_fixture};
use hypsicare_analyze::Scope;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_hypsicare-mcp");

fn command(env: &Env) -> Command {
    let mut c = Command::new(BIN);
    c.arg("--home").arg(env.tmp.path());
    c.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY").env_remove("HYPSICARE_HOME");
    c
}

struct Child2 {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

fn spawn_stdio(env: &Env) -> Child2 {
    let mut child = command(env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    Child2 { child, stdin, lines: rx }
}

impl Child2 {
    fn send(&mut self, v: &Value) {
        self.send_raw(v.to_string().as_bytes());
    }
    fn send_raw(&mut self, bytes: &[u8]) {
        self.stdin.write_all(bytes).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }
    fn recv(&self) -> Value {
        let l = self.lines.recv_timeout(Duration::from_secs(20)).expect("no reply from the child");
        serde_json::from_str(&l).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {l:?}"))
    }
    fn call(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let v = self.recv();
            if v["id"] == id {
                return v;
            }
        }
    }
}

impl Drop for Child2 {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn stdio_child_initialize_list_and_call() {
    let env = Env::new();
    let fx = build_fixture(&env.store);
    env.grants().create_grant(Scope::All, "child", 1, None, hypsicare_mcp::Redaction::On).unwrap();
    let mut c = spawn_stdio(&env);
    let init = c.call(
        1,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "proc", "version": "1"}}),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    c.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let list = c.call(2, "tools/list", json!({}));
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 13);
    let r =
        c.call(3, "tools/call", json!({"name": "search_events", "arguments": {"session": fx.s1.as_str(), "limit": 3}}));
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["structuredContent"]["data"]["events"].as_array().unwrap().len(), 3);
    let s = c.call(4, "tools/call", json!({"name": "list_sessions", "arguments": {}}));
    assert_eq!(s["result"]["structuredContent"]["data"]["total"], 2);
    // The child's audit log is the one under the given home.
    assert!(
        env.audit_lines()
            .iter()
            .any(|l| l["tool"] == "search_events" && l["transport"] == "stdio" && l["client_name"] == "proc")
    );
}

#[test]
fn stdio_child_survives_hostile_input() {
    let env = Env::new();
    env.grants().create_grant(Scope::All, "child", 1, None, hypsicare_mcp::Redaction::On).unwrap();
    let mut c = spawn_stdio(&env);
    c.call(1, "initialize", json!({"protocolVersion": "2025-06-18"}));
    let mut sent = 0;
    for bytes in [
        b"{".to_vec(),
        b"[1,2,3]".to_vec(),
        vec![0xff, 0xfe, 0xfd],
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":".to_vec(),
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\",\"params\":{\"a\":\"\u{0}\u{1}\"}}".as_bytes().to_vec(),
        vec![b'['; 100_000],
        b"\x00\x00\x00".to_vec(),
    ] {
        c.send_raw(&bytes);
        sent += 1;
    }
    // A message over the 1 MiB cap: answered with an error, the rest of the line is discarded.
    c.send_raw(&vec![b'x'; 1024 * 1024 + 100]);
    sent += 1;
    let mut replies = Vec::new();
    // One reply per message, except the ping with id 5 which also answers.
    for _ in 0..sent {
        replies.push(c.recv());
    }
    let errors = replies.iter().filter(|r| r.get("error").is_some()).count();
    assert!(errors >= 6, "{replies:?}");
    assert!(replies.iter().all(|r| r["jsonrpc"] == "2.0"));
    // Still alive and well.
    let pong = c.call(99, "ping", json!({}));
    assert_eq!(pong["result"], json!({}));
    assert!(c.child.try_wait().unwrap().is_none());
}

#[test]
fn stdio_child_exits_cleanly_at_end_of_input_and_answers_what_was_sent() {
    let env = Env::new();
    env.grants().create_grant(Scope::All, "child", 1, None, hypsicare_mcp::Redaction::On).unwrap();
    let mut child = command(&env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"get_sharing_scope\"}}\n",
        )
        .unwrap();
    drop(stdin);
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());
    let ids: Vec<i64> =
        out.lines().map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].as_i64().unwrap()).collect();
    assert!(ids.contains(&1) && ids.contains(&2), "{out}");
    let mut err = String::new();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert!(!err.contains("\"jsonrpc\""), "stderr carries logs only: {err}");
}

fn run(env: &Env, args: &[&str]) -> (bool, String, String) {
    let out = command(env).args(args).stdin(Stdio::null()).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_version_help_and_errors() {
    let env = Env::new();
    let (ok, out, _) = run(&env, &["--version"]);
    assert!(ok && out.starts_with("hypsicare-mcp 0.1.0") && out.contains("2025-06-18"), "{out}");
    let (ok, out, _) = run(&env, &["--help"]);
    assert!(ok && out.contains("serve-http") && out.contains("print-config"));
    for bad in [
        &["frobnicate"][..],
        &["token"],
        &["token", "dump"],
        &["print-config"],
        &["print-config", "emacs"],
        &["serve-http", "--port", "99999"],
        &["serve-http", "--bind", "nonsense"],
        &["serve-http", "--wat"],
        &["stdio", "extra"],
        &["--home"],
    ] {
        let (ok, out, err) = run(&env, bad);
        assert!(!ok, "{bad:?} should fail");
        assert!(out.is_empty() || bad[0] == "--home", "{bad:?}: stdout must stay clean");
        assert!(err.contains("hypsicare-mcp: "), "{bad:?}: {err}");
    }
}

#[test]
fn cli_token_is_shown_once_and_only_its_hash_is_stored() {
    let env = Env::new();
    let (ok, t1, err) = run(&env, &["token", "show"]);
    assert!(ok);
    assert!(err.contains("only time it is shown"), "{err}");
    let t1 = t1.trim().to_string();
    assert_eq!(t1.len(), 64);
    let file = env.paths.config_dir().join("mcp-http-token");
    let stored = std::fs::read_to_string(&file).unwrap();
    assert!(!stored.contains(&t1), "the token itself is not stored");
    assert_eq!(stored.trim(), format!("sha256:{}", hypsicare_mcp::token::token_hash(&t1)));
    // A second `show` cannot show it again.
    let (ok, again, err) = run(&env, &["token", "show"]);
    assert!(!ok && again.trim().is_empty(), "stdout stays empty: {again:?}");
    assert!(err.contains("already shown") && err.contains("token rotate") && !err.contains(&t1), "{err}");
    // `rotate` issues a new token (shown now, once) and the old hash is gone.
    let (ok, t2, err) = run(&env, &["token", "rotate"]);
    assert!(ok && t2.trim() != t1 && t2.trim().len() == 64);
    assert!(err.contains("no longer works") && !err.contains(t2.trim()));
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let stored = std::fs::read_to_string(&file).unwrap();
    assert_eq!(stored.trim(), format!("sha256:{}", hypsicare_mcp::token::token_hash(t2.trim())));
    assert!(!stored.contains(t2.trim()));
}

#[test]
fn serve_http_refuses_to_start_without_an_issued_token() {
    let env = Env::new();
    let out = command(&env).args(["serve-http", "--port", "0"]).stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("token show"), "{err}");
    assert!(!env.paths.config_dir().join("mcp-http-token").exists(), "serve-http never creates a token itself");
}

#[test]
fn cli_print_config_is_ready_to_paste() {
    let env = Env::new();
    let (ok, out, err) = run(&env, &["print-config", "claude-desktop"]);
    assert!(ok);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mcpServers"]["hypsicare"]["command"], BIN);
    assert_eq!(v["mcpServers"]["hypsicare"]["args"], json!(["stdio"]));
    assert!(err.contains("HYPSICARE_MCP_TOKEN"));
    let (ok, out, _) = run(&env, &["print-config", "claude-code"]);
    assert!(ok && out.starts_with("claude mcp add hypsicare"));
    assert!(out.contains("stdio") && out.contains("--transport http") && out.contains("$HYPSICARE_MCP_TOKEN"));
    let (ok, out, _) = run(&env, &["print-config", "generic-http", "--port", "9100"]);
    assert!(ok);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["url"], "http://127.0.0.1:9100/mcp");
    assert!(v["headers"]["Authorization"].as_str().unwrap().contains("HYPSICARE_MCP_TOKEN"));
    // No config ever contains the token.
    let (_, tok, _) = run(&env, &["token", "rotate"]);
    for c in ["claude-desktop", "claude-code", "generic-http"] {
        assert!(!run(&env, &["print-config", c]).1.contains(tok.trim()));
    }
}

fn read_stderr_until(child: &mut Child, needle: &str) -> String {
    let err = child.stderr.take().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut acc = String::new();
        for l in BufReader::new(err).lines().map_while(Result::ok) {
            acc.push_str(&l);
            acc.push('\n');
            if tx.send(acc.clone()).is_err() {
                break;
            }
        }
    });
    let mut last = String::new();
    while let Ok(s) = rx.recv_timeout(Duration::from_secs(10)) {
        last = s;
        if last.contains(needle) {
            break;
        }
    }
    last
}

#[test]
fn serve_http_child_binds_loopback_and_needs_the_token() {
    let env = Env::new();
    let (ok, issued, _) = run(&env, &["token", "show"]);
    assert!(ok);
    let mut child = command(&env)
        .args(["serve-http", "--port", "0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let log = read_stderr_until(&mut child, "Streamable HTTP on");
    let url_part = log.split("http://").nth(1).unwrap_or_default().split('/').next().unwrap_or_default().to_string();
    let result = std::panic::catch_unwind(|| {
        assert!(url_part.starts_with("127.0.0.1:"), "{log}");
        let addr: std::net::SocketAddr = url_part.parse().unwrap();
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
        )
        .unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
    });
    let _ = child.kill();
    let _ = child.wait();
    assert!(!log.contains(issued.trim()), "the token is never printed by serve-http");
    result.unwrap();
}

#[test]
fn serve_http_warns_loudly_about_a_non_loopback_bind() {
    let env = Env::new();
    assert!(run(&env, &["token", "show"]).0);
    // 192.0.2.1 is TEST-NET-1: no local interface owns it, so the bind fails after the warning and nothing listens.
    let out = command(&env)
        .args(["serve-http", "--bind", "192.0.2.1", "--port", "7999"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("WARNING") && err.contains("reachable from other machines") && err.contains("no TLS")
            || err.contains("There is no TLS"),
        "{err}"
    );
    assert!(!out.status.success());
    assert!(err.contains("cannot listen"));
}
