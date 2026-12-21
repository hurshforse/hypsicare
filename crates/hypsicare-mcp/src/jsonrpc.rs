//! JSON-RPC 2.0 framing for MCP: parsing one message, building responses and errors.
//!
//! Hostile input never panics: invalid UTF-8, invalid JSON, wrong types, batches, null ids and absurd
//! nesting (serde_json limits recursion to 128 levels) each map to a specific JSON-RPC error.

use serde_json::{Value, json};

/// Invalid JSON was received.
pub const PARSE_ERROR: i64 = -32700;
/// The JSON is not a valid request object.
pub const INVALID_REQUEST: i64 = -32600;
/// Unknown method.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// Invalid method parameters.
pub const INVALID_PARAMS: i64 = -32602;
/// Internal error.
pub const INTERNAL_ERROR: i64 = -32603;
/// A request arrived before `initialize` completed.
pub const NOT_INITIALIZED: i64 = -32002;
/// The server is at its concurrency limit.
pub const SERVER_BUSY: i64 = -32001;
/// The request was cancelled by the client (only used where a response is unavoidable, i.e. HTTP).
pub const REQUEST_CANCELLED: i64 = -32800;

/// One decoded incoming message.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// A request that needs a response.
    Request {
        /// The request id (a string or an integer; never null).
        id: Value,
        /// Method name.
        method: String,
        /// Parameters (an object, an array, or `Null` if absent).
        params: Value,
    },
    /// A notification: never answered.
    Notification {
        /// Method name.
        method: String,
        /// Parameters.
        params: Value,
    },
    /// A response to something this server sent. The server sends no requests, so it is ignored.
    Response,
    /// Nothing to do (blank line).
    Blank,
    /// Not a usable message; the string is the serialized error response to send.
    Invalid(String),
}

/// Builds a success response.
#[must_use]
pub fn ok_response(id: &Value, result: &Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

/// Builds an error response. `id` is `Value::Null` when the request id could not be determined.
#[must_use]
pub fn error_response(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

/// Canonical key of a request id for the in-flight table (distinguishes `1` from `"1"`).
#[must_use]
pub fn id_key(id: &Value) -> String {
    id.to_string()
}

/// Decodes one message.
#[must_use]
pub fn parse(bytes: &[u8]) -> Incoming {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Incoming::Invalid(error_response(&Value::Null, PARSE_ERROR, "message is not valid UTF-8"));
    };
    if text.trim().is_empty() {
        return Incoming::Blank;
    }
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return Incoming::Invalid(error_response(&Value::Null, PARSE_ERROR, "message is not valid JSON")),
    };
    let obj = match value {
        Value::Array(_) => {
            return Incoming::Invalid(error_response(
                &Value::Null,
                INVALID_REQUEST,
                "JSON-RPC batch requests are not supported (removed from MCP in 2025-06-18); send one message per line",
            ));
        }
        Value::Object(o) => o,
        _ => {
            return Incoming::Invalid(error_response(&Value::Null, INVALID_REQUEST, "message must be a JSON object"));
        }
    };
    let id = obj.get("id");
    let id_ok = |v: &Value| v.is_string() || v.is_i64() || v.is_u64();
    if let Some(v) = id
        && !id_ok(v)
    {
        return Incoming::Invalid(error_response(&Value::Null, INVALID_REQUEST, "id must be a string or an integer"));
    }
    let reply_id = id.cloned().unwrap_or(Value::Null);
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Incoming::Invalid(error_response(&reply_id, INVALID_REQUEST, "jsonrpc must be \"2.0\""));
    }
    match obj.get("method") {
        Some(Value::String(method)) => {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            if !matches!(params, Value::Null | Value::Object(_) | Value::Array(_)) {
                return Incoming::Invalid(error_response(&reply_id, INVALID_REQUEST, "params must be an object"));
            }
            match id {
                Some(id) => Incoming::Request { id: id.clone(), method: method.clone(), params },
                None => Incoming::Notification { method: method.clone(), params },
            }
        }
        Some(_) => Incoming::Invalid(error_response(&reply_id, INVALID_REQUEST, "method must be a string")),
        None if obj.contains_key("result") || obj.contains_key("error") => Incoming::Response,
        None => Incoming::Invalid(error_response(&reply_id, INVALID_REQUEST, "message has no method")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(i: &Incoming) -> Option<i64> {
        match i {
            Incoming::Invalid(s) => serde_json::from_str::<Value>(s).ok()?["error"]["code"].as_i64(),
            _ => None,
        }
    }

    #[test]
    fn classifies_messages() {
        assert!(matches!(parse(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#), Incoming::Request { .. }));
        assert!(matches!(
            parse(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            Incoming::Notification { .. }
        ));
        assert_eq!(parse(b"  \t"), Incoming::Blank);
        assert!(matches!(parse(br#"{"jsonrpc":"2.0","id":1,"result":{}}"#), Incoming::Response));
        assert_eq!(code(&parse(b"\xff\xfe")), Some(PARSE_ERROR));
        assert_eq!(code(&parse(b"{")), Some(PARSE_ERROR));
        assert_eq!(code(&parse(b"[]")), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]")), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(b"7")), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(br#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(br#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#)), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(br#"{"jsonrpc":"2.0","id":1,"method":7}"#)), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(br#"{"jsonrpc":"2.0","id":1,"method":"x","params":3}"#)), Some(INVALID_REQUEST));
        assert_eq!(code(&parse(br#"{"jsonrpc":"2.0","id":1}"#)), Some(INVALID_REQUEST));
        let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert_eq!(code(&parse(deep.as_bytes())), Some(PARSE_ERROR));
    }
}
