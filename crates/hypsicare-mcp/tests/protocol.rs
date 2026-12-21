//! Protocol conformance over the in-memory connection and an in-memory stdio pair.
#![allow(missing_docs, unreachable_pub, clippy::unwrap_used)]

mod common;

use common::{Client, Env, assert_schema_wellformed};
use hypsicare_analyze::Scope;
use hypsicare_mcp::jsonrpc::{INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, NOT_INITIALIZED, PARSE_ERROR};
use hypsicare_mcp::server::{LATEST_PROTOCOL, SUPPORTED_PROTOCOLS, Step};
use hypsicare_mcp::stdio;
use serde_json::{Value, json};

fn code(v: &Value) -> i64 {
    v["error"]["code"].as_i64().unwrap_or_else(|| panic!("not an error: {v}"))
}

#[test]
fn initialize_negotiates_every_supported_version() {
    let env = Env::new();
    for v in SUPPORTED_PROTOCOLS {
        let mut c = env.client();
        let r = c.initialize(v);
        assert_eq!(r["result"]["protocolVersion"], v);
        assert_eq!(r["result"]["serverInfo"]["name"], "hypsicare-mcp");
        assert_eq!(r["result"]["capabilities"]["tools"]["listChanged"], false);
        assert!(r["result"]["capabilities"].get("resources").is_none());
        assert!(r["result"]["instructions"].as_str().unwrap().contains("untrusted"));
    }
    let mut c = env.client();
    assert_eq!(c.initialize("2031-01-01")["result"]["protocolVersion"], LATEST_PROTOCOL);
    let mut c = env.client();
    let r = c.rpc("initialize", json!({"capabilities": {}}));
    assert_eq!(code(&r), INVALID_PARAMS);
}

#[test]
fn requests_before_initialize_are_refused_but_ping_works() {
    let env = Env::new();
    let mut c = env.client();
    assert_eq!(code(&c.rpc("tools/list", json!({}))), NOT_INITIALIZED);
    assert_eq!(code(&c.rpc("tools/call", json!({"name": "list_sessions"}))), NOT_INITIALIZED);
    assert_eq!(c.rpc("ping", json!({}))["result"], json!({}));
    c.initialize("2025-06-18");
    assert_eq!(code(&c.rpc("initialize", json!({"protocolVersion": "2025-06-18"}))), INVALID_REQUEST);
}

#[test]
fn tools_list_has_valid_schemas_and_honest_descriptions() {
    let env = Env::new();
    let mut c = Client::ready(&env);
    let r = c.rpc("tools/list", json!({}));
    let tools = r["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for n in [
        "get_sharing_scope",
        "get_inventory",
        "list_sessions",
        "list_boots",
        "list_metrics",
        "get_metric_series",
        "search_events",
        "list_test_results",
        "get_test_result",
        "compare_runs",
        "get_incident_timeline",
        "get_incident_report",
        "get_previous_run",
    ] {
        assert!(names.contains(&n), "missing tool {n}");
    }
    assert_eq!(names.len(), 13);
    for t in tools {
        let n = t["name"].as_str().unwrap();
        assert_schema_wellformed(&t["inputSchema"], n);
        let out = &t["outputSchema"];
        assert_eq!(out["type"], "object", "{n}");
        for req in ["tool", "provenance", "redactions", "truncated", "next_cursor", "data"] {
            assert!(out["required"].as_array().unwrap().iter().any(|r| r == req), "{n}: {req}");
        }
        let d = t["description"].as_str().unwrap();
        assert!(d.contains("UNTRUSTED") && d.contains("Read-only") && d.contains("sharing grant"), "{n}");
        assert_eq!(t["annotations"]["readOnlyHint"], true);
        assert_eq!(t["annotations"]["destructiveHint"], false);
        assert_eq!(t["annotations"]["openWorldHint"], false);
    }
    // Tools stay listed with sharing off.
    assert!(env.grants().list().unwrap().is_empty());
}

#[test]
fn old_protocol_versions_get_no_structured_output() {
    let env = Env::new();
    let mut c = env.client();
    c.initialize("2024-11-05");
    let r = c.rpc("tools/list", json!({}));
    let t = &r["result"]["tools"][0];
    assert!(t.get("outputSchema").is_none() && t.get("annotations").is_none() && t.get("title").is_none());
    env.grant(Scope::All);
    let res = c.call("get_sharing_scope", json!({}));
    res.ok();
    assert!(res.raw["result"].get("structuredContent").is_none());
    let parsed: Value = serde_json::from_str(&res.text).unwrap();
    assert_eq!(parsed["tool"], "get_sharing_scope");

    let mut c = env.client();
    c.initialize("2025-03-26");
    let r = c.rpc("tools/list", json!({}));
    assert!(r["result"]["tools"][0].get("annotations").is_some());
    assert!(r["result"]["tools"][0].get("outputSchema").is_none());
}

