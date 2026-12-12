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

/// Deserialize a present `"id"` JSON field (preserving explicit `"id": null` as `Some(Value::Null)`
/// so it is distinguished from an omitted `"id"` notification).
fn deserialize_present_id<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Incoming JSON-RPC 2.0 request or notification frame.
#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default, deserialize_with = "deserialize_present_id")]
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

/// Behavioral hints attached to a [`ToolDefinition`] per MCP `2025-06-18`.
///
/// Every Testlab tool explicitly sets all four boolean hints so clients never rely on MCP's
/// conservative defaults (`destructiveHint: true`, `openWorldHint: true`).
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotations {
    /// Read-only inspection or waiting tool (`readOnlyHint: true`, `destructiveHint: false`).
    #[must_use]
    pub const fn read_only(title: &'static str) -> Self {
        Self {
            title: Some(title),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }
    }

    /// Non-destructive state mutation (`destructiveHint: false`, `idempotentHint: false`).
    #[must_use]
    pub const fn write(title: &'static str) -> Self {
        Self {
            title: Some(title),
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
            open_world_hint: Some(false),
        }
    }

    /// Non-destructive idempotent state mutation (`destructiveHint: false`, `idempotentHint: true`).
    #[must_use]
    pub const fn idempotent_write(title: &'static str) -> Self {
        Self {
            title: Some(title),
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }
    }

    /// Irreversible or destructive operation (`destructiveHint: true`).
    #[must_use]
    pub const fn destructive(title: &'static str) -> Self {
        Self {
            title: Some(title),
            read_only_hint: Some(false),
            destructive_hint: Some(true),
            idempotent_hint: Some(false),
            open_world_hint: Some(false),
        }
    }
}

/// MCP tool descriptor returned by `tools/list`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub annotations: ToolAnnotations,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

impl CallToolResult {
    /// Return a pretty-printed JSON payload inside a text content block.
    pub fn json<T: Serialize>(value: &T) -> Self {
        Self::json_with_error(value, false)
    }

    /// Return a pretty-printed JSON payload with typed `structuredContent` attached.
    pub fn json_structured<T: Serialize>(value: &T) -> Self {
        let structured = serde_json::to_value(value).ok();
        let text = serde_json::to_string_pretty(value)
            .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}"));
        Self {
            content: vec![ContentBlock::Text { text }],
            structured_content: structured,
            is_error: false,
        }
    }

    /// Return a pretty-printed JSON payload, optionally marking `isError: true`.
    pub fn json_with_error<T: Serialize>(value: &T, is_error: bool) -> Self {
        let text = serde_json::to_string_pretty(value)
            .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}"));
        Self {
            content: vec![ContentBlock::Text { text }],
            structured_content: None,
            is_error,
        }
    }

    /// Return content blocks paired with machine-readable `structuredContent`.
    pub fn blocks_with_structured(
        content: Vec<ContentBlock>,
        structured: Value,
        is_error: bool,
    ) -> Self {
        Self {
            content,
            structured_content: Some(structured),
            is_error,
        }
    }

    /// Return a tool-level error (`isError: true`).
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::Text {
                text: message.into(),
            }],
            structured_content: None,
            is_error: true,
        }
    }

    /// Return a tool-level error (`isError: true`) paired with machine-readable `structuredContent`.
    pub fn error_structured(message: impl Into<String>, structured: Value) -> Self {
        Self {
            content: vec![ContentBlock::Text {
                text: message.into(),
            }],
            structured_content: Some(structured),
            is_error: true,
        }
    }

    /// Convert a [`ClientError`] into an MCP tool error (`isError: true`), preserving any hint
    /// and enriching recoverable CUA HTTP errors with machine-readable `structuredContent` and
    /// concrete recovery guidance so agents self-correct instead of aborting.
    pub fn from_client_error(err: &ClientError) -> Self {
        if let ClientError::Api { status, error } = err {
            let effective_code = effective_error_code(&error.code, &error.message);
            if let Some(recovery) = cua_recovery_guidance(*status, effective_code) {
                let mut msg = error.message.clone();
                let sanitized_hint = error.hint.as_deref().and_then(mcp_hint);
                if let Some(hint) = sanitized_hint {
                    msg.push_str("\nHint: ");
                    msg.push_str(hint);
                }
                msg.push_str("\nRecovery: ");
                msg.push_str(recovery.instruction);

                let mut structured = serde_json::Map::new();
                structured.insert("code".into(), Value::String(effective_code.to_owned()));
                structured.insert("status".into(), json!(status));
                structured.insert("recoverable".into(), Value::Bool(true));
                structured.insert(
                    "hint".into(),
                    Value::String(sanitized_hint.unwrap_or(recovery.instruction).to_owned()),
                );
                structured.insert(
                    "recovery".into(),
                    Value::String(recovery.instruction.to_owned()),
                );
                structured.insert(
                    "suggested_tool".into(),
                    Value::String(recovery.suggested_tool.to_owned()),
                );
                if let Some(ref field) = error.field {
                    structured.insert("field".into(), Value::String(field.clone()));
                }
                return Self::error_structured(msg, Value::Object(structured));
            }

            let mut msg = error.message.clone();
            let sanitized_hint = error.hint.as_deref().and_then(mcp_hint);
            if let Some(hint) = sanitized_hint {
                msg.push_str("\nHint: ");
                msg.push_str(hint);
            }
            let mut structured = serde_json::Map::new();
            structured.insert("code".into(), Value::String(effective_code.to_owned()));
            structured.insert("status".into(), json!(status));
            structured.insert("recoverable".into(), Value::Bool(false));
            if let Some(hint) = sanitized_hint {
                structured.insert("hint".into(), Value::String(hint.to_owned()));
            }
            if let Some(ref field) = error.field {
                structured.insert("field".into(), Value::String(field.clone()));
            }
            return Self::error_structured(msg, Value::Object(structured));
        }

        let mut msg = err.message();
        if let Some(hint) = err.hint().as_deref().and_then(mcp_hint) {
            msg.push_str("\nHint: ");
            msg.push_str(hint);
        }
        Self::error(msg)
    }
}

