//! Shared Model Context Protocol (MCP) server core for Testlab.
//!
//! Transport-agnostic JSON-RPC 2.0 dispatch backed by [`ApiTransport`]:
//! - `labctl mcp` runs this over stdio ([`serve_stdio`] / [`serve`]) via an HTTP `reqwest` transport.
//! - `labd`'s `POST /mcp` Streamable HTTP endpoint runs [`handle_request`] in-process via `tower`.

pub mod error;
pub mod helpers;
pub mod profiles;
pub mod protocol;
pub mod schema;
pub mod tools;
pub mod transport;

#[cfg(test)]
mod tests;

use lab_core::{McpProfile, TokenScope};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _};

pub use error::{ClientError, ClientResult};
pub use lab_core::McpProfile as ToolProfile;
pub use protocol::{
    ProgressEvent, ProgressSink, ToolAnnotations, extract_progress_token,
    progress_notification_json,
};
pub use transport::{ApiClient, ApiTransport, BinaryResponse, HttpMethod};

use protocol::{
    INVALID_PARAMS, INVALID_REQUEST, JsonRpcRequest, JsonRpcResponse, METHOD_NOT_FOUND,
    PARSE_ERROR, negotiate_protocol_version,
};
use tools::DispatchOutcome;

/// Runtime configuration for an MCP server session.
#[derive(Debug, Clone, Default)]
pub struct McpConfig {
    prefix: Option<String>,
    allowed_scopes: Option<Vec<TokenScope>>,
    max_sync_wait_secs: Option<u64>,
    enforce_prefix_on_list: bool,
    server_name: Option<String>,
    profile: McpProfile,
}

impl McpConfig {
    /// Validate and construct an [`McpConfig`] (for CLI `--prefix` usage).
    ///
    /// Rejects an empty or whitespace-only `--prefix` so operators cannot accidentally disable
    /// prefix isolation with `--prefix ""`.
    pub fn new(prefix: Option<String>) -> ClientResult<Self> {
        if let Some(ref p) = prefix
            && p.trim().is_empty()
        {
            return Err(ClientError::local(
                "--prefix must not be empty",
                Some("Pass a non-empty prefix such as --prefix e2e-, or omit --prefix."),
            ));
        }
        Ok(Self {
            prefix,
            allowed_scopes: None,
            max_sync_wait_secs: None,
            enforce_prefix_on_list: false,
            server_name: None,
            profile: McpProfile::Full,
        })
    }

    /// Restrict advertised and callable tools to those whose required scope is in `scopes`.
    #[must_use]
    pub fn with_allowed_scopes(mut self, scopes: Vec<TokenScope>) -> Self {
        self.allowed_scopes = Some(scopes);
        self
    }

    /// Cap synchronous job-wait duration (used for JSON-only HTTP callers behind Cloudflare's 100s timeout).
    #[must_use]
    pub const fn with_max_sync_wait_secs(mut self, secs: u64) -> Self {
        self.max_sync_wait_secs = Some(secs);
        self
    }

    /// When `true` and a prefix is configured, `list_machines` cannot opt out of prefix filtering.
    #[must_use]
    pub const fn with_enforce_prefix_on_list(mut self, enforce: bool) -> Self {
        self.enforce_prefix_on_list = enforce;
        self
    }

    /// Override `serverInfo.name` returned by `initialize` (defaults to `"labctl"`).
    #[must_use]
    pub fn with_server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self
    }

    /// Select which MCP tool catalog profile (`full`, `cua`, or `infra`) is advertised by `tools/list`.
    #[must_use]
    pub const fn with_profile(mut self, profile: McpProfile) -> Self {
        self.profile = profile;
        self
    }

    /// The configured machine-name prefix, if any.
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// The allowed token scopes, if restricted.
    pub fn allowed_scopes(&self) -> Option<&[TokenScope]> {
        self.allowed_scopes.as_deref()
    }

    /// Optional cap on synchronous job-polling wait duration in seconds.
    pub const fn max_sync_wait_secs(&self) -> Option<u64> {
        self.max_sync_wait_secs
    }

    /// Whether `list_machines` enforces prefix filtering unconditionally.
    pub const fn enforce_prefix_on_list(&self) -> bool {
        self.enforce_prefix_on_list
    }

    /// Active MCP tool surface profile (`full`, `cua`, or `infra`).
    pub const fn profile(&self) -> McpProfile {
        self.profile
    }
}