#[test]
fn structured_and_text_content_agree() {
    let env = Env::new();
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    let res = c.call("get_sharing_scope", json!({}));
    res.ok();
    let from_text: Value = serde_json::from_str(&res.text).unwrap();
    assert_eq!(from_text, res.envelope);
}

#[test]
fn unknown_method_tool_and_bad_arguments() {
    let env = Env::new();
    env.grant(Scope::All);
    let mut c = Client::ready(&env);
    assert_eq!(code(&c.rpc("resources/list", json!({}))), METHOD_NOT_FOUND);
    assert_eq!(code(&c.rpc("prompts/list", json!({}))), METHOD_NOT_FOUND);
    assert_eq!(code(&c.rpc("sampling/createMessage", json!({}))), METHOD_NOT_FOUND);
    assert_eq!(code(&c.rpc("tools/call", json!({"name": "rm_rf"}))), INVALID_PARAMS);
    assert_eq!(code(&c.rpc("tools/call", json!({}))), INVALID_PARAMS);
    assert_eq!(code(&c.rpc("tools/list", json!({"cursor": "x"}))), INVALID_PARAMS);
    // Argument errors: protocol error before 2025-11-25, tool error from then on.
    let r = c.call("search_events", json!({"limit": "ten"}));
    assert!(r.is_protocol_error());
    assert_eq!(code(&r.raw), INVALID_PARAMS);
    for bad in [
        json!({"nope": 1}),
        json!({"limit": 0}),
        json!({"limit": 9999}),
        json!({"min_severity": "loud"}),
        json!({"sources": ["x"]}),
        json!([1]),
    ] {
        assert!(c.call("search_events", bad.clone()).is_protocol_error(), "{bad}");
    }
    let mut c2 = env.client();
    c2.initialize("2025-11-25");
    let r = c2.call("search_events", json!({"limit": "ten"}));
    assert!(r.is_error && !r.is_protocol_error(), "{:?}", r.raw);
}

#[test]
fn notifications_are_ignored_safely() {
    let env = Env::new();
    let c = Client::ready(&env);
    for m in [
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":999}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":{"x":1}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#,
        r#"{"jsonrpc":"2.0","method":"totally/unknown","params":[1,2]}"#,
        r#"{"jsonrpc":"2.0","id":7,"result":{}}"#,
        "",
        "   ",
    ] {
        assert!(c.raw(m).is_none(), "{m}");
    }
}