/// Translate shared transport-neutral resource-listing hints into explicit MCP tool names
/// (mirroring `labctl`'s CLI hint translation in `crates/labctl/src/cli/mod.rs`) and rewrite
/// or strip browser-only hints such as `"Refresh the page."`.
fn mcp_hint(hint: &str) -> Option<&str> {
    match hint {
        crate::helpers::LIST_MACHINES_HINT => {
            Some("Call list_machines to see available machine names and IDs.")
        }
        crate::helpers::LIST_IMAGES_HINT => {
            Some("Call list_images to see available image names and IDs.")
        }
        "It may have been deleted. Refresh the page." => {
            Some("The resource may have been deleted; re-list resources to verify its ID.")
        }
        other => {
            let stripped = other
                .trim_end_matches(" Refresh the page.")
                .trim_end_matches("Refresh the page.")
                .trim();
            (!stripped.is_empty()).then_some(stripped)
        }
    }
}

pub(crate) struct CuaRecovery {
    pub(crate) suggested_tool: &'static str,
    pub(crate) instruction: &'static str,
}

const SPECIFIC_CUA_CODES: &[&str] = &[
    "stale_ref",
    "hitl_paused",
    "vm_locked",
    "settle_timeout",
    "window_not_found",
];

/// Extract a specific CUA error code from a `labd` error message prefix (e.g. `"stale_ref: ..."`).
pub(crate) fn extract_cua_code_from_message(message: &str) -> Option<&'static str> {
    let trimmed = message.trim_start();
    for &code in SPECIFIC_CUA_CODES {
        if let Some(rest) = trimmed.strip_prefix(code)
            && (rest.is_empty() || rest.starts_with(':') || rest.starts_with(' '))
        {
            return Some(code);
        }
    }
    None
}

fn effective_error_code<'a>(code: &'a str, message: &'a str) -> &'a str {
    if SPECIFIC_CUA_CODES.contains(&code) || matches!(code, "capacity" | "rate_limited") {
        return code;
    }
    if let Some(extracted) = extract_cua_code_from_message(message) {
        return extracted;
    }
    code
}