/// Run the MCP server on the process's stdin and stdout until EOF.
pub async fn serve_stdio<T: ApiTransport + ?Sized>(
    transport: &T,
    config: McpConfig,
) -> std::io::Result<()> {
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve(transport, config, stdin, stdout).await
}

/// Maximum byte length of a single newline-delimited JSON-RPC frame read over stdio (32 MiB,
/// comfortably accommodating a 16 MiB base64-encoded `guest_push_file` call while preventing OOM).
const MAX_STDIO_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Outcome of reading a single bounded newline-delimited line from an async buffered reader.
enum ReadLineOutcome {
    Eof,
    Line(String),
    TooLong,
}

/// Read up to `max_bytes` bytes until `\n` or EOF. If the line exceeds `max_bytes`, drain the
/// remainder of the line up to `\n` (or EOF) without buffering it into memory and return
/// [`ReadLineOutcome::TooLong`].
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<ReadLineOutcome> {
    buf.clear();
    let mut exceeded = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if exceeded {
                return Ok(ReadLineOutcome::TooLong);
            }
            if buf.is_empty() {
                return Ok(ReadLineOutcome::Eof);
            }
            break;
        }
        let (chunk_len, saw_newline) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if !exceeded {
            if buf.len().saturating_add(chunk_len) > max_bytes {
                buf.clear();
                exceeded = true;
            } else {
                buf.extend_from_slice(&available[..chunk_len]);
            }
        }
        reader.consume(chunk_len);
        if saw_newline {
            if exceeded {
                return Ok(ReadLineOutcome::TooLong);
            }
            break;
        }
    }
    String::from_utf8(std::mem::take(buf))
        .map(ReadLineOutcome::Line)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn is_valid_request_id(id: &Value) -> bool {
    id.is_string() || id.is_number()
}

/// Decode one trimmed JSON-RPC 2.0 text frame, distinguishing `-32700` Parse error (invalid JSON)
/// from `-32600` Invalid Request (valid JSON that is not a well-formed JSON-RPC 2.0 request).
fn parse_jsonrpc_frame(trimmed: &str) -> Result<JsonRpcRequest, Box<JsonRpcResponse>> {
    let val: Value = serde_json::from_str(trimmed).map_err(|e| {
        Box::new(JsonRpcResponse::err(
            Value::Null,
            PARSE_ERROR,
            format!("Parse error: {e}"),
        ))
    })?;
    let Some(obj) = val.as_object() else {
        return Err(Box::new(JsonRpcResponse::err(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: expected a JSON object",
        )));
    };
    let err_id = obj
        .get("id")
        .filter(|id| is_valid_request_id(id))
        .cloned()
        .unwrap_or(Value::Null);
    serde_json::from_value::<JsonRpcRequest>(val).map_err(|e| {
        Box::new(JsonRpcResponse::err(
            err_id,
            INVALID_REQUEST,
            format!("Invalid Request: {e}"),
        ))
    })
}

/// Run the MCP server over caller-provided async line reader and writer streams.
///
/// Never writes anything other than newline-delimited JSON-RPC 2.0 responses to `writer`.
pub async fn serve<T, R, W>(
    transport: &T,
    config: McpConfig,
    reader: R,
    writer: W,
) -> std::io::Result<()>
where
    T: ApiTransport + ?Sized,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    serve_with_max_line_bytes(transport, config, reader, writer, MAX_STDIO_LINE_BYTES).await
}