#[test]
fn hostile_messages_get_proper_errors_and_never_crash() {
    let env = Env::new();
    let c = Client::ready(&env);
    let cases: Vec<(Vec<u8>, i64)> = vec![
        (b"{".to_vec(), PARSE_ERROR),
        (b"not json".to_vec(), PARSE_ERROR),
        (vec![0xff, 0xfe, 0x00], PARSE_ERROR),
        (b"[]".to_vec(), INVALID_REQUEST),
        (
            br#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"ping"}]"#.to_vec(),
            INVALID_REQUEST,
        ),
        (b"42".to_vec(), INVALID_REQUEST),
        (b"\"str\"".to_vec(), INVALID_REQUEST),
        (b"null".to_vec(), INVALID_REQUEST),
        (br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#.to_vec(), INVALID_REQUEST),
        (br#"{"jsonrpc":"2.0","id":{"a":1},"method":"ping"}"#.to_vec(), INVALID_REQUEST),
        (br#"{"jsonrpc":"2.0","id":1,"method":["ping"]}"#.to_vec(), INVALID_REQUEST),
        (br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":"x"}"#.to_vec(), INVALID_REQUEST),
        (br#"{"id":1,"method":"ping"}"#.to_vec(), INVALID_REQUEST),
        (br#"{"jsonrpc":"2.0","id":1}"#.to_vec(), INVALID_REQUEST),
        ([b"[".repeat(5000), b"]".repeat(5000)].concat(), PARSE_ERROR),
    ];
    for (bytes, want) in cases {
        let out = c.conn.handle(&bytes).unwrap_or_else(|| panic!("no reply to {:?}", String::from_utf8_lossy(&bytes)));
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(code(&v), want, "{}", String::from_utf8_lossy(&bytes));
    }
    // Wrong parameter types for tools/call all answer with errors, never panic.
    let mut c = c;
    for params in [
        json!(null),
        json!([]),
        json!({"name": 5}),
        json!({"name": "list_sessions", "arguments": "x"}),
        json!({"name": "list_sessions", "arguments": [1]}),
    ] {
        let r = c.rpc("tools/call", params.clone());
        assert!(r.get("error").is_some() || r["result"]["isError"] == true, "{params} -> {r}");
    }
}

#[test]
fn stdio_pair_end_to_end_with_oversize_and_garbage_lines() {
    let env = Env::new();
    env.grant(Scope::All);
    let conn = env.server().connection(hypsicare_mcp::Transport::Stdio);
    let big =
        format!("{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\",\"params\":{{\"pad\":\"{}\"}}}}", "x".repeat(5000));
    let mut input: Vec<u8> = Vec::new();
    for line in [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"t","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        "garbage",
        big.as_str(),
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_sharing_scope","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
    ] {
        input.extend_from_slice(line.as_bytes());
        input.push(b'\n');
    }
    input.extend_from_slice(&[0xff, 0xfe, b'\n']);
    let mut out: Vec<u8> = Vec::new();
    stdio::serve(&conn, std::io::Cursor::new(input), &mut out, 2048).unwrap();
    let replies: Vec<Value> =
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let by_id =
        |id: i64| replies.iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("no reply for {id}: {replies:?}"));
    assert_eq!(by_id(1)["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(by_id(2)["result"]["tools"].as_array().unwrap().len(), 13);
    assert_eq!(by_id(3)["result"]["isError"], false);
    assert_eq!(by_id(4)["result"], json!({}));
    let errors: Vec<i64> = replies.iter().filter(|r| r["id"].is_null()).map(code).collect();
    assert_eq!(errors.len(), 3, "{replies:?}");
    assert!(errors.contains(&PARSE_ERROR) && errors.contains(&INVALID_REQUEST));
    // Nothing but JSON-RPC objects on stdout.
    assert!(replies.iter().all(|r| r["jsonrpc"] == "2.0"));
}

#[test]
fn a_cancelled_request_gets_no_response_on_stdio_and_an_error_on_http() {
    let env = Env::new();
    env.grant(Scope::All);
    let c = Client::ready(&env);
    let call = r#"{"jsonrpc":"2.0","id":77,"method":"tools/call","params":{"name":"list_sessions","arguments":{}}}"#;
    let Step::Call(pending) = c.conn.begin(call.as_bytes()) else { panic!("expected a call") };
    assert!(c.raw(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":77}}"#).is_none());
    assert!(pending.run(false).is_none(), "stdio: no response for a cancelled request");
    let Step::Call(pending) = c.conn.begin(call.as_bytes()) else { panic!() };
    c.raw(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":77}}"#);
    let v: Value = serde_json::from_str(&pending.run(true).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], hypsicare_mcp::jsonrpc::REQUEST_CANCELLED);
    // Cancelling an id that is not in flight changes nothing.
    c.raw(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"77"}}"#);
    let mut c = c;
    c.call("list_sessions", json!({})).ok();
    // The audit log records the cancellation.
    assert!(env.audit_lines().iter().any(|l| l["outcome"] == "cancelled"));
}

#[test]
fn too_many_requests_in_flight_are_refused_with_busy() {
    let env = Env::new();
    env.grant(Scope::All);
    let mut cfg = env.config();
    cfg.max_in_flight = 2;
    let conn = hypsicare_mcp::McpServer::new(&env.paths, cfg).connection(hypsicare_mcp::Transport::Stdio);
    let mut c = Client::new(conn);
    c.initialize("2025-06-18");
    let mut pend = Vec::new();
    for i in 0..2 {
        let m = format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"tools/call","params":{{"name":"list_sessions"}}}}"#,
            100 + i
        );
        match c.conn.begin(m.as_bytes()) {
            Step::Call(p) => pend.push(p),
            Step::Reply(_) => panic!("should be accepted"),
        }
    }
    let r = c.rpc("tools/call", json!({"name": "list_sessions"}));
    assert_eq!(code(&r), hypsicare_mcp::jsonrpc::SERVER_BUSY);
    drop(pend);
    c.call("list_sessions", json!({})).ok();
}
