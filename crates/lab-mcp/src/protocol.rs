//! JSON-RPC 2.0 and Model Context Protocol (MCP) message types.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ClientError;

/// Progress update emitted during a long-running MCP `tools/call`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProgressEvent {
    /// Monotonically increasing progress value.
    pub progress: f64,
    /// Optional total matching `progress` units.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    /// Short human-readable status message (latest job step or log line).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Unbounded channel sink used by long-running MCP tool handlers to emit strictly monotonically
/// increasing [`ProgressEvent`]s across a single `tools/call` (including multi-job batches).
#[derive(Debug, Clone)]
pub struct ProgressSink {
    tx: tokio::sync::mpsc::UnboundedSender<ProgressEvent>,
    seq: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ProgressSink {
    /// Wrap an unbounded channel sender with a shared monotonically increasing progress counter.
    pub fn new(tx: tokio::sync::mpsc::UnboundedSender<ProgressEvent>) -> Self {
        Self {
            tx,
            seq: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Emit the next strictly increasing progress event with an optional `total` and `message`.
    pub fn emit(&self, total: Option<f64>, message: impl Into<String>) {
        let next = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let _ = self.tx.send(ProgressEvent {
            progress: next as f64,
            total,
            message: Some(message.into()),
        });
    }
}

/// Extract `_meta.progressToken` (string or number per MCP 2025-03-26/2025-06-18) from `tools/call`
/// `params`.
pub fn extract_progress_token(params: Option<&Value>) -> Option<Value> {
    let tok = params?.get("_meta")?.get("progressToken")?;
    match tok {
        Value::String(s) if !s.is_empty() => Some(tok.clone()),
        Value::Number(_) => Some(tok.clone()),
        _ => None,
    }
}

/// Format an MCP `notifications/progress` JSON-RPC 2.0 notification payload.
pub fn progress_notification_json(token: &Value, event: &ProgressEvent) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("progressToken".into(), token.clone());
    params.insert("progress".into(), json!(event.progress));
    if let Some(total) = event.total {
        params.insert("total".into(), json!(total));
    }
    if let Some(ref msg) = event.message {
        params.insert("message".into(), Value::String(msg.clone()));
    }
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": Value::Object(params),
    })
}

/// MCP protocol versions negotiated by `initialize`.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

/// Fallback MCP protocol version returned when the client requests an unsupported version.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

/// JSON-RPC 2.0 error code: invalid JSON received.
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC 2.0 error code: JSON is not a valid request object.
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC 2.0 error code: method does not exist.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC 2.0 error code: invalid method parameters.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC 2.0 error code: internal server error.
pub const INTERNAL_ERROR: i64 = -32603;

/// Negotiate the MCP protocol version from an `initialize` request's `protocolVersion`.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &supported in SUPPORTED_PROTOCOL_VERSIONS {
            if supported == req {
                return supported;
            }
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

/// Incoming JSON-RPC 2.0 request or notification frame.
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

/// Outgoing JSON-RPC 2.0 response frame.
#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// Construct a successful JSON-RPC 2.0 response.
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Construct a JSON-RPC 2.0 error response.
    pub fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// MCP tool descriptor returned by `tools/list`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

/// Content item inside an MCP `tools/call` response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// Result payload returned by `tools/call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

impl CallToolResult {
    /// Return a plain text success result.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::Text { text: text.into() }],
            is_error: false,
        }
    }

    /// Return a pretty-printed JSON payload inside a text content block.
    pub fn json<T: Serialize>(value: &T) -> Self {
        Self::json_with_error(value, false)
    }

    /// Return a pretty-printed JSON payload, optionally marking `isError: true`.
    pub fn json_with_error<T: Serialize>(value: &T, is_error: bool) -> Self {
        let text = serde_json::to_string_pretty(value)
            .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}"));
        Self {
            content: vec![ContentBlock::Text { text }],
            is_error,
        }
    }

    /// Return an explicit list of content blocks (e.g. image + text summary).
    pub fn blocks(content: Vec<ContentBlock>) -> Self {
        Self {
            content,
            is_error: false,
        }
    }

    /// Return a tool-level error (`isError: true`).
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::Text {
                text: message.into(),
            }],
            is_error: true,
        }
    }

    /// Convert a [`ClientError`] into an MCP tool error (`isError: true`), preserving any hint.
    pub fn from_client_error(err: &ClientError) -> Self {
        let mut msg = err.message();
        if let Some(hint) = err.hint() {
            msg.push_str("\nHint: ");
            msg.push_str(&hint);
        }
        Self::error(msg)
    }
}