async fn serve_with_max_line_bytes<T, R, W>(
    transport: &T,
    config: McpConfig,
    mut reader: R,
    mut writer: W,
    max_line_bytes: usize,
) -> std::io::Result<()>
where
    T: ApiTransport + ?Sized,
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut raw_buf = Vec::new();
    loop {
        let line = match read_bounded_line(&mut reader, &mut raw_buf, max_line_bytes).await {
            Ok(ReadLineOutcome::Eof) => break,
            Ok(ReadLineOutcome::TooLong) => {
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    INVALID_REQUEST,
                    format!(
                        "Invalid Request: frame exceeds maximum allowed size ({max_line_bytes} bytes)"
                    ),
                );
                write_response(&mut writer, &resp).await?;
                continue;
            }
            Ok(ReadLineOutcome::Line(line)) => line,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let resp = JsonRpcResponse::err(
                    Value::Null,
                    PARSE_ERROR,
                    format!("Parse error: invalid UTF-8: {e}"),
                );
                write_response(&mut writer, &resp).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match parse_jsonrpc_frame(trimmed) {
            Ok(req) => {
                if let Some(tok) = extract_progress_token(req.params.as_ref()) {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let sink = ProgressSink::new(tx);
                    let fut = handle_request_with_progress(transport, &config, req, Some(sink));
                    tokio::pin!(fut);
                    loop {
                        tokio::select! {
                            biased;
                            maybe_ev = rx.recv() => {
                                if let Some(ev) = maybe_ev {
                                    write_json_value(&mut writer, &progress_notification_json(&tok, &ev)).await?;
                                }
                            }
                            resp = &mut fut => {
                                while let Ok(ev) = rx.try_recv() {
                                    write_json_value(&mut writer, &progress_notification_json(&tok, &ev)).await?;
                                }
                                break resp;
                            }
                        }
                    }
                } else {
                    handle_request(transport, &config, req).await
                }
            }
            Err(err_resp) => Some(*err_resp),
        };

        if let Some(resp) = response {
            write_response(&mut writer, &resp).await?;
        }
    }
    Ok(())
}

async fn write_json_value<W: AsyncWrite + Unpin>(
    writer: &mut W,
    val: &Value,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_vec(val).map_err(std::io::Error::other)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}

async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    resp: &JsonRpcResponse,
) -> std::io::Result<()> {
    let mut encoded = serde_json::to_vec(resp).map_err(std::io::Error::other)?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}

/// Dispatch one decoded JSON-RPC 2.0 MCP request or notification.
///
/// Returns `None` for notifications (frames without an `id`).
pub async fn handle_request<T: ApiTransport + ?Sized>(
    transport: &T,
    config: &McpConfig,
    req: JsonRpcRequest,
) -> Option<JsonRpcResponse> {
    handle_request_with_progress(transport, config, req, None).await
}

