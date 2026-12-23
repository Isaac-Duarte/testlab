//! Physical USB Wi-Fi passthrough MCP tool handlers.

use lab_core::AttachWifiRequest;
use serde::Deserialize;
use serde_json::Value;

use super::{ToolResult, parse_args, resolve_target_machine, trim_opt};
use crate::McpConfig;
use crate::protocol::CallToolResult;
use crate::transport::{ApiClient, ApiTransport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineOnlyArgs {
    machine: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachWifiArgs {
    machine: String,
    adapter_id: Option<String>,
}

pub(super) async fn get_wifi<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json(&client.get_wifi(m.id).await?))
}

pub(super) async fn attach_wifi<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: AttachWifiArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    let req = AttachWifiRequest {
        adapter_id: trim_opt(args.adapter_id.as_deref()),
    };
    Ok(CallToolResult::json(&client.attach_wifi(m.id, &req).await?))
}

pub(super) async fn detach_wifi<T: ApiTransport + ?Sized>(
    client: &ApiClient<'_, T>,
    config: &McpConfig,
    args: Value,
) -> ToolResult {
    let args: MachineOnlyArgs = parse_args(args)?;
    let m = resolve_target_machine(client, config, &args.machine).await?;
    Ok(CallToolResult::json(&client.detach_wifi(m.id).await?))
}