pub(crate) fn cua_recovery_guidance(status: u16, code: &str) -> Option<CuaRecovery> {
    match code {
        "stale_ref" => Some(CuaRecovery {
            suggested_tool: "guest_ui_tree",
            instruction: "Call guest_ui_tree to refresh the accessibility tree and obtain a fresh epoch and target_ref, then retry.",
        }),
        "hitl_paused" => Some(CuaRecovery {
            suggested_tool: "guest_check_human",
            instruction: "Agent input is paused pending human takeover/approval. Poll guest_check_human with the active approval_id until status is 'approved' before retrying.",
        }),
        "vm_locked" => Some(CuaRecovery {
            suggested_tool: "guest_unlock",
            instruction: "The guest desktop is locked or disconnected. Call guest_unlock on this machine, then retry.",
        }),
        "settle_timeout" => Some(CuaRecovery {
            suggested_tool: "guest_screenshot",
            instruction: "The display did not visually settle before timeout_ms. Inspect the current screen with guest_screenshot or call guest_wait_for before issuing the next action.",
        }),
        "window_not_found" => Some(CuaRecovery {
            suggested_tool: "guest_ui_tree",
            instruction: "No visible window matched the filter. Call guest_ui_tree without a window filter to list open window titles and process names, then retry guest_focus_window.",
        }),
        "capacity" => Some(CuaRecovery {
            suggested_tool: "host_capacity",
            instruction: "Insufficient host capacity or quota. Inspect available resources with host_capacity, or stop/delete unused machines before retrying.",
        }),
        "rate_limited" if status == 429 => Some(CuaRecovery {
            suggested_tool: "guest_act",
            instruction: "Wait for the rate-limit window to reset, and batch consecutive pointer/key steps into guest_act to reduce request frequency.",
        }),
        "conflict" if status == 409 => Some(CuaRecovery {
            suggested_tool: "get_machine",
            instruction: "Inspect the machine state with get_machine or refresh the UI state before retrying the operation.",
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_client_error_translates_resource_hints_to_mcp_tools() {
        let machine_err = crate::helpers::resolve_machine(&[], "missing-vm").unwrap_err();
        let res = CallToolResult::from_client_error(&machine_err);
        assert!(res.is_error);
        let ContentBlock::Text { text } = &res.content[0] else {
            panic!("expected text content");
        };
        assert!(text.contains("list_machines"), "{text}");
        assert!(!text.contains("labctl"), "{text}");

        let image_err = crate::helpers::resolve_image(&[], "missing-img").unwrap_err();
        let res = CallToolResult::from_client_error(&image_err);
        assert!(res.is_error);
        let ContentBlock::Text { text } = &res.content[0] else {
            panic!("expected text content");
        };
        assert!(text.contains("list_images"), "{text}");
        assert!(!text.contains("labctl"), "{text}");
    }

    #[test]
    fn from_client_error_never_leaks_web_ui_refresh_page_hint() {
        let not_found = ClientError::Api {
            status: 404,
            error: lab_core::ApiError {
                code: "not_found".into(),
                message: "That machine was not found".into(),
                hint: Some("It may have been deleted. Refresh the page.".into()),
                field: None,
            },
        };
        let res = CallToolResult::from_client_error(&not_found);
        assert!(res.is_error);
        let ContentBlock::Text { text } = &res.content[0] else {
            panic!("expected text content");
        };
        assert!(!text.contains("Refresh the page"), "{text}");
        assert!(text.contains("re-list resources"), "{text}");
        let structured_hint = res
            .structured_content
            .as_ref()
            .and_then(|v| v.get("hint"))
            .and_then(Value::as_str)
            .expect("structured hint");
        assert!(
            !structured_hint.contains("Refresh the page"),
            "{structured_hint}"
        );

        let only_refresh = ClientError::Api {
            status: 404,
            error: lab_core::ApiError {
                code: "not_found".into(),
                message: "Missing item".into(),
                hint: Some("Refresh the page.".into()),
                field: None,
            },
        };
        let res = CallToolResult::from_client_error(&only_refresh);
        let ContentBlock::Text { text } = &res.content[0] else {
            panic!("expected text content");
        };
        assert_eq!(text, "Missing item");
        assert!(
            res.structured_content
                .as_ref()
                .and_then(|v| v.get("hint"))
                .is_none()
        );

        let trailing_refresh = ClientError::Api {
            status: 409,
            error: lab_core::ApiError {
                code: "conflict".into(),
                message: "State changed".into(),
                hint: Some("Check current status. Refresh the page.".into()),
                field: None,
            },
        };
        let res = CallToolResult::from_client_error(&trailing_refresh);
        let ContentBlock::Text { text } = &res.content[0] else {
            panic!("expected text content");
        };
        assert!(!text.contains("Refresh the page"), "{text}");
        assert!(text.contains("Check current status."), "{text}");
        let structured_hint = res
            .structured_content
            .as_ref()
            .and_then(|v| v.get("hint"))
            .and_then(Value::as_str)
            .expect("structured hint");
        assert_eq!(structured_hint, "Check current status.");
    }
}