/// Dispatch one decoded JSON-RPC 2.0 MCP request or notification, optionally emitting live
/// [`ProgressEvent`] updates to `progress` during long-running tool calls.
pub async fn handle_request_with_progress<T: ApiTransport + ?Sized>(
    transport: &T,
    config: &McpConfig,
    req: JsonRpcRequest,
    progress: Option<ProgressSink>,
) -> Option<JsonRpcResponse> {
    if req.jsonrpc != "2.0" {
        let err_id = req.id.filter(is_valid_request_id).unwrap_or(Value::Null);
        return Some(JsonRpcResponse::err(
            err_id,
            INVALID_REQUEST,
            format!(
                "Unsupported jsonrpc version '{}'; expected '2.0'",
                req.jsonrpc
            ),
        ));
    }

    if let Some(ref params) = req.params
        && !(params.is_object() || params.is_array() || params.is_null())
    {
        let err_id = req.id.filter(is_valid_request_id).unwrap_or(Value::Null);
        return Some(JsonRpcResponse::err(
            err_id,
            INVALID_REQUEST,
            "Invalid Request: 'params' must be an object or array",
        ));
    }

    // Notifications carry no `id` and must never receive a response.
    let id = req.id?;
    if !is_valid_request_id(&id) {
        return Some(JsonRpcResponse::err(
            Value::Null,
            INVALID_REQUEST,
            "Invalid Request: 'id' must be a string or number (not null, boolean, array, or object)",
        ));
    }

    match req.method.as_str() {
        "initialize" => Some(handle_initialize(id, config, req.params.as_ref())),
        "ping" => Some(JsonRpcResponse::ok(id, json!({}))),
        "tools/list" => Some(JsonRpcResponse::ok(
            id,
            json!({
                "tools": schema::tool_definitions_for_profile(
                    config.allowed_scopes(),
                    config.profile(),
                )
            }),
        )),
        "tools/call" => {
            let client = ApiClient::new(transport);
            Some(handle_tools_call(&client, config, id, req.params, progress.as_ref()).await)
        }
        other => Some(JsonRpcResponse::err(
            id,
            METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    }
}

const CUA_WORKFLOW_INSTRUCTIONS: &str = "Computer-use workflow: \
(1) Prefer guest_exec and guest_push_file/guest_pull_file over GUI clicks whenever a shell or file transfer suffices. \
(2) Before pixel clicks, call guest_ui_tree (defaults to compact YAML) and target controls via target_ref + epoch; fall back to guest_screenshot (format='webp', max_long_edge=1280) with full-screen coordinates when AX data is unavailable. \
(3) Batch predictable UI steps into guest_act with settle gating and include_screenshot=true instead of separate round-trips. \
(4) Never put passwords or tokens in guest_send_keys or guest_clipboard—use guest_type_secret for vault/pack credentials. \
(5) Call guest_request_human and poll guest_check_human for 2FA, CAPTCHA, or irreversible approvals. \
(6) Imported machines are always refused.";

fn handle_initialize(id: Value, config: &McpConfig, params: Option<&Value>) -> JsonRpcResponse {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = negotiate_protocol_version(requested);
    let profile_note = match config.profile() {
        McpProfile::Full => "",
        McpProfile::Cua => " Active profile: 'cua' (focused computer-use tool surface).",
        McpProfile::Infra => {
            " Active profile: 'infra' (VM lifecycle, packs, nodes, images, and network surface)."
        }
    };
    let instructions = match config.prefix() {
        Some(prefix) => format!(
            "Testlab MCP server (scoped to machine prefix '{prefix}').{profile_note} \
             Created machines and every machine-targeting tool must use names starting with '{prefix}'. \
             {CUA_WORKFLOW_INSTRUCTIONS}"
        ),
        None => format!(
            "Testlab MCP server for VM lifecycle, snapshots, network conditions, \
             software packs & runbooks, and computer-use guest automation.{profile_note} \
             {CUA_WORKFLOW_INSTRUCTIONS}"
        ),
    };
    let server_name = config.server_name.as_deref().unwrap_or("labctl");
    JsonRpcResponse::ok(
        id,
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": server_name,
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": instructions,
        }),
    )
}

async fn handle_tools_call<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    id: Value,
    params: Option<Value>,
    progress: Option<&ProgressSink>,
) -> JsonRpcResponse {
    let Some(Value::Object(mut obj)) = params else {
        return JsonRpcResponse::err(id, INVALID_PARAMS, "tools/call requires an object params");
    };
    let Some(name) = obj
        .remove("name")
        .and_then(|v| v.as_str().map(str::to_owned))
    else {
        return JsonRpcResponse::err(
            id,
            INVALID_PARAMS,
            "tools/call requires a string 'name' parameter",
        );
    };
    let arguments = obj.remove("arguments").unwrap_or_else(|| json!({}));

    match tools::dispatch(client, config, &name, arguments, progress).await {
        DispatchOutcome::Result(res) => match serde_json::to_value(&res) {
            Ok(v) => JsonRpcResponse::ok(id, v),
            Err(e) => JsonRpcResponse::err(
                id,
                protocol::INTERNAL_ERROR,
                format!("Failed to serialize tool result: {e}"),
            ),
        },
        DispatchOutcome::UnknownTool(tool) => {
            JsonRpcResponse::err(id, INVALID_PARAMS, format!("Unknown tool: {tool}"))
        }
    }
}
