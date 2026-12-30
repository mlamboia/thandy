//! JSON-RPC 2.0 / MCP framing and validation.
//!
//! The parser never trusts the wire. Every frame is bounded, validated and
//! converted into either a request or a notification; malformed input becomes a
//! structured JSON-RPC error instead of a panic.

use serde_json::{Map, Value, json};

pub const JSONRPC_VERSION: &str = "2.0";
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const RESOURCE_NOT_FOUND: i64 = -32002;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

impl Incoming {
    pub fn id(&self) -> Option<&Value> {
        match self {
            Self::Request { id, .. } => Some(id),
            Self::Notification { .. } => None,
        }
    }

    pub fn method(&self) -> &str {
        match self {
            Self::Request { method, .. } | Self::Notification { method, .. } => method,
        }
    }

    pub fn params(&self) -> &Value {
        match self {
            Self::Request { params, .. } | Self::Notification { params, .. } => params,
        }
    }
}

pub fn success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "result": result })
}

pub fn failure(id: Value, error: RpcError) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "error": error })
}

pub fn failure_with_data(id: Value, error: RpcError) -> Value {
    failure(id, error)
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "method": method, "params": params })
}

/// Parse one JSON frame and validate the JSON-RPC envelope.
pub fn parse_message(bytes: &[u8]) -> Result<Incoming, RpcError> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(RpcError::new(
            INVALID_REQUEST,
            format!("message exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| RpcError::new(PARSE_ERROR, format!("invalid JSON: {error}")))?;
    parse_value(value)
}

pub fn parse_value(value: Value) -> Result<Incoming, RpcError> {
    let Some(object) = value.as_object() else {
        return Err(RpcError::new(
            INVALID_REQUEST,
            "JSON-RPC message must be an object; batches are not supported",
        ));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return Err(RpcError::new(
            INVALID_REQUEST,
            "jsonrpc must be exactly \"2.0\"",
        ));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Err(RpcError::new(
            INVALID_REQUEST,
            "request is missing a string method",
        ));
    };
    if method.trim().is_empty() || method.len() > 256 {
        return Err(RpcError::new(
            INVALID_REQUEST,
            "method must be a non-empty string of at most 256 characters",
        ));
    }
    let params = match object.get("params") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::Object(_)) | Some(Value::Array(_)) => object.get("params").unwrap().clone(),
        Some(_) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "params must be an object, array or omitted",
            ));
        }
    };
    if let Some(id) = object.get("id") {
        if !(id.is_string() || id.is_number() || id.is_null()) {
            return Err(RpcError::new(
                INVALID_REQUEST,
                "id must be a string, number or null",
            ));
        }
        Ok(Incoming::Request {
            id: id.clone(),
            method: method.to_owned(),
            params,
        })
    } else {
        Ok(Incoming::Notification {
            method: method.to_owned(),
            params,
        })
    }
}

/// Returns the id embedded in a malformed frame when it is still safe to echo.
pub fn best_effort_id(bytes: &[u8]) -> Value {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|value| value.get("id").cloned())
        .filter(|id| id.is_string() || id.is_number() || id.is_null())
        .unwrap_or(Value::Null)
}

pub fn encode_message(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).unwrap_or_else(|_| {
        br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"serialization failed"}}"#.to_vec()
    });
    bytes.push(b'\n');
    bytes
}

/// Parses an optional `Content-Length` header value used by some MCP clients.
pub fn parse_content_length(line: &str) -> Option<Result<usize, RpcError>> {
    let (name, value) = line.split_once(':')?;
    if !name.trim().eq_ignore_ascii_case("content-length") {
        return None;
    }
    Some(
        value
            .trim()
            .parse::<usize>()
            .map_err(|_| RpcError::new(PARSE_ERROR, "invalid Content-Length header")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_envelopes_and_rejects_batches_and_bad_ids() {
        let request =
            parse_message(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).expect("valid request");
        assert_eq!(request.method(), "ping");
        assert_eq!(request.id(), Some(&json!(1)));

        let notification =
            parse_message(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .expect("valid notification");
        assert!(notification.id().is_none());

        assert_eq!(
            parse_message(br#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#)
                .expect_err("batch rejected")
                .code,
            INVALID_REQUEST
        );
        assert_eq!(
            parse_message(br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)
                .expect_err("wrong version")
                .code,
            INVALID_REQUEST
        );
        assert_eq!(
            parse_message(br#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#)
                .expect_err("bad id")
                .code,
            INVALID_REQUEST
        );
        assert_eq!(
            parse_message(br#"{"jsonrpc":"2.0","method":""}"#)
                .expect_err("empty method")
                .code,
            INVALID_REQUEST
        );
    }

    #[test]
    fn malformed_json_is_a_parse_error_and_never_panics() {
        let error = parse_message(b"{not json").expect_err("invalid JSON");
        assert_eq!(error.code, PARSE_ERROR);
        assert_eq!(best_effort_id(br#"{"id":"abc""#), Value::Null);
        let oversized = vec![b' '; MAX_FRAME_BYTES + 1];
        assert_eq!(
            parse_message(&oversized).expect_err("oversized").code,
            INVALID_REQUEST
        );
    }

    #[test]
    fn content_length_header_parses_case_insensitively() {
        assert_eq!(parse_content_length("content-length: 42"), Some(Ok(42)));
        assert!(parse_content_length("Content-Type: application/json").is_none());
        assert!(matches!(
            parse_content_length("Content-Length: abc"),
            Some(Err(_))
        ));
    }
}
