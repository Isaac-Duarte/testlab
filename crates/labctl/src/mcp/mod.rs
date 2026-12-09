//! Stdio Model Context Protocol (MCP) server for AI-driven VM and ControlUp agent testing.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over any `AsyncBufRead` / `AsyncWrite` pair
//! (standard input/output in production via [`serve_stdio`], or `tokio::io::duplex` in tests
//! via [`serve`]). Only JSON-RPC frames are ever written to the output stream.

pub mod protocol;
pub mod schema;
pub mod tools;

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWrite, AsyncWriteExt as _};

use crate::client::{Client, ClientError};
use protocol::{
    INVALID_PARAMS, INVALID_REQUEST, JsonRpcRequest, JsonRpcResponse, METHOD_NOT_FOUND,
    PARSE_ERROR, negotiate_protocol_version,
};
use tools::DispatchOutcome;

/// Runtime configuration for `labctl mcp`.
#[derive(Debug, Clone, Default)]
pub struct McpConfig {
    prefix: Option<String>,
}

impl McpConfig {
    /// Validate and construct an [`McpConfig`].
    ///
    /// Rejects an empty or whitespace-only `--prefix` so operators cannot accidentally disable
    /// prefix isolation with `--prefix ""`.
    pub fn new(prefix: Option<String>) -> Result<Self, ClientError> {
        if let Some(ref p) = prefix
            && p.trim().is_empty()
        {
            return Err(ClientError::local(
                "--prefix must not be empty",
                Some("Pass a non-empty prefix such as --prefix e2e-, or omit --prefix."),
            ));
        }
        Ok(Self { prefix })
    }

    /// The configured machine-name prefix, if any.
    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }
}

/// Run the MCP server on the process's stdin and stdout until EOF.
pub async fn serve_stdio(client: Client, config: McpConfig) -> std::io::Result<()> {
    let stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    serve(client, config, stdin, stdout).await
}

/// Run the MCP server over caller-provided async line reader and writer streams.
///
/// Never writes anything other than newline-delimited JSON-RPC 2.0 responses to `writer`.
pub async fn serve<R, W>(
    client: Client,
    config: McpConfig,
    mut reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => handle_request(&client, &config, req).await,
            Err(e) => Some(JsonRpcResponse::err(
                Value::Null,
                PARSE_ERROR,
                format!("Parse error: {e}"),
            )),
        };

        if let Some(resp) = response {
            write_response(&mut writer, &resp).await?;
        }
    }
    Ok(())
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

async fn handle_request(
    client: &Client,
    config: &McpConfig,
    req: JsonRpcRequest,
) -> Option<JsonRpcResponse> {
    if req.jsonrpc != "2.0" {
        return req.id.map(|id| {
            JsonRpcResponse::err(
                id,
                INVALID_REQUEST,
                format!(
                    "Unsupported jsonrpc version '{}'; expected '2.0'",
                    req.jsonrpc
                ),
            )
        });
    }

    // Notifications carry no `id` and must never receive a response.
    let id = req.id?;

    match req.method.as_str() {
        "initialize" => Some(handle_initialize(id, config, req.params.as_ref())),
        "ping" => Some(JsonRpcResponse::ok(id, json!({}))),
        "tools/list" => Some(JsonRpcResponse::ok(
            id,
            json!({ "tools": schema::tool_definitions() }),
        )),
        "tools/call" => Some(handle_tools_call(client, config, id, req.params).await),
        other => Some(JsonRpcResponse::err(
            id,
            METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    }
}

fn handle_initialize(id: Value, config: &McpConfig, params: Option<&Value>) -> JsonRpcResponse {
    let requested = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str);
    let version = negotiate_protocol_version(requested);
    let instructions = match config.prefix() {
        Some(prefix) => format!(
            "ControlUp Testlab MCP server (scoped to machine prefix '{prefix}'). \
             Created machines and every machine-targeting tool must use names starting with '{prefix}'; \
             imported machines are always refused."
        ),
        None => "ControlUp Testlab MCP server for VM lifecycle, snapshots, network conditions, \
                 ControlUp agent testing, and guest exec/screenshot/file operations. \
                 Imported machines are always refused."
            .to_owned(),
    };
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
                "name": "labctl",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": instructions,
        }),
    )
}

async fn handle_tools_call(
    client: &Client,
    config: &McpConfig,
    id: Value,
    params: Option<Value>,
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

    match tools::dispatch(client, config, &name, arguments).await {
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
